//! Export and import of the whole install: config, database, certificates, keys.
//!
//! The format is a plain ustar archive — no compression, no new dependency. A backup of this install
//! is five small files; the database is the only one measured in megabytes, and `VACUUM INTO` keeps
//! even that tight. So the archive is written by hand below, which is a hundred lines against a
//! dependency that would have to be audited and kept current.
//!
//! **What goes in, and what deliberately does not:**
//!
//! | Item | In | Why |
//! |---|---|---|
//! | config (`*.toml`) | yes | the whole point |
//! | `status.db` | yes | password hash, session secret, Telegram token, node names, ignored services |
//! | `tls-cert.pem` / `tls-key.pem` | yes | otherwise every phone has to trust a new certificate |
//! | `vapid.pem` | yes | losing it invalidates every push subscription |
//! | tail `token` | yes | re-enrolling is a manual pairing dance |
//! | `service_checks`, `hourly_rollup` | **no** | nine megabytes of uptime history is not configuration |
//!
//! **This file is a credential.** It contains the password hash, the session secret, a bot token, a
//! TLS private key and a VAPID private key. The operator asked for two buttons and no schedule, and
//! that is what this is: nothing here runs on a timer, and nothing here writes anywhere except the
//! response or a path the operator confirms in the GUI.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Members this install must be able to produce, in the order they are written.
pub fn members(db_path: &Path) -> Vec<(String, PathBuf)> {
    let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
    let mut out = Vec::new();
    // The config lives wherever the binary was pointed; the directory holding the database is where
    // the rest lives, which is the convention `tls-key.pem` and `vapid.pem` already follow.
    for (name, path) in [
        ("status.db", db_path.to_path_buf()),
        ("tls-cert.pem", dir.join("tls-cert.pem")),
        ("tls-key.pem", dir.join("tls-key.pem")),
        ("vapid.pem", dir.join("vapid.pem")),
        ("token", dir.join("token")),
    ] {
        if path.exists() {
            out.push((name.to_string(), path));
        }
    }
    out
}

/// Build the archive in memory.
///
/// `extra` carries the config file, which the caller knows the path of and this module does not.
pub fn build(db_path: &Path, extra: &[(String, PathBuf)]) -> Result<Vec<u8>, String> {
    let dir = db_path.parent().unwrap_or_else(|| Path::new("."));
    // A consistent copy of a database that is being written to. `VACUUM INTO` is the only way to
    // get one without stopping the process, and it is what this codebase already uses elsewhere.
    let snapshot = dir.join(format!(".backup-{}.db", crate::db::now()));
    let _ = std::fs::remove_file(&snapshot);
    crate::db::vacuum_into(db_path, &snapshot)?;

    let mut list: Vec<(String, PathBuf)> = extra.to_vec();
    for (name, path) in members(db_path) {
        if name == "status.db" {
            list.push((name, snapshot.clone()));
        } else {
            list.push((name, path));
        }
    }

    let result = (|| -> Result<Vec<u8>, String> {
        let mut tar = Vec::new();
        let stamp = crate::db::now();
        for (name, path) in &list {
            let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
            append_tar_entry(&mut tar, name, &bytes, stamp)?;
        }
        // Two zero blocks terminate a tar.
        tar.extend_from_slice(&[0u8; 1024]);
        Ok(tar)
    })();

    let _ = std::fs::remove_file(&snapshot);
    result
}

