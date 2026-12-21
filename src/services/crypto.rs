//! ChaCha20-Poly1305 encryption for at-rest secrets: the AniList / MAL
//! OAuth tokens in `external_accounts.*_token_encrypted`. The tokens are
//! long-lived and grant write access to the user's real list.
//!
//! Key:
//! 32 bytes, loaded once into [`static@KEY`]. First match wins:
//!
//! 1. `RYOKAN_ENCRYPTION_KEY`: base64, padded or not.
//! 2. The key file (`<data dir>/.ryokan-key`, or `RYOKAN_KEY_FILE_PATH`):
//!    raw 32 bytes.
//! 3. Generated on first run and written to the key file, 0600 on Unix.
//!
//! No rotation: a changed key invalidates every stored token.
//!
//! What it protects against:
//! The database without the key: a DB pasted in a bug report, a stolen
//! database file, read access to the DB but not the filesystem. Not the
//! database and the key file together, filesystem compromise, or memory
//! inspection.

use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
// rand 0.10's fill trait. `rand::rng()` is a `CryptoRng` seeded from the OS.
use rand::Rng;

const NONCE_LEN: usize = 12;

const KEY_FILE_NAME: &str = ".ryokan-key";

/// The panic is deliberate: a key-load failure must halt boot, never run
/// with an empty token store or a random per-process key.
static KEY: LazyLock<[u8; 32]> = LazyLock::new(|| match load_or_generate_key() {
    Ok(bytes) => bytes,
    Err(e) => panic!("ryokan encryption-key init failed: {e}"),
});

fn load_or_generate_key() -> Result<[u8; 32], String> {
    if let Ok(env_val) = std::env::var("RYOKAN_ENCRYPTION_KEY") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return decode_key_from_base64(trimmed)
                .map_err(|e| format!("RYOKAN_ENCRYPTION_KEY: {e}"));
        }
    }
    load_or_generate_key_file(&key_file_path())
}

/// `RYOKAN_KEY_FILE_PATH` when set, else `<data dir>/.ryokan-key`. Not
/// read for the key when `RYOKAN_ENCRYPTION_KEY` is set.
pub fn key_file_path() -> std::path::PathBuf {
    crate::services::paths::override_or_data_path("RYOKAN_KEY_FILE_PATH", KEY_FILE_NAME)
}

