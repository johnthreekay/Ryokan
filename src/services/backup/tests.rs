use super::*;
use std::collections::HashMap;
use std::io::Read;

/// The real functions answer `Busy` when [`BACKUP_LOCK`] is held, so under
/// plain `cargo test` (one process) the wrappers below, which shadow them
/// here, run one at a time.
pub(crate) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn create_backup(
    db: &SqlitePool,
    paths: &BackupPaths,
    opts: BackupOptions,
    out: &Path,
) -> Result<BackupManifest, BackupError> {
    let _serial = SERIAL.lock().await;
    super::create_backup(db, paths, opts, out).await
}

async fn stage_restore(
    db: &SqlitePool,
    paths: &BackupPaths,
    backup_dir: &Path,
    upload: &Path,
) -> Result<StagedRestore, RestoreError> {
    let _serial = SERIAL.lock().await;
    super::stage_restore(db, paths, backup_dir, upload).await
}

async fn run_to_folder(
    db: &SqlitePool,
    paths: &BackupPaths,
    cfg: &Config,
) -> Result<FolderRun, BackupError> {
    let _serial = SERIAL.lock().await;
    super::run_to_folder(db, paths, cfg).await
}

/// A data dir laid out like a real install: a key file and an artwork
/// dir; the database is created by [`pool_at`].
fn temp_paths(tag: &str) -> BackupPaths {
    let root = std::env::temp_dir().join(format!("ryokan-backup-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let data = root.join("data");
    fs::create_dir_all(data.join("cache/artwork/blobs")).unwrap();
    fs::write(data.join(".ryokan-key"), [7u8; 32]).unwrap();
    fs::write(data.join("cache/artwork/blobs/aa.jpg"), b"jpeg bytes").unwrap();
    BackupPaths {
        data_dir: data.clone(),
        db_path: data.join("ryokan.db"),
        key_path: data.join(".ryokan-key"),
        artwork_dir: data.join("cache/artwork"),
    }
}

/// A database at `paths.db_path`. File-backed: `VACUUM INTO` writes
/// nothing for sqlx's shared in-memory database.
async fn pool_at(paths: &BackupPaths) -> SqlitePool {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&paths.db_path)
        .create_if_missing(true)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Off);
    let pool = SqlitePool::connect_with(options)
        .await
        .expect("open file db");
    crate::test_support::load_schema(&pool).await;
    pool
}

/// Fill the log with more rows than a sanitized backup keeps.
async fn write_too_many_logs(db: &SqlitePool) {
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
         INSERT INTO logs (level, category, message) SELECT 'info', 'system', 'row ' || i FROM n",
    )
    .bind(SANITIZED_LOG_ROWS + 50)
    .execute(db)
    .await
    .unwrap();
}

fn cleanup(paths: &BackupPaths) {
    if let Some(root) = paths.data_dir.parent() {
        let _ = fs::remove_dir_all(root);
    }
}

/// Every entry of a `.tar.gz` as `path → bytes`.
fn read_archive(path: &Path) -> HashMap<String, Vec<u8>> {
    let file = fs::File::open(path).expect("open archive");
    let mut tar = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut out = HashMap::new();
    for entry in tar.entries().expect("entries") {
        let mut entry = entry.expect("entry");
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        out.insert(name, bytes);
    }
    out
}

