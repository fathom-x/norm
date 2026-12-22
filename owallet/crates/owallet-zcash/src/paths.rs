//! On-disk layout for the Zcash wallet, kept inside the wallet's per-`npub`
//! state directory (the #310 scheme) so a single backup of the owallet data
//! dir captures everything.
//!
//! Layout: `<data dir>/<npub>/zcash/` — where `<data dir>` is `OWALLET_HOME`
//! or `~/.owallet` (resolved by `owallet_db::wallet_state_dir`). Overridable
//! with `ZEC_DATA_DIR` (then `<ZEC_DATA_DIR>/<npub>/`). It holds:
//!
//! - `wallet/` — the wallet's data directory: its config, its
//!   passphrase-encrypted `keys.toml`, and its wallet database and block
//!   cache (see [`crate::wallet`]).
//! - `data.sqlite`, `blockmeta.sqlite`, `blocks/` — left by the older
//!   owallet Zcash wallet. Only the birthday is read from `data.sqlite`, so the new
//!   wallet scans from the same height; the files can be deleted afterwards.
//!
//! Proving parameters are bundled into the binary, so nothing is downloaded.

use std::path::{Path, PathBuf};

use crate::error::ZcashError;

/// The wallet database an older owallet kept in the Zcash dir itself.
const LEGACY_DATA_DB: &str = "data.sqlite";
/// Subdirectory of the per-wallet state dir that holds the librustzcash files.
const ZCASH_SUBDIR: &str = "zcash";

/// Resolve (and create, `0700` on unix) the per-wallet Zcash data directory.
///
/// `<data dir>/<npub>/zcash/`, sharing the wallet's #310 per-`npub` state
/// directory (`owallet_db::wallet_state_dir`). `ZEC_DATA_DIR`, if set,
/// overrides the base — then `<ZEC_DATA_DIR>/<npub>/`. The `npub` is validated
/// so it can't escape the base via path traversal.
pub fn data_dir_for(npub: &str) -> Result<PathBuf, ZcashError> {
    let dir = match std::env::var("ZEC_DATA_DIR") {
        Ok(p) if !p.trim().is_empty() => PathBuf::from(p).join(sanitize_npub(npub)?),
        _ => owallet_db::wallet_state_dir(npub)
            .map_err(|e| ZcashError::Backend(format!("resolve wallet state dir: {e}")))?
            .join(ZCASH_SUBDIR),
    };
    std::fs::create_dir_all(&dir)?;
    set_dir_private(&dir);
    Ok(dir)
}

/// The birthday height recorded by an older owallet's wallet database in
/// `dir`, if there is one. Read-only; never fails (no answer is `None`).
pub(crate) fn legacy_birthday(dir: &Path) -> Option<u32> {
    let path = dir.join(LEGACY_DATA_DB);
    if !path.exists() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.query_row("SELECT MIN(birthday_height) FROM accounts", [], |row| {
        row.get::<_, Option<u32>>(0)
    })
    .ok()
    .flatten()
}

/// Validate an npub so it's a safe single path component: ASCII alphanumeric
/// (bech32 npubs are `npub1…`, lowercase alnum), 1-128 chars, no separators or
/// traversal. (Only used for the `ZEC_DATA_DIR` override; the default path goes
/// through `owallet_db`'s own component validation.)
fn sanitize_npub(npub: &str) -> Result<&str, ZcashError> {
    let ok =
        !npub.is_empty() && npub.len() <= 128 && npub.chars().all(|c| c.is_ascii_alphanumeric());
    if ok {
        Ok(npub)
    } else {
        Err(ZcashError::Backend(format!(
            "invalid npub for data directory: {npub:?}"
        )))
    }
}

#[cfg(unix)]
pub(crate) fn set_dir_private(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(p) {
        let mut perms = meta.permissions();
        perms.set_mode(0o700);
        let _ = std::fs::set_permissions(p, perms);
    }
}

#[cfg(not(unix))]
pub(crate) fn set_dir_private(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    // `data_dir_for` reads process-wide env (`ZEC_DATA_DIR`, and via
    // `owallet_db`, `OWALLET_HOME`), so the cases must not run concurrently.
    #[test]
    fn data_dir_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        std::env::remove_var("ZEC_DATA_DIR");
        std::env::set_var("OWALLET_HOME", tmp.path());

        // Default: <OWALLET_HOME>/<npub>/zcash, created 0700.
        let dir = data_dir_for("npub1aaaa").unwrap();
        assert_eq!(dir, tmp.path().join("npub1aaaa").join("zcash"));
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }

        // npub traversal / separators rejected (via owallet_db validation).
        assert!(data_dir_for("../escape").is_err());
        assert!(data_dir_for("a/b").is_err());

        // ZEC_DATA_DIR override wins: <ZEC_DATA_DIR>/<npub>.
        let base = tmp.path().join("custom-base");
        std::env::set_var("ZEC_DATA_DIR", &base);
        let dir = data_dir_for("npub1bbbb").unwrap();
        assert_eq!(dir, base.join("npub1bbbb"));
        assert!(dir.is_dir());
        // Override still validates the npub component.
        assert!(data_dir_for("../escape").is_err());

        std::env::remove_var("ZEC_DATA_DIR");
        std::env::remove_var("OWALLET_HOME");
    }

    #[test]
    fn legacy_birthday_reads_old_wallet_db() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(legacy_birthday(tmp.path()), None);
        let conn = rusqlite::Connection::open(tmp.path().join(LEGACY_DATA_DB)).unwrap();
        conn.execute_batch("CREATE TABLE accounts (id INTEGER, birthday_height INTEGER);")
            .unwrap();
        assert_eq!(legacy_birthday(tmp.path()), None);
        conn.execute("INSERT INTO accounts VALUES (1, 3100000)", [])
            .unwrap();
        assert_eq!(legacy_birthday(tmp.path()), Some(3_100_000));
    }
}
