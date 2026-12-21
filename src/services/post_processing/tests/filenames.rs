//! `is_video_file`, `sanitize_folder_name` and
//! `validate_relative_path_fragment`.

use rstest::rstest;

use crate::services::media::sanitize_folder_name;
use crate::services::post_processing::{is_video_file, validate_relative_path_fragment};

// ─── is_video_file extension table ────────────────────────────────

#[rstest]
#[case("show.mkv", true)]
#[case("show.mp4", true)]
#[case("show.avi", true)]
#[case("show.wmv", true)]
#[case("show.webm", true)]
#[case("show.m4v", true)]
#[case("show.ts", true)]
fn accepts_known_video_extensions(#[case] name: &str, #[case] expected: bool) {
    assert_eq!(is_video_file(name), expected, "name: {name}");
}

#[rstest]
#[case("readme.txt")]
#[case("show.nfo")]
#[case("sample.srt")]
#[case("poster.jpg")]
#[case("cover.png")]
#[case("dump.sqlite")]
fn rejects_non_video_extensions(#[case] name: &str) {
    assert!(!is_video_file(name), "name: {name}");
}

#[test]
fn a_strm_stub_is_never_a_download_video() {
    // A download never imports a `.strm`: the URL inside would be the
    // release's to choose.
    assert!(!is_video_file("Show - 06.strm"));
    assert!(!is_video_file("Show - 06.STRM"));
}

#[test]
fn is_case_insensitive_on_extension() {
    assert!(is_video_file("Show.MKV"));
    assert!(is_video_file("show.Mp4"));
    assert!(is_video_file("show.M4V"));
}

#[test]
fn bare_name_with_no_extension_is_not_a_video() {
    assert!(!is_video_file("README"));
    assert!(!is_video_file("noext"));
}

#[test]
fn path_components_do_not_leak_into_extension_match() {
    // Only the last component's extension counts.
    assert!(!is_video_file("show.mkv/metadata.txt"));
    assert!(is_video_file("folder.other/show.mkv"));
}

// ─── sanitize_folder_name ──────────────────────────────────────────

#[test]
fn sanitize_filename_preserves_plain_ascii() {
    assert_eq!(sanitize_folder_name("Show Name - 01"), "Show Name - 01");
}

#[test]
fn sanitize_filename_is_idempotent() {
    let once = sanitize_folder_name("Show / 01 : Title");
    let twice = sanitize_folder_name(&once);
    assert_eq!(once, twice);
}

#[test]
fn sanitize_filename_returns_empty_for_empty_input() {
    assert_eq!(sanitize_folder_name(""), "");
}

#[test]
fn sanitize_filename_strips_filesystem_reserved_chars() {
    // Jellyfin, SMB and ext4 each choke on a different subset.
    let dirty = "Show: Name / 01 <test> |pipe| ?query";
    let clean = sanitize_folder_name(dirty);
    for bad in &[':', '/', '\\', '<', '>', '|', '?', '"', '*'] {
        assert!(
            !clean.contains(*bad),
            "cleaned name still contains {bad:?}: {clean}"
        );
    }
}

// ─── validate_relative_path_fragment ───────────────────────────────
//
// `get_files` paths come from torrent metadata, which an attacker controls.
// An absolute or parent-traversing entry joined onto the source base
// escapes it, and this validator is the primary defense.

#[rstest]
#[case("/etc/passwd")]
#[case("/normal-relative.mkv")]
#[case("../../etc/passwd")]
#[case("subdir/../../escape.mkv")]
#[case("..")]
#[case("../sibling.mkv")]
#[case("legit/../escape.mkv")]
#[case("C:\\Windows\\System32\\config\\sam")]
#[case("legit\\nested.mkv")]
#[case("")]
fn rejects_unsafe_path_fragments(#[case] name: &str) {
    assert!(
        validate_relative_path_fragment(name).is_err(),
        "expected reject: {name:?}"
    );
}

#[rstest]
#[case("show.mkv")]
#[case("Season 01/show - 01.mkv")]
#[case("subdir/nested/show - 02.mkv")]
#[case("./show.mkv")]
#[case("Show Name [Group].mkv")]
fn accepts_safe_relative_fragments(#[case] name: &str) {
    assert!(
        validate_relative_path_fragment(name).is_ok(),
        "expected accept: {name:?}"
    );
}