async fn count(db: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

async fn open_file_db(path: &Path) -> SqlitePool {
    SqlitePool::connect(&format!("sqlite://{}?mode=rw", path.display()))
        .await
        .expect("open extracted db")
}

#[tokio::test]
async fn backup_holds_manifest_db_key_and_recent_writes() {
    let paths = temp_paths("full");
    let db = pool_at(&paths).await;
    crate::test_support::seed_series(&db, 1, "Frieren").await;
    // A setting changed from its default, to be found in the copy.
    sqlx::query(
        "INSERT INTO config (id, write_nfo_files) VALUES (1, 0) \
         ON CONFLICT(id) DO UPDATE SET write_nfo_files = 0",
    )
    .execute(&db)
    .await
    .unwrap();

    let out = paths.data_dir.join("out.tar.gz");
    let manifest = create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .expect("backup");
    assert!(manifest.includes_key);
    assert!(!manifest.includes_artwork);
    assert!(!manifest.sanitized);
    assert_eq!(manifest.ryokan_version, env!("CARGO_PKG_VERSION"));
    assert!(!fs::exists(paths.data_dir.join(BACKUP_WORK_DIR_NAME).join("x")).unwrap());

    let entries = read_archive(&out);
    let mut names: Vec<&String> = entries.keys().collect();
    names.sort();
    assert_eq!(names, vec![".ryokan-key", "manifest.json", "ryokan.db"]);
    assert_eq!(entries[".ryokan-key"], vec![7u8; 32]);
    let parsed: BackupManifest = serde_json::from_slice(&entries["manifest.json"]).unwrap();
    assert_eq!(parsed, manifest);

    // Carries the row written just before the backup (no stale copy).
    let extracted = paths.data_dir.join("extracted.db");
    fs::write(&extracted, &entries["ryokan.db"]).unwrap();
    let copy = open_file_db(&extracted).await;
    assert_eq!(count(&copy, "SELECT COUNT(*) FROM series").await, 1);
    assert_eq!(
        count(&copy, "SELECT write_nfo_files FROM config WHERE id = 1").await,
        0,
        "the media server files switch travels with the backup"
    );
    copy.close().await;

    // Work dir is gone once the archive is written.
    assert!(
        !paths.data_dir.join(BACKUP_WORK_DIR_NAME).exists()
            || fs::read_dir(paths.data_dir.join(BACKUP_WORK_DIR_NAME))
                .unwrap()
                .next()
                .is_none()
    );
    cleanup(&paths);
}

#[tokio::test]
async fn artwork_is_included_only_on_request() {
    let paths = temp_paths("artwork");
    let db = pool_at(&paths).await;
    let out = paths.data_dir.join("out.tar.gz");
    let manifest = create_backup(
        &db,
        &paths,
        BackupOptions {
            include_artwork: true,
            sanitize: false,
        },
        &out,
    )
    .await
    .expect("backup");
    assert!(manifest.includes_artwork);
    assert_eq!(manifest.artwork_size_bytes, "jpeg bytes".len() as u64);
    let entries = read_archive(&out);
    assert_eq!(entries["artwork/blobs/aa.jpg"], b"jpeg bytes");
    cleanup(&paths);
}

#[tokio::test]
async fn sanitized_backup_omits_key_and_hostname_and_trims_logs() {
    let paths = temp_paths("sanitized");
    let db = pool_at(&paths).await;
    write_too_many_logs(&db).await;
    sqlx::query("INSERT INTO config (id, qbit_pass) VALUES (1, 'hunter2') ON CONFLICT(id) DO UPDATE SET qbit_pass = 'hunter2'")
        .execute(&db)
        .await
        .unwrap();

    let out = paths.data_dir.join("support.tar.gz");
    let manifest = create_backup(
        &db,
        &paths,
        BackupOptions {
            include_artwork: false,
            sanitize: true,
        },
        &out,
    )
    .await
    .expect("backup");
    assert!(manifest.sanitized);
    assert!(!manifest.includes_key);
    assert!(manifest.hostname.is_none());

    let entries = read_archive(&out);
    assert!(!entries.contains_key(".ryokan-key"));
    let extracted = paths.data_dir.join("support.db");
    fs::write(&extracted, &entries["ryokan.db"]).unwrap();
    let copy = open_file_db(&extracted).await;
    assert_eq!(
        count(&copy, "SELECT COUNT(*) FROM logs").await,
        SANITIZED_LOG_ROWS
    );
    let pass: String = sqlx::query_scalar("SELECT qbit_pass FROM config WHERE id = 1")
        .fetch_one(&copy)
        .await
        .unwrap();
    assert_eq!(pass, "[REDACTED]");
    copy.close().await;
    cleanup(&paths);
}

#[tokio::test]
async fn busy_lock_refuses_a_second_backup() {
    let paths = temp_paths("busy");
    let db = pool_at(&paths).await;
    // Holds the real lock, so call the real function: the wrapper would
    // wait on `SERIAL` forever.
    let _serial = SERIAL.lock().await;
    let _held = BACKUP_LOCK.lock().await;
    let err = super::create_backup(
        &db,
        &paths,
        BackupOptions::default(),
        &paths.data_dir.join("x.tar.gz"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BackupError::Busy));
    cleanup(&paths);
}

#[test]
fn backup_names_round_trip_and_strangers_are_rejected() {
    let name = backup_file_name(BackupKind::Scheduled, 1_700_000_000);
    assert_eq!(name, "ryokan-backup-1700000000.tar.gz");
    assert_eq!(
        parse_backup_name(&name),
        Some((BackupKind::Scheduled, 1_700_000_000))
    );
    assert_eq!(
        parse_backup_name("auto-pre-restore-5.tar.gz"),
        Some((BackupKind::PreRestore, 5))
    );
    for bad in [
        "ryokan-backup-.tar.gz",
        "ryokan-backup-12.tar",
        "../ryokan-backup-12.tar.gz",
        "ryokan-backup-12.tar.gz.partial",
        "notes.txt",
    ] {
        assert_eq!(parse_backup_name(bad), None, "{bad}");
    }
}

#[test]
fn prune_keeps_the_newest_and_spares_pre_restore_backups() {
    let paths = temp_paths("prune");
    let dir = paths.data_dir.join("backups");
    fs::create_dir_all(&dir).unwrap();
    for ts in [10, 20, 30, 40] {
        fs::write(dir.join(backup_file_name(BackupKind::Scheduled, ts)), b"x").unwrap();
    }
    fs::write(dir.join(backup_file_name(BackupKind::PreRestore, 5)), b"x").unwrap();
    fs::write(dir.join("unrelated.txt"), b"x").unwrap();

    let removed = prune_backups(&dir, 2).unwrap();
    assert_eq!(
        removed,
        vec![
            "ryokan-backup-20.tar.gz".to_string(),
            "ryokan-backup-10.tar.gz".to_string()
        ]
    );
    let names: Vec<String> = list_backups(&dir).into_iter().map(|b| b.name).collect();
    assert_eq!(
        names,
        vec![
            "ryokan-backup-40.tar.gz",
            "ryokan-backup-30.tar.gz",
            "auto-pre-restore-5.tar.gz"
        ]
    );
    assert_eq!(newest_backup_timestamp(&dir), Some(40));
    assert!(dir.join("unrelated.txt").exists());
    cleanup(&paths);
}

#[tokio::test]
async fn stage_restore_validates_stages_and_locks_until_cancelled() {
    let paths = temp_paths("stage");
    let db = pool_at(&paths).await;
    crate::test_support::seed_series(&db, 1, "Frieren").await;
    sqlx::query("INSERT INTO users (username, password_hash) VALUES ('u', 'h')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions (token, user_id) VALUES ('live-session', 1)")
        .execute(&db)
        .await
        .unwrap();
    let upload = paths.data_dir.join("upload.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &upload)
        .await
        .unwrap();
    let backup_dir = paths.data_dir.join("backups");

    let staged = stage_restore(&db, &paths, &backup_dir, &upload)
        .await
        .expect("stage");
    assert!(staged.warnings.is_empty(), "{:?}", staged.warnings);
    assert!(!upload.exists(), "the upload is consumed");
    let pending = paths.pending_dir();
    assert!(pending.join("manifest.json").is_file());
    assert!(pending.join(".ryokan-key").is_file());
    assert!(
        backup_dir.join(&staged.pre_restore_backup).is_file(),
        "pre-restore backup {} exists",
        staged.pre_restore_backup
    );
    let staged_db = open_file_db(&pending.join("ryokan.db")).await;
    assert_eq!(count(&staged_db, "SELECT COUNT(*) FROM sessions").await, 0);
    assert_eq!(count(&staged_db, "SELECT COUNT(*) FROM series").await, 1);
    staged_db.close().await;
    assert_eq!(
        pending_restore(&paths).map(|m| m.backup_timestamp),
        Some(staged.manifest.backup_timestamp)
    );

    // A second upload is refused while one is staged.
    let again = paths.data_dir.join("again.tar.gz");
    fs::write(&again, b"whatever").unwrap();
    assert!(matches!(
        stage_restore(&db, &paths, &backup_dir, &again).await,
        Err(RestoreError::Pending)
    ));

    assert!(cancel_pending_restore(&paths).unwrap());
    assert!(!pending.exists());
    assert!(!cancel_pending_restore(&paths).unwrap());
    cleanup(&paths);
}

#[tokio::test]
async fn stage_restore_rejects_non_backups_and_newer_schemas() {
    let paths = temp_paths("reject");
    let db = pool_at(&paths).await;
    let backup_dir = paths.data_dir.join("backups");

    let junk = paths.data_dir.join("junk.tar.gz");
    fs::write(&junk, b"not even gzip").unwrap();
    assert!(matches!(
        stage_restore(&db, &paths, &backup_dir, &junk).await,
        Err(RestoreError::Invalid(_))
    ));

    // A well-formed archive from a newer schema.
    let mut manifest = BackupManifest {
        ryokan_version: env!("CARGO_PKG_VERSION").to_string(),
        backup_timestamp: 1,
        max_migration_id: migration_level(&db).await + 1000,
        includes_artwork: false,
        includes_key: false,
        sanitized: false,
        hostname: None,
        db_size_bytes: 0,
        artwork_size_bytes: 0,
    };
    let snapshot = paths.data_dir.join("snap.db");
    vacuum_into(&db, &snapshot).await.unwrap();
    let newer = paths.data_dir.join("newer.tar.gz");
    write_archive(&newer, &manifest, &snapshot, None, None).unwrap();
    let err = stage_restore(&db, &paths, &backup_dir, &newer)
        .await
        .unwrap_err();
    assert!(matches!(err, RestoreError::Incompatible(_)), "{err}");
    assert!(!paths.pending_dir().exists());

    // Same schema, newer version string.
    manifest.max_migration_id = 0;
    manifest.ryokan_version = "99.0.0".to_string();
    let newer_version = paths.data_dir.join("newer-version.tar.gz");
    write_archive(&newer_version, &manifest, &snapshot, None, None).unwrap();
    assert!(matches!(
        stage_restore(&db, &paths, &backup_dir, &newer_version).await,
        Err(RestoreError::Incompatible(_))
    ));

    // An archive smuggling an extra file is refused whole.
    let extra = paths.data_dir.join("extra.tar.gz");
    {
        let file = fs::File::create(&extra).unwrap();
        let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
        tar.append_path_with_name(&snapshot, "ryokan.db").unwrap();
        tar.append_path_with_name(&snapshot, "evil.sh").unwrap();
        tar.into_inner().unwrap().finish().unwrap();
    }
    let err = stage_restore(&db, &paths, &backup_dir, &extra)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("unexpected entry 'evil.sh'"),
        "{err}"
    );

    // A key-less backup stages with a warning.
    manifest.ryokan_version = env!("CARGO_PKG_VERSION").to_string();
    let keyless = paths.data_dir.join("keyless.tar.gz");
    write_archive(&keyless, &manifest, &snapshot, None, None).unwrap();
    let staged = stage_restore(&db, &paths, &backup_dir, &keyless)
        .await
        .unwrap();
    assert!(
        staged
            .warnings
            .iter()
            .any(|w| w.contains("no encryption key"))
    );
    cleanup(&paths);
}

#[tokio::test]
async fn a_backup_from_a_database_with_more_migrations_is_refused() {
    // A real backup's manifest, not a hand-written one, against a build
    // with the same version string.
    let paths = temp_paths("newer-ledger");
    let db = pool_at(&paths).await;
    let backup_dir = paths.data_dir.join("backups");

    let known = migration_level(&db).await;
    assert!(known > 0, "migrate() records its one-shot migrations");

    // The backup is taken by a build with one more migration.
    sqlx::query("INSERT INTO schema_migrations (id) VALUES ('from_a_newer_build_v1')")
        .execute(&db)
        .await
        .unwrap();
    let out = backup_dir.join("ryokan-backup-newer.tar.gz");
    let manifest = create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .expect("backup");
    assert_eq!(manifest.max_migration_id, known + 1);
    // A refused archive is deleted; keep one for the control below.
    let again = paths.data_dir.join("again.tar.gz");
    fs::copy(&out, &again).unwrap();

    // This build never ran it.
    sqlx::query("DELETE FROM schema_migrations WHERE id = 'from_a_newer_build_v1'")
        .execute(&db)
        .await
        .unwrap();
    let err = stage_restore(&db, &paths, &backup_dir, &out)
        .await
        .unwrap_err();
    assert!(matches!(err, RestoreError::Incompatible(_)), "{err}");
    assert!(
        err.to_string()
            .contains(&format!("schema {} vs {} here", known + 1, known)),
        "{err}"
    );
    assert!(!paths.pending_dir().exists());

    // The same archive restores onto a database that has run it.
    sqlx::query("INSERT INTO schema_migrations (id) VALUES ('from_a_newer_build_v1')")
        .execute(&db)
        .await
        .unwrap();
    stage_restore(&db, &paths, &backup_dir, &again)
        .await
        .expect("an equal ledger restores");
    cleanup(&paths);
}

/// A live database with a WAL, and a restore staged over it. Returns the
/// staged manifest and database.
fn stage_by_hand(paths: &BackupPaths) -> (BackupManifest, Vec<u8>) {
    fs::write(&paths.db_path, b"OLD DATABASE").unwrap();
    fs::write(suffixed(&paths.db_path, "-wal"), b"old wal").unwrap();
    let pending = paths.pending_dir();
    fs::create_dir_all(pending.join("artwork/blobs")).unwrap();
    let manifest = BackupManifest {
        ryokan_version: "1.0.0".to_string(),
        backup_timestamp: 42,
        max_migration_id: 1,
        includes_artwork: true,
        includes_key: true,
        sanitized: false,
        hostname: None,
        db_size_bytes: 0,
        artwork_size_bytes: 0,
    };
    fs::write(
        pending.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let mut staged_db = DB_MAGIC.to_vec();
    staged_db.extend_from_slice(b"NEW DATABASE");
    fs::write(pending.join("ryokan.db"), &staged_db).unwrap();
    fs::write(pending.join(".ryokan-key"), [9u8; 32]).unwrap();
    fs::write(pending.join("artwork/blobs/bb.jpg"), b"new art").unwrap();
    (manifest, staged_db)
}

#[test]
fn apply_pending_restore_swaps_files_and_keeps_the_previous_database() {
    let paths = temp_paths("apply");
    let (manifest, staged_db) = stage_by_hand(&paths);
    let pending = paths.pending_dir();

    let applied = apply_pending_restore(&paths)
        .expect("apply")
        .expect("something was pending");
    assert_eq!(applied.manifest, manifest);
    assert!(applied.key_replaced);
    assert!(applied.artwork_replaced);
    assert!(applied.warnings.is_empty(), "{:?}", applied.warnings);
    let kept_keys: Vec<_> = fs::read_dir(&paths.data_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".ryokan-key.pre-restore-"))
        .collect();
    assert_eq!(
        kept_keys.len(),
        1,
        "the previous key is kept aside: {kept_keys:?}"
    );
    assert_eq!(
        fs::read(paths.data_dir.join(&kept_keys[0])).unwrap(),
        vec![7u8; 32]
    );
    assert_eq!(fs::read(&paths.db_path).unwrap(), staged_db);
    assert_eq!(fs::read(&applied.previous_db).unwrap(), b"OLD DATABASE");
    assert_eq!(
        fs::read(suffixed(&applied.previous_db, "-wal")).unwrap(),
        b"old wal",
        "the old WAL moves with the old database"
    );
    assert!(!suffixed(&paths.db_path, "-wal").exists());
    assert_eq!(fs::read(&paths.key_path).unwrap(), vec![9u8; 32]);
    assert!(paths.artwork_dir.join("blobs/bb.jpg").is_file());
    assert!(!paths.artwork_dir.join("blobs/aa.jpg").exists());
    // The replaced cache doesn't stay behind as `artwork.pre-restore-<ts>`.
    let old_caches: Vec<_> = fs::read_dir(paths.artwork_dir.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("artwork.pre-restore-"))
        .collect();
    assert!(old_caches.is_empty(), "{old_caches:?}");
    assert!(!pending.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&paths.key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    // Nothing pending → nothing happens.
    assert!(apply_pending_restore(&paths).unwrap().is_none());
    cleanup(&paths);
}

/// Ryokan then starts on the database it had, which needs the key it had.
#[cfg(unix)]
#[test]
fn a_restore_that_cannot_be_placed_changes_nothing() {
    for (tag, staging_locked, staged_key, said) in [
        ("key", true, true, "place restored key"),
        ("db", true, false, "place restored database"),
        ("wal", false, true, "ryokan.db-wal aside"),
    ] {
        let paths = temp_paths(&format!("unplaced-{tag}"));
        let (_, staged_db) = stage_by_hand(&paths);
        let pending = paths.pending_dir();
        if !staged_key {
            fs::remove_file(pending.join(".ryokan-key")).unwrap();
        }
        // Nothing leaves a folder that is not Ryokan's to write, and a file
        // is not renamed onto a folder.
        let mut _locked = None;
        if staging_locked {
            _locked = crate::test_support::LockedFolders::new(&[&pending]);
            if _locked.is_none() {
                cleanup(&paths);
                continue;
            }
        } else {
            let now = now_unix();
            for second in now..now + 60 {
                let aside = format!(".pre-restore-{second}-wal");
                fs::create_dir(suffixed(&paths.db_path, &aside)).unwrap();
            }
        }

        let err = apply_pending_restore(&paths).unwrap_err();

        assert!(err.contains(said), "{tag}: {err}");
        assert_eq!(fs::read(&paths.db_path).unwrap(), b"OLD DATABASE", "{tag}");
        let wal = suffixed(&paths.db_path, "-wal");
        assert_eq!(fs::read(wal).unwrap(), b"old wal", "{tag}");
        assert_eq!(fs::read(&paths.key_path).unwrap(), [7u8; 32], "{tag}");
        assert_eq!(fs::read(pending.join("ryokan.db")).unwrap(), staged_db);
        if staged_key {
            assert_eq!(fs::read(pending.join(".ryokan-key")).unwrap(), [9u8; 32]);
        }
        drop(_locked);
        cleanup(&paths);
    }
}

#[test]
fn apply_pending_restore_leaves_the_live_database_alone_on_a_bad_staging_dir() {
    let paths = temp_paths("apply-bad");
    fs::write(&paths.db_path, b"OLD DATABASE").unwrap();
    let pending = paths.pending_dir();
    fs::create_dir_all(&pending).unwrap();
    fs::write(pending.join("ryokan.db"), b"not sqlite").unwrap();
    // No manifest at all.
    let err = apply_pending_restore(&paths).unwrap_err();
    assert!(err.contains("manifest.json is missing"), "{err}");
    assert_eq!(fs::read(&paths.db_path).unwrap(), b"OLD DATABASE");
    assert!(pending.exists(), "left for inspection");
    cleanup(&paths);
}

#[test]
fn version_tuples_compare_numerically() {
    assert!(version_tuple("1.10.0") > version_tuple("1.9.0"));
    assert!(version_tuple("v2.0.0-rc1") > version_tuple("1.99.99"));
    assert_eq!(version_tuple("garbage"), (0, 0, 0));
}

#[test]
fn sweep_work_dirs_clears_stranded_temp_files_only() {
    let paths = temp_paths("sweep");
    let work = paths.data_dir.join(BACKUP_WORK_DIR_NAME).join("abc");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("ryokan.db"), b"half written").unwrap();
    fs::create_dir_all(paths.data_dir.join(RESTORE_WORK_DIR_NAME)).unwrap();
    let cleared = sweep_work_dirs(&paths);
    assert_eq!(cleared, vec![paths.data_dir.join(BACKUP_WORK_DIR_NAME)]);
    assert!(!paths.data_dir.join(BACKUP_WORK_DIR_NAME).exists());
    assert!(
        paths.data_dir.join(RESTORE_WORK_DIR_NAME).exists(),
        "an empty work dir is left alone"
    );
    assert!(
        paths.key_path.is_file(),
        "nothing outside the work dirs is touched"
    );
    cleanup(&paths);
}

#[tokio::test]
async fn backups_are_owner_only_and_carry_no_live_sessions() {
    let paths = temp_paths("private");
    let db = pool_at(&paths).await;
    crate::models::user::create_user(&db, "admin", "pw-pw-pw-pw")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO sessions (token, user_id) VALUES ('live-session-token-0123456789', 1)",
    )
    .execute(&db)
    .await
    .unwrap();

    let out = paths.data_dir.join("out.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .expect("backup");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the archive holds the key; owner only");
    }
    let entries = read_archive(&out);
    let raw = String::from_utf8_lossy(&entries["ryokan.db"]).to_string();
    assert!(
        !raw.contains("live-session-token"),
        "no session token in the snapshot bytes"
    );
    let extracted = paths.data_dir.join("extracted.db");
    fs::write(&extracted, &entries["ryokan.db"]).unwrap();
    let copy = open_file_db(&extracted).await;
    assert_eq!(count(&copy, "SELECT COUNT(*) FROM sessions").await, 0);
    assert_eq!(
        count(&copy, "SELECT COUNT(*) FROM users").await,
        1,
        "the rest is a full backup"
    );
    copy.close().await;
    cleanup(&paths);
}