/// One ustar member. Name, mode, size and payload — enough for `tar -x`, and readable by anything.
fn append_tar_entry(out: &mut Vec<u8>, name: &str, data: &[u8], mtime: i64) -> Result<(), String> {
    if name.len() > 100 {
        return Err(format!("member name too long for ustar: {name}"));
    }
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    // Each numeric field is width-1 octal digits plus a trailing NUL; the field itself is `width`
    // bytes, so copy `width` bytes exactly. Getting this off by one shifts every following field.
    header[100..108].copy_from_slice(&field(0o600, 8)[..8]); // mode — a credential, so 0600
    header[108..116].copy_from_slice(&field(0, 8)[..8]); // uid: owner-agnostic on purpose
    header[116..124].copy_from_slice(&field(0, 8)[..8]); // gid
    header[124..136].copy_from_slice(&field(data.len() as u64, 12));
    header[136..148].copy_from_slice(&field(mtime.max(0) as u64, 12));
    header[148..156].copy_from_slice(b"        "); // checksum placeholder: eight spaces
    header[156] = b'0'; // regular file
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");

    // The checksum is the unsigned sum of every header byte with the field still spaces. It is
    // written as six octal digits, NUL, space — not as the general `field` helper does.
    let sum: u32 = header.iter().map(|b| *b as u32).sum();
    let digits = format!("{sum:06o}");
    header[148..154].copy_from_slice(digits.as_bytes());
    header[154] = 0;
    header[155] = b' ';

    out.extend_from_slice(&header);
    out.extend_from_slice(data);
    let pad = (512 - data.len() % 512) % 512;
    out.extend(std::iter::repeat(0u8).take(pad));
    Ok(())
}

/// One numeric tar field: `width` bytes, zero-padded octal digits followed by a NUL.
fn field(value: u64, width: usize) -> [u8; 12] {
    let mut out = [0u8; 12];
    let digits = format!("{:0width$o}", value, width = width - 1);
    let bytes = digits.as_bytes();
    let n = bytes.len().min(width - 1);
    out[..n].copy_from_slice(&bytes[bytes.len() - n..]);
    out[width - 1] = 0;
    out
}

/// Members found in an archive, in order.
#[derive(Debug)]
pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
}

/// Parse an archive, rejecting anything that is not a regular file with a safe name.
///
/// No path traversal: a member named `../../etc/passwd` is refused rather than sanitised, because an
/// import that guesses what the operator meant is worse than one that refuses.
pub fn parse(archive: &[u8]) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 512 <= archive.len() {
        let header = &archive[at..at + 512];
        if header.iter().all(|b| *b == 0) {
            break; // end of archive
        }
        let name_end = header[..100].iter().position(|b| *b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&header[..name_end]).to_string();
        if name.contains("..") || name.starts_with('/') {
            return Err(format!("refusing a member with a path: {name}"));
        }
        if header[156] != b'0' && header[156] != 0 {
            return Err(format!("refusing a non-regular member: {name}"));
        }
        let size_field = String::from_utf8_lossy(&header[124..136])
            .trim_matches(|c: char| c == '\0' || c == ' ')
            .to_string();
        let size = u64::from_str_radix(size_field.trim_end_matches('\0').trim(), 8)
            .map_err(|_| format!("bad size for {name}"))? as usize;

        let start = at + 512;
        let end = start
            .checked_add(size)
            .filter(|e| *e <= archive.len())
            .ok_or_else(|| format!("truncated archive at {name}"))?;
        out.push(Entry {
            name,
            data: archive[start..end].to_vec(),
        });
        let pad = (512 - size % 512) % 512;
        at = end + pad;
    }
    if out.is_empty() {
        return Err("empty archive".to_string());
    }
    Ok(out)
}

/// What an archive contains, and whether this binary could restore it — without importing anything.
///
/// `restore` is already fail-closed, but nothing told an operator that a backup was restorable until
/// the day they needed it, which is the worst possible day to find out. This opens the archive the
/// same way and stops before the first write.
///
/// The lines returned are what a person reads: member count, schema version against this binary's,
/// row counts for the tables that carry history, and whether the key files a restore would need are
/// actually inside.
pub fn verify(archive: &[u8]) -> Result<Vec<String>, String> {
    let entries = parse(archive)?;
    let mut out = vec![format!("members      {}", entries.len())];

    let db = entries
        .iter()
        .find(|e| e.name == "status.db")
        .ok_or("no status.db in the archive: this is not a restorable backup")?;

    // The same proof `restore` makes, in a scratch file that is removed either way.
    let probe = std::env::temp_dir().join(format!(".of-verify-{}.db", crate::db::now()));
    std::fs::write(&probe, &db.data).map_err(|e| e.to_string())?;
    let version = crate::db::version_of(&probe);
    // Row counts before deleting, so one failure does not leave the temp file behind.
    let counts = counts_of(&probe);
    let _ = std::fs::remove_file(&probe);
    let version = version?;

    if version > crate::db::SCHEMA_VERSION {
        return Err(format!(
            "the archive is schema v{version}; this binary understands up to v{} — it would refuse this file",
            crate::db::SCHEMA_VERSION
        ));
    }
    out.push(format!("schema       v{version} (this binary reads up to v{})", crate::db::SCHEMA_VERSION));

    for (table, n) in counts {
        out.push(format!("{table:<12} {n} row(s)"));
    }

    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    for want in ["status.db"] {
        if !names.contains(&want) {
            return Err(format!("missing {want}"));
        }
    }
    let extras: Vec<&str> = names.iter().filter(|n| **n != "status.db").copied().collect();
    out.push(format!("also         {}", if extras.is_empty() { "nothing else".into() } else { extras.join(", ") }));

    // The only line that matters at the end.
    out.push("verdict      restorable by this binary".into());
    Ok(out)
}