fn decode_key_from_base64(s: &str) -> Result<[u8; 32], String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s))
        .map_err(|e| format!("base64 decode failed: {e}"))?;
    if bytes.len() != 32 {
        return Err(format!(
            "expected 32 bytes after base64 decode, got {}",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn load_or_generate_key_file(path: &Path) -> Result<[u8; 32], String> {
    match fs::read(path) {
        Ok(bytes) if bytes.len() == 32 => {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            Ok(out)
        }
        Ok(bytes) => Err(format!(
            "key file {} is {} bytes, expected 32 — delete it to regenerate",
            path.display(),
            bytes.len()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = generate_random_key()?;
            write_key_file(path, &key)?;
            Ok(key)
        }
        Err(e) => Err(format!("could not read key file {}: {}", path.display(), e)),
    }
}

fn generate_random_key() -> Result<[u8; 32], String> {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    Ok(buf)
}

fn write_key_file(path: &Path, key: &[u8; 32]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
    }

    // 0600 at creation, not `fs::write` then `set_permissions`, which
    // leaves the key readable under the umask's mode for a moment.
    // Elsewhere the parent directory's ACL has to do.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("could not create {}: {}", path.display(), e))?;
        f.write_all(key)
            .map_err(|e| format!("could not write {}: {}", path.display(), e))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, key).map_err(|e| format!("could not write {}: {}", path.display(), e))?;
    }
    Ok(())
}

/// Encrypt to `nonce || ciphertext || tag` with a random nonce, for a
/// blob column.
pub fn encrypt(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = ChaCha20Poly1305::new(&Key::from(*KEY));
    // Through rand 0.10, not chacha20poly1305's re-exported rand_core
    // 0.6 `OsRng`, whose traits don't match.
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| format!("AEAD encrypt failed: {e}"))?;

    let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypt the output of [`encrypt`]. A wrong key, any tampering or a
/// truncated input is an error, never corrupted plaintext.
pub fn decrypt(ciphertext_with_nonce: &[u8]) -> Result<Vec<u8>, String> {
    if ciphertext_with_nonce.len() < NONCE_LEN {
        return Err("ciphertext too short — missing nonce prefix".into());
    }
    let (nonce_bytes, body) = ciphertext_with_nonce.split_at(NONCE_LEN);
    let cipher = ChaCha20Poly1305::new(&Key::from(*KEY));
    let nonce =
        Nonce::try_from(nonce_bytes).map_err(|_| "nonce prefix has wrong length".to_string())?;
    cipher
        .decrypt(&nonce, body)
        .map_err(|e| format!("AEAD decrypt failed: {e}"))
}

/// What a sanitized database holds in place of an encrypted blob, so it
/// differs from an empty field. Shorter than a nonce on purpose, so
/// decrypting it fails.
pub const SANITIZED_SENTINEL: &[u8] = b"[REDACTED]";

/// Load the key at startup, so a bad key halts boot and the first OAuth
/// request doesn't pay for loading it.
pub fn warm_key() {
    LazyLock::force(&KEY);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    /// Serializes tests that set `RYOKAN_ENCRYPTION_KEY` or force `KEY`,
    /// which initializes once per process.
    static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn example_key() -> [u8; 32] {
        let mut k = [0u8; 32];
        for (i, slot) in k.iter_mut().enumerate() {
            *slot = i as u8;
        }
        k
    }

    #[test]
    fn decode_key_accepts_standard_base64() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(example_key());
        assert_eq!(decode_key_from_base64(&b64).unwrap(), example_key());
    }

    #[test]
    fn decode_key_accepts_unpadded_base64() {
        let b64_padded = base64::engine::general_purpose::STANDARD.encode(example_key());
        let b64_unpadded = b64_padded.trim_end_matches('=').to_string();
        assert_eq!(
            decode_key_from_base64(&b64_unpadded).unwrap(),
            example_key()
        );
    }

    #[test]
    fn decode_key_rejects_wrong_length() {
        let too_short = base64::engine::general_purpose::STANDARD.encode([0u8; 16]);
        assert!(decode_key_from_base64(&too_short).is_err());
        let too_long = base64::engine::general_purpose::STANDARD.encode([0u8; 64]);
        assert!(decode_key_from_base64(&too_long).is_err());
    }

    #[test]
    fn decode_key_rejects_non_base64() {
        assert!(decode_key_from_base64("not base64 at all!@#").is_err());
    }

    #[test]
    fn key_file_roundtrips_through_disk() {
        let tmp = tempdir();
        let path = tmp.path().join(".ryokan-key");
        let k1 = load_or_generate_key_file(&path).expect("first generate");
        let k2 = load_or_generate_key_file(&path).expect("second load reuses");
        assert_eq!(k1, k2, "second load must return the stored key");
    }

    #[test]
    fn key_file_wrong_size_errors_loudly() {
        let tmp = tempdir();
        let path = tmp.path().join(".ryokan-key");
        fs::write(&path, b"short").unwrap();
        let err = load_or_generate_key_file(&path).unwrap_err();
        assert!(
            err.contains("32") && err.to_lowercase().contains("byte"),
            "stale / malformed key file should name the size: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn key_file_written_with_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir();
        let path = tmp.path().join(".ryokan-key");
        load_or_generate_key_file(&path).expect("generate");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "key file must not be world- or group-readable");
    }

    #[test]
    fn encrypt_roundtrip() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // Has effect only if no other test initialized `KEY` first.
        let b64 = base64::engine::general_purpose::STANDARD.encode(example_key());
        unsafe {
            env::set_var("RYOKAN_ENCRYPTION_KEY", b64);
        }
        LazyLock::force(&KEY);

        let plaintext = b"hunter2 oauth token payload with special chars \0\x7f";
        let ct = encrypt(plaintext).unwrap();
        assert_ne!(ct, plaintext, "ciphertext must differ from plaintext");
        assert!(
            ct.len() > plaintext.len() + NONCE_LEN,
            "output must include nonce + Poly1305 tag"
        );
        let pt = decrypt(&ct).unwrap();
        assert_eq!(pt, plaintext);
    }

    #[test]
    fn encrypt_produces_unique_ciphertexts_for_identical_plaintext() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LazyLock::force(&KEY);
        let plaintext = b"same payload";
        let a = encrypt(plaintext).unwrap();
        let b = encrypt(plaintext).unwrap();
        assert_ne!(a, b, "nonce randomization must make outputs distinct");
    }

    #[test]
    fn decrypt_rejects_tampered_ciphertext() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LazyLock::force(&KEY);
        let mut ct = encrypt(b"secret").unwrap();
        // One bit past the nonce prefix.
        let idx = NONCE_LEN + 1;
        ct[idx] ^= 0x01;
        assert!(
            decrypt(&ct).is_err(),
            "AEAD tag check must reject tampering"
        );
    }

    #[test]
    fn decrypt_rejects_tampered_nonce() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LazyLock::force(&KEY);
        let mut ct = encrypt(b"secret").unwrap();
        ct[0] ^= 0x01;
        assert!(
            decrypt(&ct).is_err(),
            "modified nonce must not decrypt successfully"
        );
    }

    #[test]
    fn decrypt_rejects_truncated_input() {
        // Too short even to hold the nonce prefix.
        assert!(decrypt(&[0u8; 4]).is_err());
        // Nonce only, no tag.
        assert!(decrypt(&[0u8; NONCE_LEN]).is_err());
    }

    #[test]
    fn decrypt_rejects_sanitized_sentinel() {
        assert!(
            decrypt(SANITIZED_SENTINEL).is_err(),
            "SANITIZED_SENTINEL must not be a valid AEAD ciphertext"
        );
    }

    /// A directory removed on drop, in place of a `tempfile` dev-dependency.
    fn tempdir() -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "ryokan-crypto-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
    struct TempDir {
        path: std::path::PathBuf,
    }
    impl TempDir {
        fn path(&self) -> &Path {
            &self.path
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