#[tokio::test]
async fn stage_restore_refuses_links_bad_keys_and_foreign_schema_objects() {
    let paths = temp_paths("distrust");
    let db = pool_at(&paths).await;
    let backup_dir = paths.data_dir.join("backups");
    let manifest = BackupManifest {
        ryokan_version: env!("CARGO_PKG_VERSION").to_string(),
        backup_timestamp: 1,
        max_migration_id: 0,
        includes_artwork: false,
        includes_key: false,
        sanitized: false,
        hostname: None,
        db_size_bytes: 0,
        artwork_size_bytes: 0,
    };
    let invalid = |r: Result<StagedRestore, RestoreError>, needle: &str| match r {
        Err(RestoreError::Invalid(msg)) => assert!(msg.contains(needle), "{msg}"),
        Err(other) => panic!("expected Invalid({needle}), got {other}"),
        Ok(_) => panic!("expected Invalid({needle}), got a staged restore"),
    };

    // 1. `ryokan.db` as a symlink (to the live database, say).
    let linked = paths.data_dir.join("linked.tar.gz");
    {
        let file = fs::File::create(&linked).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut tar = tar::Builder::new(gz);
        let body = serde_json::to_vec(&manifest).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "manifest.json", &body[..])
            .unwrap();
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        tar.append_link(&mut link, "ryokan.db", "/data/ryokan.db")
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
    }
    invalid(
        stage_restore(&db, &paths, &backup_dir, &linked).await,
        "link",
    );

    // 2. A key that isn't 32 bytes: it would stage, then fail every boot.
    let snapshot = paths.data_dir.join("snap.db");
    vacuum_into(&db, &snapshot).await.unwrap();
    let short_key = paths.data_dir.join("short.key");
    fs::write(&short_key, [7u8; 16]).unwrap();
    let bad_key = paths.data_dir.join("bad-key.tar.gz");
    write_archive(&bad_key, &manifest, &snapshot, Some(&short_key), None).unwrap();
    invalid(
        stage_restore(&db, &paths, &backup_dir, &bad_key).await,
        "32 bytes",
    );

    // 3. A view or trigger, the shape that survived the session purge.
    let crafted = paths.data_dir.join("crafted.db");
    vacuum_into(&db, &crafted).await.unwrap();
    {
        let copy = open_file_db(&crafted).await;
        sqlx::query("CREATE VIEW planted AS SELECT 1")
            .execute(&copy)
            .await
            .unwrap();
        copy.close().await;
    }
    let with_view = paths.data_dir.join("view.tar.gz");
    write_archive(&with_view, &manifest, &crafted, None, None).unwrap();
    invalid(
        stage_restore(&db, &paths, &backup_dir, &with_view).await,
        "views, triggers",
    );

    // 4. Purge survivors a plain label check misses: a trigger stored as
    //    `Trigger` (the type loads case-insensitively), a virtual table
    //    (stored as `table`), and a foreign key into `sessions` that
    //    makes the delete fail.
    sqlx::query("INSERT INTO users (username, password_hash) VALUES ('u', 'h')")
        .execute(&db)
        .await
        .unwrap();
    let crafts: [(&str, &[&'static str], &str); 3] = [
        (
            "trigger-case",
            &[
                "PRAGMA writable_schema = ON",
                "CREATE TRIGGER keep BEFORE DELETE ON sessions BEGIN SELECT 1; END",
                "UPDATE sqlite_master SET type = 'Trigger' WHERE type = 'trigger'",
            ],
            "views, triggers",
        ),
        (
            "virtual",
            &["CREATE VIRTUAL TABLE planted USING fts5(token)"],
            "virtual tables",
        ),
        (
            "fk-anchor",
            &[
                "INSERT INTO sessions (token, user_id) VALUES ('planted', 1)",
                "CREATE TABLE anchor (token TEXT REFERENCES sessions(token))",
                "INSERT INTO anchor VALUES ('planted')",
            ],
            "sessions could not be cleared",
        ),
    ];
    for (tag, statements, needle) in crafts {
        let crafted = paths.data_dir.join(format!("{tag}.db"));
        vacuum_into(&db, &crafted).await.unwrap();
        {
            // One connection: `writable_schema` is per connection.
            let copy = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect(&format!("sqlite://{}?mode=rw", crafted.display()))
                .await
                .unwrap();
            for sql in statements {
                sqlx::query(*sql)
                    .execute(&copy)
                    .await
                    .unwrap_or_else(|e| panic!("{tag}: {sql}: {e}"));
            }
            copy.close().await;
        }
        let archive = paths.data_dir.join(format!("{tag}.tar.gz"));
        write_archive(&archive, &manifest, &crafted, None, None).unwrap();
        invalid(
            stage_restore(&db, &paths, &backup_dir, &archive).await,
            needle,
        );
    }

    assert!(!paths.pending_dir().exists(), "nothing was staged");
    cleanup(&paths);
}

#[tokio::test]
async fn a_sanitized_backup_with_redacted_sessions_restores_to_first_run_setup() {
    // Older sanitized backups hold the admin's session as
    // `[REDACTED-session-N]`. The restore must send the first page load
    // to /setup, not leave an admin with an emptied hash.
    let paths = temp_paths("sanitized-sessions");
    let db = pool_at(&paths).await;
    sqlx::query("INSERT INTO users (username, password_hash) VALUES ('admin', 'h')")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions (token, user_id) VALUES ('live-session', 1)")
        .execute(&db)
        .await
        .unwrap();
    let snapshot = paths.data_dir.join("snap.db");
    vacuum_into(&db, &snapshot).await.unwrap();
    let scrubbed = paths.data_dir.join("scrubbed.db");
    sanitize::run_sanitize(&snapshot, &scrubbed).await.unwrap();
    let manifest = BackupManifest {
        ryokan_version: env!("CARGO_PKG_VERSION").to_string(),
        backup_timestamp: 1,
        max_migration_id: 0,
        includes_artwork: false,
        includes_key: false,
        sanitized: true,
        hostname: None,
        db_size_bytes: 0,
        artwork_size_bytes: 0,
    };
    let archive = paths.data_dir.join("old-sanitized.tar.gz");
    write_archive(&archive, &manifest, &scrubbed, None, None).unwrap();
    let backup_dir = paths.data_dir.join("backups");

    stage_restore(&db, &paths, &backup_dir, &archive)
        .await
        .expect("stage");
    let staged = open_file_db(&paths.pending_dir().join("ryokan.db")).await;
    assert_eq!(count(&staged, "SELECT COUNT(*) FROM users").await, 0);
    assert_eq!(count(&staged, "SELECT COUNT(*) FROM sessions").await, 0);
    staged.close().await;
    cleanup(&paths);
}

/// A PAX `x` record giving the next entry's `size`. The length prefix
/// counts its own digits.
fn pax_size_record(size: u64) -> Vec<u8> {
    let body = format!(" size={size}\n");
    let mut len = body.len() + 1;
    loop {
        let record = format!("{len}{body}");
        if record.len() == len {
            return record.into_bytes();
        }
        len = record.len();
    }
}

/// An archive of one regular file `name` whose ustar header says 0 bytes
/// while a PAX record says `pax_size`, followed by `data`.
fn archive_with_pax_size(out: &Path, name: &str, pax_size: u64, data: &[u8]) {
    let file = fs::File::create(out).unwrap();
    let mut tar = tar::Builder::new(GzEncoder::new(file, Compression::default()));
    let record = pax_size_record(pax_size);
    let mut pax = tar::Header::new_ustar();
    pax.set_entry_type(tar::EntryType::XHeader);
    pax.set_path(format!("PaxHeaders/{name}")).unwrap();
    pax.set_size(record.len() as u64);
    pax.set_mode(0o644);
    pax.set_cksum();
    tar.append(&pax, record.as_slice()).unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_path(name).unwrap();
    header.set_size(0);
    header.set_mode(0o644);
    header.set_cksum();
    // `append` writes whatever the reader yields, whatever the header says.
    tar.append(&header, data).unwrap();
    tar.into_inner().unwrap().finish().unwrap();
}

#[test]
fn extraction_caps_read_the_pax_size_not_the_header() {
    let paths = temp_paths("pax-size");
    let into = paths.data_dir.join("into");
    fs::create_dir_all(&into).unwrap();
    let invalid = |r: Result<(), RestoreError>, needle: &str| match r {
        Err(RestoreError::Invalid(msg)) => assert!(msg.contains(needle), "{msg}"),
        Err(other) => panic!("expected Invalid({needle}), got {other}"),
        Ok(()) => panic!("expected Invalid({needle}), got an extracted archive"),
    };

    // A 2 MiB manifest behind a ustar size of 0 must hit the 1 MiB cap.
    let mut manifest = b"{}".to_vec();
    manifest.resize(2 << 20, b' ');
    let big_manifest = paths.data_dir.join("big-manifest.tar.gz");
    archive_with_pax_size(
        &big_manifest,
        "manifest.json",
        manifest.len() as u64,
        &manifest,
    );
    invalid(
        extract_archive(&big_manifest, &into),
        "'manifest.json' is larger than a Ryokan backup's",
    );
    assert!(!into.join("manifest.json").exists(), "nothing was unpacked");

    // The total cap reads the same size, before any data is read.
    let huge = paths.data_dir.join("huge.tar.gz");
    archive_with_pax_size(&huge, "artwork/blob.jpg", RESTORE_MAX_TOTAL_BYTES + 1, b"");
    invalid(
        extract_archive(&huge, &into),
        "larger than any Ryokan backup",
    );
    cleanup(&paths);
}

#[cfg(unix)]
#[tokio::test]
async fn snapshots_and_staged_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let paths = temp_paths("modes");
    let db = pool_at(&paths).await;
    let backup_dir = paths.data_dir.join("backups");

    // The snapshot, and so the archive's header for it.
    let snapshot = paths.data_dir.join("snap.db");
    vacuum_into(&db, &snapshot).await.unwrap();
    assert_eq!(mode(&snapshot), 0o600);
    let out = paths.data_dir.join("out.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .unwrap();
    let file = fs::File::open(&out).unwrap();
    let mut tar = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let db_mode = tar
        .entries()
        .unwrap()
        .map(|e| e.unwrap())
        .find(|e| e.path().unwrap().as_ref() == Path::new("ryokan.db"))
        .map(|e| e.header().mode().unwrap() & 0o777);
    assert_eq!(db_mode, Some(0o600));

    // Headers saying 0644 (an older backup) still stage owner-only.
    let manifest = BackupManifest {
        ryokan_version: env!("CARGO_PKG_VERSION").to_string(),
        backup_timestamp: 1,
        max_migration_id: 0,
        includes_artwork: false,
        includes_key: true,
        sanitized: false,
        hostname: None,
        db_size_bytes: 0,
        artwork_size_bytes: 0,
    };
    let key = paths.data_dir.join("legacy.key");
    fs::write(&key, [7u8; 32]).unwrap();
    for file in [&snapshot, &key] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let legacy = paths.data_dir.join("legacy.tar.gz");
    write_archive(&legacy, &manifest, &snapshot, Some(&key), None).unwrap();
    stage_restore(&db, &paths, &backup_dir, &legacy)
        .await
        .expect("stage");
    let pending = paths.pending_dir();
    assert_eq!(mode(&pending.join("ryokan.db")), 0o600);
    assert_eq!(mode(&pending.join(".ryokan-key")), 0o600);
    cleanup(&paths);
}

#[tokio::test]
async fn work_databases_open_under_a_data_dir_with_url_characters() {
    // A `sqlite://` URL would cut the path at `?` and decode `%41` to `A`.
    let paths = temp_paths("url?chars%41");
    let db = pool_at(&paths).await;
    write_too_many_logs(&db).await;

    let out = paths.data_dir.join("out.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .expect("backup");
    assert!(read_archive(&out).contains_key("ryokan.db"));

    // The sanitized path's log trim, on its own.
    let copy = paths.data_dir.join("copy.db");
    vacuum_into(&db, &copy).await.unwrap();
    trim_logs(&copy).await.expect("trim");
    let trimmed = open_work_db(&copy).await.unwrap();
    assert_eq!(
        count(&trimmed, "SELECT COUNT(*) FROM logs").await,
        SANITIZED_LOG_ROWS
    );
    trimmed.close().await;
    cleanup(&paths);
}

/// A dropped caller must not release the lock mid-write or strand the
/// snapshot in the work dir.
#[tokio::test]
async fn a_backup_whose_caller_goes_away_still_finishes_and_tidies_up() {
    let paths = temp_paths("dropped");
    let db = pool_at(&paths).await;
    let _serial = SERIAL.lock().await;
    let out = paths.data_dir.join("backups/ryokan-backup-1.tar.gz");

    // The caller gives up almost at once.
    let abandoned = tokio::time::timeout(
        std::time::Duration::from_millis(1),
        super::create_backup(&db, &paths, BackupOptions::default(), &out),
    )
    .await;
    if abandoned.is_ok() {
        // The backup beat the timer on this run: nothing was dropped.
        cleanup(&paths);
        return;
    }

    // Whatever is still writing holds the lock until it is done.
    let _free = BACKUP_LOCK.lock().await;
    assert!(out.is_file(), "the archive was finished");
    let archive = read_archive(&out);
    assert!(archive.contains_key("ryokan.db"));
    let work = paths.data_dir.join(BACKUP_WORK_DIR_NAME);
    let left: Vec<_> = fs::read_dir(&work)
        .map(|entries| entries.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "no snapshot is left behind: {left:?}");
    cleanup(&paths);
}

/// The next backup clears a `.partial` a cut backup left, and nothing
/// else in the folder.
#[tokio::test]
async fn a_stale_partial_in_the_backup_folder_goes_with_the_next_backup() {
    let paths = temp_paths("partial");
    let db = pool_at(&paths).await;
    let dir = paths.data_dir.join("backups");
    fs::create_dir_all(&dir).unwrap();
    let stale = [
        "ryokan-backup-1700000000.tar.gz.partial",
        "auto-pre-restore-1700000000.tar.gz.partial",
    ];
    let kept = [
        "ryokan-backup-1700000000.tar.gz",
        "notes.partial",
        "ryokan-backup-nonsense.tar.gz.partial",
        "holiday.tar.gz.partial",
    ];
    for name in stale.iter().chain(kept.iter()) {
        fs::write(dir.join(name), b"x").unwrap();
    }
    // A folder that merely has a partial's name is not a file to remove.
    let odd = dir.join("ryokan-backup-1700000002.tar.gz.partial");
    fs::create_dir_all(&odd).unwrap();

    let out = dir.join("ryokan-backup-1700000003.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .expect("backup");

    for name in stale {
        assert!(!dir.join(name).exists(), "{name} is a leftover");
    }
    for name in kept {
        assert!(dir.join(name).exists(), "{name} is not Ryokan's to remove");
    }
    assert!(odd.is_dir());
    assert!(out.is_file());
    cleanup(&paths);
}

#[tokio::test]
async fn the_snapshot_does_not_say_its_own_backup_is_still_running() {
    let paths = temp_paths("own-row");
    let db = pool_at(&paths).await;
    for key in ["backup", "cleanup"] {
        crate::models::scheduled_tasks::touch_definition(&db, key, key, "daily", true)
            .await
            .unwrap();
        crate::models::scheduled_tasks::mark_started(&db, key, "Manual backup")
            .await
            .unwrap();
    }
    let out = paths.data_dir.join("out.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &out)
        .await
        .expect("backup");

    let extracted = paths.data_dir.join("extracted.db");
    fs::write(&extracted, &read_archive(&out)["ryokan.db"]).unwrap();
    let snapshot = open_file_db(&extracted).await;
    let status = |key: &'static str| {
        let snapshot = snapshot.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT last_status FROM scheduled_task_runs WHERE task_key = ?",
            )
            .bind(key)
            .fetch_one(&snapshot)
            .await
            .unwrap()
        }
    };
    assert_eq!(status("backup").await, "ok");
    // Another task that was running when the snapshot was taken is
    // truly cut off by a restore.
    assert_eq!(status("cleanup").await, "running");
    // The live row is the handler's to finish.
    let live: String =
        sqlx::query_scalar("SELECT last_status FROM scheduled_task_runs WHERE task_key = 'backup'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(live, "running");
    snapshot.close().await;
    cleanup(&paths);
}

/// Everything under the backup work dir, each folder's files indented
/// under it.
fn work_dir_listing(paths: &BackupPaths) -> Vec<String> {
    let Ok(entries) = fs::read_dir(paths.data_dir.join(BACKUP_WORK_DIR_NAME)) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .flat_map(|e| {
            let mut names = vec![e.file_name().to_string_lossy().into_owned()];
            if let Ok(inner) = fs::read_dir(e.path()) {
                names.extend(
                    inner
                        .filter_map(|i| i.ok())
                        .map(|i| format!("  {}", i.file_name().to_string_lossy())),
                );
            }
            names
        })
        .collect()
}

/// A download's request can go away while the snapshot is taken; the
/// backup runs on and must not leave its archive (key included) behind.
#[tokio::test]
async fn a_download_whose_request_goes_away_leaves_no_archive() {
    let paths = temp_paths("dropped-download");
    let db = pool_at(&paths).await;
    let _serial = SERIAL.lock().await;

    // The request gives up almost at once.
    let abandoned = tokio::time::timeout(
        std::time::Duration::from_millis(1),
        super::create_download(
            &db,
            &paths,
            BackupOptions::default(),
            "ryokan-backup-1.tar.gz",
        ),
    )
    .await;
    if abandoned.is_ok() {
        // The backup beat the timer on this run: nothing was dropped.
        cleanup(&paths);
        return;
    }

    // The lock frees when the backup ends; its folder goes a moment later.
    let _free = BACKUP_LOCK.lock().await;
    let mut left = work_dir_listing(&paths);
    for _ in 0..100 {
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        left = work_dir_listing(&paths);
    }
    assert!(
        left.is_empty(),
        "an abandoned download left this in the work dir: {left:?}"
    );
    cleanup(&paths);
}

/// The other ends of a download: one that is answered keeps its archive
/// for as long as the answer is held (the response body) and no longer,
/// and one that fails halfway through the archive leaves no folder.
#[tokio::test]
async fn a_download_s_folder_lasts_as_long_as_its_answer() {
    let paths = temp_paths("download-folder");
    let db = pool_at(&paths).await;
    let _serial = SERIAL.lock().await;

    let archive = super::create_download(
        &db,
        &paths,
        BackupOptions::default(),
        "ryokan-backup-1.tar.gz",
    )
    .await
    .expect("a download");
    assert!(read_archive(&archive.path).contains_key(".ryokan-key"));
    assert_eq!(
        work_dir_listing(&paths).len(),
        2,
        "the download's folder and its archive, no snapshot: {:?}",
        work_dir_listing(&paths)
    );
    drop(archive);
    assert!(
        work_dir_listing(&paths).is_empty(),
        "the folder goes with the answer: {:?}",
        work_dir_listing(&paths)
    );

    // A cover that cannot be read fails the backup after the database and
    // the key have been written. Root reads it all the same.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cover = paths.artwork_dir.join("blobs/aa.jpg");
        fs::set_permissions(&cover, fs::Permissions::from_mode(0o000)).unwrap();
        let failed = super::create_download(
            &db,
            &paths,
            BackupOptions {
                include_artwork: true,
                sanitize: false,
            },
            "ryokan-backup-2.tar.gz",
        )
        .await;
        assert_eq!(failed.is_err(), fs::File::open(&cover).is_err());
        drop(failed);
        assert!(
            work_dir_listing(&paths).is_empty(),
            "a download that failed halfway leaves nothing: {:?}",
            work_dir_listing(&paths)
        );
    }
    cleanup(&paths);
}

/// On a tight disk a near-full-size leftover `.partial` is why there is no
/// room, so it must go before the room is measured.
#[tokio::test]
async fn a_stale_partial_goes_before_the_room_is_measured() {
    let paths = temp_paths("partial-no-room");
    let db = pool_at(&paths).await;
    let dir = paths.data_dir.join("backups");
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join("ryokan-backup-1700000000.tar.gz.partial");
    fs::write(&stale, b"x").unwrap();

    // A database that reads as larger than the room there is: a sparse
    // file of the free space and a little more. Only its size is read;
    // the snapshot is taken through the pool.
    let Some(free) = free_bytes(&dir) else {
        cleanup(&paths);
        return;
    };
    let mut crowded = paths.clone();
    crowded.db_path = paths.data_dir.join("huge.db");
    let sparse = fs::File::create(&crowded.db_path).unwrap();
    if sparse.set_len(free.saturating_add(1 << 20)).is_err() {
        // A filesystem that cannot hold a file that large.
        cleanup(&paths);
        return;
    }
    drop(sparse);

    let refused = create_backup(
        &db,
        &crowded,
        BackupOptions::default(),
        &dir.join("ryokan-backup-1700000003.tar.gz"),
    )
    .await;
    assert!(
        matches!(refused, Err(BackupError::NoSpace { .. })),
        "refused for want of room: {refused:?}"
    );
    assert!(
        !stale.exists(),
        "the leftover goes even when this backup is refused"
    );
    cleanup(&paths);
}

/// A stop cuts a backup where it stands. What that leaves in the work
/// dir (a snapshot, a download's archive with the key) goes on the way
/// out; an upload being staged is left for the next start.
#[test]
fn a_stop_clears_the_backup_work_dir_and_leaves_the_staging_dir() {
    let paths = temp_paths("stop-clears");
    let snapshot = paths.data_dir.join(BACKUP_WORK_DIR_NAME).join("abc");
    let download = paths
        .data_dir
        .join(BACKUP_WORK_DIR_NAME)
        .join("download-0123456789abcdef");
    let staging = paths.data_dir.join(RESTORE_WORK_DIR_NAME).join("def");
    for dir in [&snapshot, &download, &staging] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(snapshot.join("ryokan.db"), b"db").unwrap();
    fs::write(download.join("ryokan-backup-1.tar.gz"), b"archive").unwrap();
    fs::write(staging.join("upload.tar.gz"), b"upload").unwrap();

    clear_backup_work_dir(&paths);

    assert!(work_dir_listing(&paths).is_empty());
    assert!(staging.join("upload.tar.gz").is_file());
    assert!(paths.key_path.is_file(), "nothing else in the data dir");
    // Nothing to clear is not an error.
    clear_backup_work_dir(&paths);
    cleanup(&paths);
}

/// The backup folder inside the media root, with the library share not
/// mounted: neither a scheduled backup nor the one before a restore makes
/// the media root again on the local disk, where an import waiting for
/// the share would then land.
#[tokio::test]
async fn a_backup_makes_no_missing_media_root() {
    let paths = temp_paths("unmounted");
    let db = pool_at(&paths).await;
    let share = paths.data_dir.parent().unwrap().join("nas");
    let media_root = share.join("anime");
    let backup_dir = media_root.join("backups");
    let cfg = Config {
        media_root: media_root.display().to_string(),
        backup_directory: backup_dir.display().to_string(),
        ..Config::default()
    };
    config::save_config(&db, &cfg).await.unwrap();

    let err = run_to_folder(&db, &paths, &cfg).await.unwrap_err();
    assert!(
        err.to_string().contains("neither is the media root"),
        "{err}"
    );
    assert!(
        !share.exists(),
        "a scheduled backup made {}",
        share.display()
    );

    // A download goes nowhere near the library.
    let upload = paths.data_dir.join("upload.tar.gz");
    create_backup(&db, &paths, BackupOptions::default(), &upload)
        .await
        .unwrap();
    let err = stage_restore(&db, &paths, &backup_dir, &upload)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("neither is the media root"),
        "{err}"
    );
    assert!(!share.exists(), "a restore made {}", share.display());
    assert!(!paths.pending_dir().exists());

    // The default folder is beside the database: made with the library away.
    let beside = Config {
        backup_directory: String::new(),
        ..cfg.clone()
    };
    let run = run_to_folder(&db, &paths, &beside).await.unwrap();
    assert!(run.dir.join(&run.file_name).is_file());
    assert!(!share.exists());

    // The share is back: the folder is made and the backup lands in it.
    fs::create_dir_all(&media_root).unwrap();
    let run = run_to_folder(&db, &paths, &cfg).await.unwrap();
    assert!(backup_dir.join(&run.file_name).is_file());
    cleanup(&paths);
}