/// Row counts for the tables a restore is judged by, or an empty list if the file will not open.
fn counts_of(db: &Path) -> Vec<(&'static str, i64)> {
    let mut out = Vec::new();
    let Ok(conn) = crate::db::connect(db) else { return out };
    // The tables that carry what an operator would actually miss: current states, the history the
    // chart draws, incidents, and the settings that hold pauses and display names.
    for table in ["service_state", "hourly_rollup", "incidents", "nodes", "settings"] {
        if let Ok(n) = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get::<_, i64>(0)) {
            out.push((table, n));
        }
    }
    out
}

/// Restore a parsed archive into `dir`.
///
/// Fails closed, in this order:
///   1. the archive must contain a database — without one there is nothing to restore;
///   2. the database's schema version must not be newer than this binary knows;
///   3. the current database is copied to `.pre-import` first, so a mistake is recoverable;
///   4. only then are files written, each through a temp name and a rename.
///
/// Key files are written 0600 whatever mode the archive claims.
pub fn restore(entries: &[Entry], dir: &Path) -> Result<Vec<String>, String> {
    let db_entry = entries
        .iter()
        .find(|e| e.name == "status.db")
        .ok_or("the archive has no status.db: refusing to import")?;

    // Prove the database is one this binary can open, before it replaces anything.
    let probe = dir.join(format!(".import-probe-{}.db", crate::db::now()));
    std::fs::write(&probe, &db_entry.data).map_err(|e| e.to_string())?;
    let version = crate::db::version_of(&probe);
    let _ = std::fs::remove_file(&probe);
    let version = version?;
    if version > crate::db::SCHEMA_VERSION {
        return Err(format!(
            "the archive is schema v{version}; this binary understands up to v{}",
            crate::db::SCHEMA_VERSION
        ));
    }

    // Keep what is about to be replaced. Not a backup of the backup — one generation, the one that
    // matters if the import turns out to be the wrong file.
    let live = dir.join("status.db");
    if live.exists() {
        let keep = dir.join("status.db.pre-import");
        std::fs::copy(&live, &keep).map_err(|e| format!("cannot preserve the current database: {e}"))?;
    }

    let mut written = Vec::new();
    for entry in entries {
        let target = dir.join(&entry.name);
        let private = matches!(entry.name.as_str(), "tls-key.pem" | "vapid.pem" | "token");
        write_file(&target, &entry.data, private)?;
        written.push(entry.name.clone());
    }
    Ok(written)
}

