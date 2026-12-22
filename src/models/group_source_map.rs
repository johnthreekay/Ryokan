//! Release group to source map, the group-prior layer of source
//! classification: evidence for groups whose file names carry no source
//! keyword.
//!
//! Seeded on every migration and editable in Settings. User edits set
//! `is_user_edit = 1`, which the seed passes never touch.

use sqlx::{Row, SqlitePool};

use crate::services::source::{Source, WebKind};

/// A group to source mapping.
#[derive(Debug, Clone)]
pub struct GroupSourceEntry {
    pub group_name: String,
    pub source: Source,
    pub confidence: f32,
    pub is_user_edit: bool,
    pub notes: String,
    /// Web sub-tier hint, ignored unless `source == Source::Web`. Only
    /// `WebRip` matters: it lets a CF `SourceSpecification` value 4 match
    /// a group that ships re-encoded WEB without a file-name token.
    pub web_kind: WebKind,
}

/// WEB-Rip-only groups, layered onto `SEED_DEFAULTS` by the seed pass.
/// Don't seed `WebDl`: it would label seeded groups "WEBDL-1080p" and
/// everyone else "WEB-1080p".
pub const SEED_WEB_KIND: &[(&str, WebKind)] = &[
    // Its Wajutsushi batch names no source and is a re-encoded stream.
    ("EMBER", WebKind::WebRip),
];

// ─────────────────────────────────────────────────────────────────────────
// Seed data
// ─────────────────────────────────────────────────────────────────────────

