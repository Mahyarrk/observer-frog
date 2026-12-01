//! Where the VAPID key lives: a file beside the database, mode 0600.
//!
//! Not a `settings` row, deliberately. A private key in SQLite lands in every `VACUUM INTO` backup,
//! in the `.db-journal` while a write is in flight, and in any `cp` of the file. Not both places
//! either: two homes for one secret means one of them is stale and nobody knows which.
//!
//! This follows the precedent `tls-key.pem` already set — same directory, same permissions, written
//! through a random temp name and an atomic rename so a crash mid-write cannot leave a half key.
//!
//! Generated on first push use, never at install: a machine that never pushes owns no private key.
//! Never rotated automatically, because rotation invalidates every existing subscription.

use std::io::Write;
use std::path::{Path, PathBuf};

/// The key file, beside the database.
pub fn key_path(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("vapid.pem")
}

/// Load the key, generating it on first use.
///
/// The material is 32 raw bytes of scalar, written as a single line of 64 hex characters with a
/// comment naming what it is. Hex rather than PEM because there is no ASN.1 here to get wrong, and
/// a format a person can eyeball is one they can compare across a backup.
pub fn load_or_create(db_path: &Path) -> Result<crate::push::vapid::KeyPair, String> {
    let path = key_path(db_path);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let hex: String = text
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("")
            .trim()
            .to_string();
        let bytes = from_hex(&hex)?;
        return crate::push::vapid::KeyPair::from_bytes(&bytes);
    }

    let pair = crate::push::vapid::KeyPair::generate()?;
    write_atomic(&path, pair.private_bytes())?;
    Ok(pair)
}

/// Write the key to `path` with 0600, via a random temp name and a rename.
fn write_atomic(path: &Path, private: &[u8; 32]) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Err(format!("cannot create {}: {e}", dir.display()));
    }
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".vapid-{:016x}.tmp", u64::from_le_bytes(nonce)));

    let body = format!(
        "# observer-frog VAPID private key.\n\
         # Back this up with the rest of the install: losing it invalidates every push subscription.\n\
         # Never rotate it casually — every device would have to subscribe again.\n\
         {}\n",
        to_hex(private)
    );
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Before the bytes, so the window in which the key exists world-readable is as close to
            // zero as the filesystem allows.
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        f.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot install {}: {e}", path.display())
    })
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn from_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("key file has an odd number of hex characters".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16).ok_or("key file is not hex")?;
        let lo = (pair[1] as char).to_digit(16).ok_or("key file is not hex")?;
        out.push((hi * 16 + lo) as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_created_once_and_reused_after() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");

        let first = load_or_create(&db).unwrap();
        let second = load_or_create(&db).unwrap();
        assert_eq!(
            first.public_base64(),
            second.public_base64(),
            "a second call must load the same key, not mint a new one"
        );
        assert!(key_path(&db).exists());
    }

    #[test]
    fn the_key_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        load_or_create(&db).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(key_path(&db)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a private key must not be group or world readable");
        }
    }

    #[test]
    fn the_key_survives_a_write_and_read_round_trip() {
        // This is what a backup and restore does, so it has to be byte exact.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        let original = load_or_create(&db).unwrap();
        let bytes: [u8; 32] = *original.private_bytes();

        zone_restore(&key_path(&db), &bytes);
        let restored = load_or_create(&db).unwrap();
        assert_eq!(original.public_base64(), restored.public_base64());
    }

    fn zone_restore(path: &Path, private: &[u8; 32]) {
        // writes directly, the way an import would
        write_atomic(path, private).unwrap();
    }

    #[test]
    fn a_corrupt_key_file_is_an_error_not_a_silent_regeneration() {
        // Regenerating would invalidate every subscription without saying so.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("status.db");
        std::fs::write(key_path(&db), "not hex at all\n").unwrap();
        assert!(load_or_create(&db).is_err());
    }
}