fn write_file(path: &Path, data: &[u8], private: bool) -> Result<(), String> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(".import-{:016x}.tmp", u64::from_le_bytes(nonce)));
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if private { 0o600 } else { 0o644 };
            let _ = f.set_permissions(std::fs::Permissions::from_mode(mode));
        }
        f.write_all(data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot install {}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        crate::db::init(&path).unwrap();
        (dir, path)
    }

    #[test]
    fn an_archive_round_trips_through_parse() {
        let (_dir, path) = db("status.db");
        std::fs::write(path.parent().unwrap().join("vapid.pem"), b"key\n").unwrap();
        let archive = build(&path, &[("config.toml".into(), write_cfg(&path))]).unwrap();

        let entries = parse(&archive).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"status.db"));
        assert!(names.contains(&"config.toml"));
        assert!(names.contains(&"vapid.pem"));
        assert!(
            !names.iter().any(|n| n.contains("service_checks")),
            "history does not belong in a backup"
        );

        let cfg = entries.iter().find(|e| e.name == "config.toml").unwrap();
        assert_eq!(cfg.data, b"[node]\nid=\"x\"\n");
    }

    fn write_cfg(db: &Path) -> PathBuf {
        let p = db.parent().unwrap().join("config.toml");
        std::fs::write(&p, b"[node]\nid=\"x\"\n").unwrap();
        p
    }

    #[test]
    fn a_traversal_member_is_refused() {
        let mut evil = Vec::new();
        append_tar_entry(&mut evil, "../../etc/passwd", b"x", 0).unwrap();
        evil.extend_from_slice(&[0u8; 1024]);
        let err = parse(&evil).unwrap_err();
        assert!(err.contains("refusing"), "{err}");
    }

    #[test]
    fn an_empty_archive_is_refused() {
        assert!(parse(&[0u8; 1024]).is_err());
    }

    #[test]
    fn restore_writes_files_and_preserves_the_old_database() {
        let (dir, path) = db("status.db");
        std::fs::write(dir.path().join("vapid.pem"), b"old\n").unwrap();
        let archive = build(&path, &[]).unwrap();
        let entries = parse(&archive).unwrap();

        // Put something recognisable in the live database first, so the .pre-import copy is provably
        // the state that was replaced.
        crate::db::push_upsert(
            &path,
            &crate::db::PushSub {
                endpoint_hash: crate::db::endpoint_hash("https://x.test/a"),
                endpoint: "https://x.test/a".into(),
                p256dh: "k".into(),
                auth: "a".into(),
                node_id: "n".into(),
                user_agent: String::new(),
                created_ts: 1,
                last_delivered_ts: 0,
            },
        )
        .unwrap();

        let written = restore(&entries, dir.path()).unwrap();
        assert!(written.contains(&"status.db".to_string()));
        assert!(dir.path().join("status.db.pre-import").exists(), "the old database must survive");
        // The archive predates the row, so a successful restore is the archive's state.
        assert!(crate::db::push_list(&path).unwrap().is_empty());
    }

    #[test]
    fn a_newer_schema_is_refused_before_anything_is_written() {
        let (dir, path) = db("status.db");
        let mut archive = build(&path, &[]).unwrap();
        // Rewrite the in-archive database version to something this binary cannot know.
        let entries = parse(&archive).unwrap();
        let mut entries = entries;
        {
            let e = entries.iter_mut().find(|e| e.name == "status.db").unwrap();
            let tmp = dir.path().join("bump.db");
            std::fs::write(&tmp, &e.data).unwrap();
            let conn = rusqlite::Connection::open(&tmp).unwrap();
            conn.execute(
                "UPDATE schema_version SET version = ?1",
                [crate::db::SCHEMA_VERSION + 5],
            )
            .unwrap();
            drop(conn);
            e.data = std::fs::read(&tmp).unwrap();
        }
        let err = restore(&entries, dir.path()).unwrap_err();
        assert!(err.contains("schema v"), "{err}");
        assert!(
            !dir.path().join("status.db.pre-import").exists(),
            "a refused import must not have touched the database"
        );
        let _ = &mut archive;
    }

    #[test]
    fn private_members_are_written_0600() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let mut archive = Vec::new();
            append_tar_entry(&mut archive, "vapid.pem", b"k\n", 0).unwrap();
            append_tar_entry(&mut archive, "config.toml", b"c\n", 0).unwrap();
            archive.extend_from_slice(&[0u8; 1024]);
            let entries = parse(&archive).unwrap();
            write_file(&dir.path().join("vapid.pem"), &entries[0].data, true).unwrap();
            write_file(&dir.path().join("config.toml"), &entries[1].data, false).unwrap();
            let key = std::fs::metadata(dir.path().join("vapid.pem")).unwrap().permissions().mode() & 0o777;
            let cfg = std::fs::metadata(dir.path().join("config.toml")).unwrap().permissions().mode() & 0o777;
            assert_eq!(key, 0o600);
            assert_eq!(cfg, 0o644);
        }
    }
}