/// The media root can be reached by another name than the backup folder's.
#[cfg(unix)]
#[test]
fn a_backup_folder_reaching_the_media_root_through_a_link_is_inside_it() {
    let tmp = tempfile::tempdir().unwrap();
    // The mount point is there and empty.
    let mount = tmp.path().join("nas");
    fs::create_dir(&mount).unwrap();
    let link = tmp.path().join("media");
    std::os::unix::fs::symlink(&mount, &link).unwrap();
    for (dir, root) in [
        (link.join("anime/backups"), mount.join("anime")),
        (mount.join("anime/backups"), link.join("anime")),
    ] {
        let err = make_backup_dir(&dir, root.to_str().unwrap()).unwrap_err();
        assert!(err.contains("neither is the media root"), "{err}");
        assert!(!mount.join("anime").exists());
    }
    // A folder that only starts with the same letters is not inside it.
    let sibling = mount.join("anime-backups");
    make_backup_dir(&sibling, mount.join("anime").to_str().unwrap()).unwrap();
    assert!(sibling.is_dir());
    assert!(!mount.join("anime").exists());
}

/// Some network and FUSE mounts answer with a size of zero, like `/proc`.
/// That is no full disk.
#[cfg(target_os = "linux")]
#[test]
fn a_mount_that_gives_no_size_has_no_known_free_space() {
    assert_eq!(free_bytes(Path::new("/proc/self")), None);
    assert!(free_bytes(&std::env::temp_dir()).is_some());
}

/// An error means nothing changed, the key of an install that had none
/// included.
#[cfg(unix)]
#[test]
fn a_restore_that_cannot_be_placed_leaves_no_key_behind() {
    let paths = temp_paths("unplaced-no-key");
    stage_by_hand(&paths);
    fs::remove_file(&paths.key_path).unwrap();
    let Some(locked) = crate::test_support::LockedFolders::new(&[&paths.pending_dir()]) else {
        return;
    };

    let err = apply_pending_restore(&paths).unwrap_err();

    assert!(!paths.key_path.exists(), "{err}");
    drop(locked);
    cleanup(&paths);
}