/// Built-in seed mappings applied on every migration.
///
/// From TRaSH Guides' Sonarr anime CFs (<https://github.com/TRaSH-Guides/Guides>):
/// `anime-bd-tier-*`, `anime-web-tier-*` and `anime-raws`. A group is
/// listed only if it appears exclusively in the BD tiers or exclusively in
/// the WEB tiers. Groups in both (sam, FLE, Vodes, MTBB, Commie, Judas, ...)
/// are left out so other evidence decides instead of a guess. TRaSH's
/// `anime-lq-groups` list governs scoring, not source, and is omitted.
///
/// Confidence is 0.95: a single-source group's name is a strong signal.
pub const SEED_DEFAULTS: &[(&str, Source, f32, &str)] = &[
    // ── Legacy BD encoders (outside the current TRaSH CFs) ───────────────
    (
        "VCB-Studio",
        Source::BluRay,
        0.95,
        "legacy BD encode specialist",
    ),
    ("Coalgirls", Source::BluRay, 0.95, "legacy BD encoder"),
    // ── TRaSH BD Tier 01 ──────────────────────────────────────────────────
    ("DemiHuman", Source::BluRay, 0.95, "TRaSH BD tier 01"),
    ("Flugel", Source::BluRay, 0.95, "TRaSH BD tier 01"),
    ("Moxie", Source::BluRay, 0.95, "TRaSH BD tier 01"),
    ("NAN0", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    // ── TRaSH BD Tier 02 ──────────────────────────────────────────────────
    ("Aergia", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("FateSucks", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("hchcsen", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("hydes", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("JOHNTiTOR", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("JySzE", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("koala", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("Kulot", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("Lulu", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("Meakes", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("Orphan", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("PMR", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("WAP", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    ("YURI", Source::BluRay, 0.95, "TRaSH BD tier 02"),
    // ── TRaSH BD Tier 03 ──────────────────────────────────────────────────
    ("ARC", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("BBT-RMX", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("cappybara", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("ChucksMux", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("CRUCiBLE", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("CUNNY", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Cunnysseur", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Doc", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("fig", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Headpatter", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Inka-Subs", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("LaCroiX", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Legion", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Mehul", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Mysteria", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Netaro", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Noiy", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("npz", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("NTRX", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("P9", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("RaiN", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("RMX", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("RUDY", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Sekkon", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("Serendipity", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    // sgt is listed in TRaSH BD tier 03 but has also released WEB on Nyaa,
    // so treat it as source-ambiguous and let other evidence decide.
    ("SubsMix", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    ("uba", Source::BluRay, 0.95, "TRaSH BD tier 03"),
    // ── TRaSH BD Tier 04 ──────────────────────────────────────────────────
    ("ABdex", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Afro", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("aRMX", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("BiRJU", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("BKC", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("CBT", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Chimera", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("derp", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("DIY", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("EXP", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("grimf", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("IK", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Iznjie_Biznjie", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Kaleido-subs", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Kametsu", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Kawatare", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("KH", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("LazyRemux", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Metal", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("MK", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("neko-kBaraka", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("OZR", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("pog42", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Quetzal", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Shimatta", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Smoke", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Spirale", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("UDF", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("UQW", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Vanilla", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("Virtuality", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    ("VULCAN", Source::BluRay, 0.95, "TRaSH BD tier 04"),
    // ── TRaSH BD Tier 05 ──────────────────────────────────────────────────
    ("Animorphs", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("AOmundson", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("ASC", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("B00BA", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Beatrice-Raws", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Cait-Sidhe", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("CsS", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("CTR", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("D4C", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("deanzel", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Drag", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("eldon", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Freehold", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("GHS", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Hark0N", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Holomux", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Judgment", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("MC", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("mottoj", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    // NH (BD tier 05) also ships WEB encodes, so it is left out.
    ("NTRM", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("o7", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("QM", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Thighs", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("TTGA", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("UltraRemux", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("WBDP", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("WSE", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    ("Yuki", Source::BluRay, 0.95, "TRaSH BD tier 05"),
    // ── TRaSH BD Tier 06 ──────────────────────────────────────────────────
    ("ANE", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("Bunny-Apocalypse", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("CyC", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("Datte13", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("EJF", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("GetItTwisted", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("iKaos", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("karios", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("Pookie", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("RASETSU", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("Starbez", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("Yoghurt", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    ("YURASUKA", Source::BluRay, 0.95, "TRaSH BD tier 06"),
    // ── TRaSH BD Tier 07 ──────────────────────────────────────────────────
    ("AC", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Almighty", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("BlurayDesuYo", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Bolshevik", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Brrrrrrr", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Crow", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Dekinai", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Dragon-Releases", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("DragsterPS", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("E-D", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Exiled-Destiny", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("FFF", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Final8", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Geonope", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("iAHD", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("inid4c", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Koten_Gars", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("kuchikirukia", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("LCE", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("NTW", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("orz", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("RAI", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("REVO", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("SCP-2223", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Senjou", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("SEV", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("THORA", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    ("Vivid", Source::BluRay, 0.95, "TRaSH BD tier 07"),
    // ── TRaSH BD Tier 08 ──────────────────────────────────────────────────
    ("AkihitoSubs", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    ("Arukoru", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    ("EDGE", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    // TRaSH lists EMBER as BD tier 08, but what it ships without a source
    // in the title is almost always a WebRip re-encode (see SEED_WEB_KIND).
    // Its BD rips say `[BDRip]`, which beats this prior. Their files don't
    // show it: the dub is the stream's E-AC-3 and the subtitles are ASS.
    (
        "EMBER",
        Source::Web,
        0.85,
        "WebRip re-encoder (occasional BD)",
    ),
    ("GHOST", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    // Judas (BD tier 08) also ships weekly WEB rips, so it is left out.
    ("naiyas", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    ("Nep_Blanc", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    ("Prof", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    ("Shiro", Source::BluRay, 0.95, "TRaSH BD tier 08"),
    // ── TRaSH anime-raws (Japanese BD raw encoders) ───────────────────────
    ("Asuka-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Daddy-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Fumi-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Iriza-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Kawaiika-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Koi-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Lilith-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("LowPower-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Moozzi2", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Nanako-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("NC-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("neko-raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("New-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Ohys-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Pandoratv-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Raws-Maji", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("ReinForce", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Scryous-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Seicher-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    ("Shiniori-Raws", Source::BluRay, 0.95, "TRaSH anime raws"),
    // ── TRaSH WEB Tier 01 ─────────────────────────────────────────────────
    ("Setsugen", Source::Web, 0.95, "TRaSH WEB tier 01"),
    ("Z4ST1N", Source::Web, 0.95, "TRaSH WEB tier 01"),
    // ── TRaSH WEB Tier 02 ─────────────────────────────────────────────────
    ("0x539", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("Cyan", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("Cytox", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("Gao", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("Half-Baked", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("HatSubs", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("MALD", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("Not-Vodes", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("Slyfox", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("SoLCE", Source::Web, 0.95, "TRaSH WEB tier 02"),
    ("tenshi", Source::Web, 0.95, "TRaSH WEB tier 02"),
    // ── TRaSH WEB Tier 03 ─────────────────────────────────────────────────
    ("AnoZu", Source::Web, 0.95, "TRaSH WEB tier 03"),
    ("Dooky", Source::Web, 0.95, "TRaSH WEB tier 03"),
    ("Kitsune", Source::Web, 0.95, "TRaSH WEB tier 03"),
    ("SubsPlus+", Source::Web, 0.95, "TRaSH WEB tier 03"),
    // ── TRaSH WEB Tier 04 ─────────────────────────────────────────────────
    ("Erai-raws", Source::Web, 0.95, "TRaSH WEB tier 04"),
    ("ToonsHub", Source::Web, 0.95, "TRaSH WEB tier 04"),
    ("VARYG", Source::Web, 0.95, "TRaSH WEB tier 04"),
    // ── TRaSH WEB Tier 05 ─────────────────────────────────────────────────
    ("BlueLobster", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("GST", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("HorribleRips", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("HorribleSubs", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("KAN3D2M", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("KiyoshiStar", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("Lia", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("NanDesuKa", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("PlayWeb", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("SobsPlease", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("Some-Stuffs", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("SubsPlease", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("URANIME", Source::Web, 0.95, "TRaSH WEB tier 05"),
    ("ZigZag", Source::Web, 0.95, "TRaSH WEB tier 05"),
    // ── TRaSH WEB Tier 06 ─────────────────────────────────────────────────
    ("DameDesuYo", Source::Web, 0.95, "TRaSH WEB tier 06"),
    ("Doki", Source::Web, 0.95, "TRaSH WEB tier 06"),
    ("Kaleido", Source::Web, 0.95, "TRaSH WEB tier 06"),
    ("Kantai", Source::Web, 0.95, "TRaSH WEB tier 06"),
    ("KawaSubs", Source::Web, 0.95, "TRaSH WEB tier 06"),
];

// ─────────────────────────────────────────────────────────────────────────
// Migration + seeding
// ─────────────────────────────────────────────────────────────────────────

/// Create the table and refresh the seeds. Runs on every startup.
///
/// The primary key is `COLLATE NOCASE`, so lookups are case-insensitive.
/// Non-user rows are cleared before re-seeding so [`SEED_DEFAULTS`] is the
/// single source of truth: removals and reclassifications in code take
/// effect on the next startup.
pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS group_source_map (
            group_name    TEXT PRIMARY KEY COLLATE NOCASE,
            source        TEXT NOT NULL,
            confidence    REAL NOT NULL,
            is_user_edit  INTEGER NOT NULL DEFAULT 0,
            notes         TEXT NOT NULL DEFAULT '',
            updated_at    DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query("ALTER TABLE group_source_map ADD COLUMN web_kind TEXT NOT NULL DEFAULT ''")
        .execute(db)
        .await
        .ok();

    sqlx::query("DELETE FROM group_source_map WHERE is_user_edit = 0")
        .execute(db)
        .await?;

    seed_defaults(db).await?;
    reconcile_seed_drift(db).await?;

    Ok(())
}

/// Insert any missing seed rows. Existing rows, user edits included, are
/// left alone (`INSERT OR IGNORE`). One transaction, so boot pays one fsync
/// instead of one per row.
pub async fn seed_defaults(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for (name, source, confidence, notes) in SEED_DEFAULTS {
        sqlx::query(
            "INSERT OR IGNORE INTO group_source_map (group_name, source, confidence, is_user_edit, notes)
             VALUES (?, ?, ?, 0, ?)",
        )
        .bind(name)
        .bind(source.as_str())
        .bind(*confidence)
        .bind(notes)
        .execute(&mut *tx)
        .await?;
    }
    // Web sub-tier hints. Update-only, so user edits are left alone.
    for (name, web_kind) in SEED_WEB_KIND {
        sqlx::query(
            "UPDATE group_source_map
             SET web_kind = ?
             WHERE group_name = ? AND is_user_edit = 0",
        )
        .bind(web_kind.as_str())
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `(group_name, prior_source)` pairs whose episode rows are wiped back to
/// unclassified after a seed flip, so the library sweep re-runs them (it
/// never retries a row that already has a source). A row matches on group
/// (case-insensitive), `source == prior_source` and `manual_override = 0`.
const SEED_DRIFT_EPISODE_RESETS: &[(&str, &str)] = &[
    // EMBER was seeded as BD before it was moved to WEB / WebRip.
    ("EMBER", "BluRay"),
];

/// Realign non-user rows to the current `SEED_DEFAULTS` and
/// `SEED_WEB_KIND`, since `seed_defaults` never updates an existing row.
/// Idempotent; user edits are kept.
///
/// The matching episode reset is [`reconcile_episode_seed_drift`], kept
/// apart because the `episode_quality_tags` columns it touches may not
/// exist yet when [`migrate`] runs on a fresh database.
pub async fn reconcile_seed_drift(db: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for (name, source, confidence, notes) in SEED_DEFAULTS {
        sqlx::query(
            "UPDATE group_source_map
             SET source = ?, confidence = ?, notes = ?
             WHERE group_name = ? AND is_user_edit = 0",
        )
        .bind(source.as_str())
        .bind(*confidence)
        .bind(notes)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }
    for (name, web_kind) in SEED_WEB_KIND {
        sqlx::query(
            "UPDATE group_source_map
             SET web_kind = ?
             WHERE group_name = ? AND is_user_edit = 0",
        )
        .bind(web_kind.as_str())
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Ledger of one-shot migrations: one row per stable id (for example
/// `"seed_drift_episode_v1"`), written after the migration runs. Most
/// migrations are idempotent `ALTER TABLE ... .ok()` and don't need it.
pub(crate) async fn ensure_schema_migrations_table(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             id TEXT PRIMARY KEY,
             applied_at DATETIME DEFAULT CURRENT_TIMESTAMP
         )",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) async fn migration_already_applied(
    db: &SqlitePool,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schema_migrations WHERE id = ?")
        .bind(id)
        .fetch_one(db)
        .await?;
    Ok(row > 0)
}

pub(crate) async fn mark_migration_applied(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT OR IGNORE INTO schema_migrations (id) VALUES (?)")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Ledger id of the episode reset. Bump the suffix (`_v2`) to run a new
/// reset once.
const SEED_DRIFT_EPISODE_V1_MIGRATION_ID: &str = "seed_drift_episode_v1";

/// Wipe the episode rows listed in [`SEED_DRIFT_EPISODE_RESETS`],
/// `classification_attempted_at` included, so the library sweep
/// reclassifies them. Call after the `episode_quality_tags` columns exist.
/// Manual overrides are kept.
///
/// Gated on a one-shot ledger id: the match also fits correct ffprobe
/// verdicts (EMBER's rare BD rips), which a reset on every boot would keep
/// wiping.
pub async fn reconcile_episode_seed_drift(db: &SqlitePool) -> Result<(), sqlx::Error> {
    ensure_schema_migrations_table(db).await?;
    if migration_already_applied(db, SEED_DRIFT_EPISODE_V1_MIGRATION_ID).await? {
        return Ok(());
    }

    let mut tx = db.begin().await?;
    for (group, prior_source) in SEED_DRIFT_EPISODE_RESETS {
        sqlx::query(
            // Clear `quality_tag` too, or the page shows the old label
            // until the next sweep re-stamps the row.
            "UPDATE episode_quality_tags
             SET source = '',
                 resolution = '',
                 is_remux = 0,
                 is_bdmv = 0,
                 web_kind = '',
                 quality_tag = '',
                 classification_confidence = 0,
                 needs_review = 0,
                 classification_evidence = '',
                 classification_attempted_at = NULL
             WHERE release_group = ? COLLATE NOCASE
               AND source = ?
               AND COALESCE(manual_override, 0) = 0",
        )
        .bind(group)
        .bind(prior_source)
        .execute(&mut *tx)
        .await?;
    }
    mark_migration_applied(&mut tx, SEED_DRIFT_EPISODE_V1_MIGRATION_ID).await?;
    tx.commit().await?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// CRUD
// ─────────────────────────────────────────────────────────────────────────

/// Look up a group by name, case-insensitively.
pub async fn get(
    db: &SqlitePool,
    group_name: &str,
) -> Result<Option<GroupSourceEntry>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT group_name, source, confidence, is_user_edit, notes,
                COALESCE(web_kind, '') AS web_kind
         FROM group_source_map WHERE group_name = ?",
    )
    .bind(group_name)
    .fetch_optional(db)
    .await?;

    Ok(row.map(row_to_entry))
}

/// All entries, alphabetically.
pub async fn list_all(db: &SqlitePool) -> Result<Vec<GroupSourceEntry>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT group_name, source, confidence, is_user_edit, notes,
                COALESCE(web_kind, '') AS web_kind
         FROM group_source_map ORDER BY group_name COLLATE NOCASE ASC",
    )
    .fetch_all(db)
    .await?;

    Ok(rows.into_iter().map(row_to_entry).collect())
}

/// Insert or update an entry as a user edit, which the seeds never revert.
pub async fn upsert_user_edit(
    db: &SqlitePool,
    group_name: &str,
    source: Source,
    confidence: f32,
    notes: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO group_source_map (group_name, source, confidence, is_user_edit, notes, updated_at)
         VALUES (?, ?, ?, 1, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(group_name) DO UPDATE SET
             source = excluded.source,
             confidence = excluded.confidence,
             is_user_edit = 1,
             notes = excluded.notes,
             updated_at = CURRENT_TIMESTAMP",
    )
    .bind(group_name)
    .bind(source.as_str())
    .bind(confidence.clamp(0.0, 1.0))
    .bind(notes)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete(db: &SqlitePool, group_name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM group_source_map WHERE group_name = ?")
        .bind(group_name)
        .execute(db)
        .await?;
    Ok(())
}

fn row_to_entry(row: sqlx::sqlite::SqliteRow) -> GroupSourceEntry {
    let source_str: String = row.get("source");
    let is_user_edit_int: i64 = row.get("is_user_edit");
    let web_kind_str: String = row.try_get("web_kind").unwrap_or_default();
    GroupSourceEntry {
        group_name: row.get("group_name"),
        source: Source::from_str(&source_str),
        confidence: row.get::<f64, _>("confidence") as f32,
        is_user_edit: is_user_edit_int != 0,
        notes: row.get("notes"),
        web_kind: WebKind::from_str(&web_kind_str),
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Manual-override feedback loop
// ─────────────────────────────────────────────────────────────────────────

/// A group to source mapping inferred from the user's manual overrides,
/// offered on Settings' Release Groups tab.
#[derive(Debug, Clone)]
pub struct GroupSuggestion {
    pub group_name: String,
    pub source: Source,
    /// Episodes the user pinned to this (group, source) pair.
    pub episode_count: i64,
    /// The mapped source when it disagrees with the overrides. `None` for
    /// a group with no mapping.
    pub existing_source: Option<Source>,
}

/// (group, source) pairs with at least `min_count` manual overrides that
/// are unmapped or mapped to another source, most-supported first. Rows
/// with no `release_group` (files Ryokan never grabbed) are skipped. Two
/// is the smallest sensible `min_count`: one override is noise.
pub async fn compute_suggestions(
    db: &SqlitePool,
    min_count: i64,
) -> Result<Vec<GroupSuggestion>, sqlx::Error> {
    // NOCASE on the GROUP BY and the join, matching the table's own key.
    let rows = sqlx::query(
        "SELECT t.release_group AS release_group,
                t.source         AS source,
                COUNT(*)         AS cnt,
                g.source         AS existing_source
         FROM episode_quality_tags t
         LEFT JOIN group_source_map g
                ON g.group_name = t.release_group COLLATE NOCASE
         WHERE COALESCE(t.manual_override, 0) = 1
           AND t.release_group != ''
           AND t.source != ''
         GROUP BY t.release_group COLLATE NOCASE, t.source
         HAVING cnt >= ?
         ORDER BY cnt DESC, t.release_group COLLATE NOCASE ASC",
    )
    .bind(min_count)
    .fetch_all(db)
    .await?;

    let mut suggestions = Vec::new();
    for row in rows {
        let group_name: String = row.get("release_group");
        let source_str: String = row.get("source");
        let episode_count: i64 = row.get("cnt");
        let existing_source_str: Option<String> = row.get("existing_source");

        let source = Source::from_str(&source_str);
        if source == Source::Unknown {
            continue;
        }

        // No mapping: new suggestion. Agreeing mapping: skip.
        // Disagreeing mapping: suggestion with `existing_source`.
        let existing_source = match existing_source_str {
            Some(s) => {
                let parsed = Source::from_str(&s);
                if parsed == source {
                    continue;
                }
                Some(parsed)
            }
            None => None,
        };

        suggestions.push(GroupSuggestion {
            group_name,
            source,
            episode_count,
            existing_source,
        });
    }

    Ok(suggestions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::SqlitePool;

    async fn fresh_db() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        migrate(&db).await.expect("group_source_map::migrate");
        db
    }

    // ─── schema_migrations ledger round-trip ────────────────

    #[tokio::test]
    async fn ensure_schema_migrations_table_is_idempotent() {
        let db = fresh_db().await;
        ensure_schema_migrations_table(&db)
            .await
            .expect("first create");
        ensure_schema_migrations_table(&db)
            .await
            .expect("second create must also succeed");
    }

    #[tokio::test]
    async fn migration_already_applied_returns_false_for_unknown_id() {
        let db = fresh_db().await;
        ensure_schema_migrations_table(&db).await.unwrap();
        assert!(
            !migration_already_applied(&db, "some_random_migration_id")
                .await
                .unwrap(),
            "unknown migration id should report as not-applied"
        );
    }

    #[tokio::test]
    async fn mark_then_check_round_trip() {
        let db = fresh_db().await;
        ensure_schema_migrations_table(&db).await.unwrap();
        let mut tx = db.begin().await.unwrap();
        mark_migration_applied(&mut tx, "test_marker_v1")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(
            migration_already_applied(&db, "test_marker_v1")
                .await
                .unwrap(),
            "marker should report as applied after mark"
        );
    }

    #[tokio::test]
    async fn mark_migration_applied_is_idempotent_via_insert_or_ignore() {
        let db = fresh_db().await;
        ensure_schema_migrations_table(&db).await.unwrap();
        for _ in 0..3 {
            let mut tx = db.begin().await.unwrap();
            mark_migration_applied(&mut tx, "test_dup_marker")
                .await
                .expect("repeated mark should not error");
            tx.commit().await.unwrap();
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM schema_migrations WHERE id = 'test_dup_marker'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(count, 1, "repeated mark must keep ledger rows at 1");
    }

    #[tokio::test]
    async fn different_migration_ids_are_independent() {
        let db = fresh_db().await;
        ensure_schema_migrations_table(&db).await.unwrap();
        let mut tx = db.begin().await.unwrap();
        mark_migration_applied(&mut tx, "migration_a")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(migration_already_applied(&db, "migration_a").await.unwrap());
        assert!(
            !migration_already_applied(&db, "migration_b").await.unwrap(),
            "marking A must not flip B"
        );
    }
}
