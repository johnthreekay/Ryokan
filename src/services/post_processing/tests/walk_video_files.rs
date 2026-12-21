//! `walk_video_files`, the directory walk used when a client's file list
//! comes back empty for a finished download (SAB's `mode=get_files` only
//! answers for queue items, not history).

use std::fs;
use std::io::Write;

use crate::services::post_processing::walk_video_files;

/// SAB's usual shape: the video directly in the job's storage directory.
#[test]
fn walks_one_level_deep_for_sab_shape() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path();
    let mut f = fs::File::create(storage.join("[Erai-raws].One.Piece-1158.mkv")).unwrap();
    f.write_all(b"fake mkv contents").unwrap();
    drop(f);

    let files = walk_video_files(storage);
    assert_eq!(files.len(), 1, "expected one .mkv at the storage root");
    assert_eq!(files[0].name, "[Erai-raws].One.Piece-1158.mkv");
    assert_eq!(files[0].progress, 1.0);
    assert!(files[0].wanted);
    assert_eq!(files[0].size, b"fake mkv contents".len() as i64);
}

/// Leftovers of an extraction (`.nfo`, `.srt`, par2) are not videos.
#[test]
fn filters_non_video_extensions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path();
    fs::write(storage.join("show.mkv"), b"video").unwrap();
    fs::write(storage.join("show.nfo"), b"metadata").unwrap();
    fs::write(storage.join("show.srt"), b"subtitles").unwrap();
    fs::write(storage.join("readme.txt"), b"notes").unwrap();
    fs::write(storage.join("show.par2"), b"parity").unwrap();

    let files = walk_video_files(storage);
    assert_eq!(files.len(), 1, "only the .mkv must survive the filter");
    assert_eq!(files[0].name, "show.mkv");
}

#[test]
fn walks_multi_file_storage() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path();
    fs::write(storage.join("E01.mkv"), b"a").unwrap();
    fs::write(storage.join("E02.mkv"), b"b").unwrap();
    fs::write(storage.join("E03.mp4"), b"c").unwrap();

    let mut files = walk_video_files(storage);
    files.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].name, "E01.mkv");
    assert_eq!(files[1].name, "E02.mkv");
    assert_eq!(files[2].name, "E03.mp4");
}

/// Names are relative to the walk root, so `source_base.join(name)` is the
/// file.
#[test]
fn returns_paths_relative_to_walk_root() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path();
    let inner = storage.join("[smol] Monogatari Series");
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("01.mkv"), b"a").unwrap();
    fs::write(inner.join("02.mkv"), b"b").unwrap();

    let mut files = walk_video_files(storage);
    files.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(files.len(), 2);
    if cfg!(unix) {
        assert_eq!(files[0].name, "[smol] Monogatari Series/01.mkv");
        assert_eq!(files[1].name, "[smol] Monogatari Series/02.mkv");
    }
}

#[test]
fn empty_directory_returns_empty_vec() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let files = walk_video_files(tmp.path());
    assert!(files.is_empty());
}

/// A misconfigured download path that doesn't exist on Ryokan's host.
#[test]
fn nonexistent_path_returns_empty_vec_without_panic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bogus = tmp.path().join("does-not-exist");
    let files = walk_video_files(&bogus);
    assert!(files.is_empty());
}

/// The walk stops below depth 4.
#[test]
fn caps_recursion_depth() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path();
    fs::write(storage.join("d0.mkv"), b"x").unwrap();
    let mut path = storage.to_path_buf();
    for i in 1..=6 {
        path = path.join(format!("level{i}"));
        fs::create_dir(&path).unwrap();
        fs::write(path.join(format!("d{i}.mkv")), b"x").unwrap();
    }
    let mut files = walk_video_files(storage);
    files.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(
        files.len(),
        5,
        "expected videos at depths 0-4 inclusive; got {} entries: {:?}",
        files.len(),
        files.iter().map(|f| &f.name).collect::<Vec<_>>()
    );
}

#[test]
fn case_insensitive_extension_match() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = tmp.path();
    fs::write(storage.join("upper.MKV"), b"a").unwrap();
    fs::write(storage.join("mixed.Mp4"), b"b").unwrap();

    let mut files = walk_video_files(storage);
    files.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(files.len(), 2);
}
