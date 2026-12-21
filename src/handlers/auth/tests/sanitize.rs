//! `sanitize_for_log`: client-supplied text in log lines must not carry
//! terminal escapes, forged newlines or multi-KB probes.

use crate::handlers::auth::sanitize_for_log;

#[test]
fn passes_through_plain_ascii_unchanged() {
    assert_eq!(sanitize_for_log("admin"), "admin");
    assert_eq!(
        sanitize_for_log("user.name+tag@example.com"),
        "user.name+tag@example.com"
    );
}

#[test]
fn trims_surrounding_whitespace() {
    assert_eq!(sanitize_for_log("  admin  "), "admin");
    assert_eq!(sanitize_for_log("\t\nhello\r\n"), "hello");
}

#[test]
fn strips_ascii_control_chars() {
    // BEL, and ESC (the start of every ANSI escape sequence).
    assert_eq!(sanitize_for_log("hello\x07world"), "helloworld");
    assert_eq!(sanitize_for_log("\x1b[31mRED\x1b[0m"), "[31mRED[0m");
    // NUL truncates the line in many log consumers.
    assert_eq!(sanitize_for_log("a\x00b"), "ab");
}

#[test]
fn caps_at_64_chars_to_block_oversized_probes() {
    let long: String = "A".repeat(200);
    let sanitized = sanitize_for_log(&long);
    assert_eq!(sanitized.chars().count(), 64);
    assert!(sanitized.chars().all(|c| c == 'A'));
}

#[test]
fn cap_is_char_aware_not_byte_aware() {
    // 64 chars, not 64 bytes, so the cut never splits a UTF-8 char.
    let emojis: String = "🎌".repeat(80);
    let sanitized = sanitize_for_log(&emojis);
    assert_eq!(sanitized.chars().count(), 64);
}

#[test]
fn empty_input_passes_through() {
    assert_eq!(sanitize_for_log(""), "");
    assert_eq!(sanitize_for_log("   \t\n"), "");
}

#[test]
fn unicode_letters_pass_through_unchanged() {
    // Usernames in non-Latin scripts.
    assert_eq!(sanitize_for_log("ユーザー"), "ユーザー");
    assert_eq!(sanitize_for_log("Müller"), "Müller");
}

#[test]
fn newline_inside_input_is_stripped_not_used_as_separator() {
    // Or a probe could forge a log entry.
    let injected = "real_user\n[INFO] forged log line";
    let sanitized = sanitize_for_log(injected);
    assert!(
        !sanitized.contains('\n'),
        "no newlines should survive: {sanitized:?}"
    );
}
