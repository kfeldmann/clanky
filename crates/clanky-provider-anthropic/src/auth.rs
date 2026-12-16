//! OAuth credentials: on-disk store under `~/.clanky/providers/anthropic/`
//! and token refresh (planning: "the no-browser flow is an offline
//! subcommand on the plugin binary").
//!
//! The store is a single JSON file, `credentials.json`, written with
//! user-only permissions:
//!
//! ```json
//! {"access_token": "sk-ant-oat01-…", "refresh_token": "sk-ant-ort01-…",
//!  "expires_at": 1791604609925}
//! ```
//!
//! `expires_at` is epoch milliseconds with a 5-minute skew subtracted (Pi's
//! convention), so "not expired" means " comfortably refreshable".

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Directory holding the credential store, under the user's `.clanky`.
pub fn credentials_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".clanky").join("providers").join("anthropic"))
}

/// Path of the credential file.
pub fn credentials_path() -> Option<PathBuf> {
    credentials_dir().map(|dir| dir.join(CREDENTIALS_FILE))
}

/// File name of the credential store.
pub const CREDENTIALS_FILE: &str = "credentials.json";

/// The 5-minute clock skew subtracted from real expiry (Pi's convention).
const EXPIRY_SKEW_MS: i64 = 5 * 60 * 1000;

/// Stored OAuth credentials, as serialized on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: String,
    pub refresh_token: String,
    /// Effective expiry, epoch milliseconds (real expiry minus the skew).
    pub expires_at: i64,
    /// Optional metadata recorded at refresh time (not sent anywhere).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token_expires_at: Option<i64>,
}

/// Read the credential file, if present and parseable.
pub fn load() -> Option<Credentials> {
    let path = credentials_path()?;
    read_credentials(&path)
}

/// Read credentials from an explicit path (testable form of [`load`]).
pub fn read_credentials(path: &Path) -> Option<Credentials> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write the credential file with user-only permissions (0600), creating the
/// directory if needed. `clanky-provider-anthropic login` and refresh both
/// land here.
pub fn store(credentials: &Credentials) -> Result<(), std::io::Error> {
    let Some(dir) = credentials_dir() else {
        return Err(std::io::Error::other("cannot determine $HOME"));
    };
    store_at(&dir.join(CREDENTIALS_FILE), credentials)
}

/// Write to an explicit path (testable form of [`store`]).
///
/// The JSON goes to a sibling temporary file created owner-only (0600 on
/// unix), which is then renamed over `path`. Creating the file at 0600
/// avoids the window a write-then-`chmod` sequence leaves open: the file is
/// born with the umask's default mode, readable by other users who can
/// traverse the directory, until the `chmod` runs (20261214 code review,
/// finding 5). The rename also means a failed write leaves any existing
/// store untouched.
///
/// The temporary file is a *sibling* in the destination's own directory
/// (`temp_path`), never somewhere like `/tmp`: `rename` is only atomic
/// (and only succeeds) within one filesystem, and the usual deployment runs
/// this plugin in a container with `~/.clanky` bind-mounted from the host —
/// a `/tmp` temp file would live on the container's own filesystem and the
/// rename would fail with `EXDEV`. Same directory means same filesystem,
/// mount or no mount.
pub fn store_at(path: &Path, credentials: &Credentials) -> Result<(), std::io::Error> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let json = serde_json::to_string_pretty(credentials)
        .map_err(|e| std::io::Error::other(format!("serialize: {e}")))?;
    let tmp = write_temp_file(path, json.as_bytes())?;
    if let Err(err) = replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// How many distinct temporary names to try before giving up.
const TEMP_NAME_ATTEMPTS: u32 = 8;

/// Path of the temporary file for `path`, attempt number `attempt`.
///
/// Always a sibling of `path` (same parent directory), so the rename in
/// [`store_at`] stays on the destination's filesystem.
fn temp_path(path: &Path, attempt: u32) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(CREDENTIALS_FILE);
    parent.join(format!(
        ".{name}.tmp-{}-{}-{attempt}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos()
    ))
}

/// Write `contents` to a fresh owner-only temporary file beside `path` and
/// return its path. `create_new` (`O_EXCL`) both requests the mode at
/// creation and refuses to clobber an existing file, so a name collision is
/// a detected retry rather than a silent truncation.
fn write_temp_file(path: &Path, contents: &[u8]) -> Result<PathBuf, std::io::Error> {
    for attempt in 0..TEMP_NAME_ATTEMPTS {
        let tmp = temp_path(path, attempt);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(contents) {
                    drop(file);
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                return Ok(tmp);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "every temporary credential file name was taken",
    ))
}

/// Rename the temporary file over `path`.
fn replace_file(tmp: &Path, path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        std::fs::rename(tmp, path)
    }
    #[cfg(not(unix))]
    {
        // Windows `rename` refuses to replace an existing destination.
        match std::fs::rename(tmp, path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.exists() => {
                std::fs::remove_file(path)?;
                std::fs::rename(tmp, path)
            }
            Err(err) => Err(err),
        }
    }
}

/// Current epoch time in milliseconds (0 when the clock is behind the epoch,
/// mirroring the litellm backend's `now_secs` fallback).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Compute the stored `expires_at` from a token response's `expires_in`
/// seconds, measured from now and minus the 5-minute skew.
pub fn expiry_from(expires_in_secs: i64) -> i64 {
    now_ms() + expires_in_secs * 1000 - EXPIRY_SKEW_MS
}

/// Whether the credentials exist and are past their (skewed) expiry.
impl Credentials {
    pub fn expired(&self) -> bool {
        self.expires_at <= now_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clanky-anthropic-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_creds() -> Credentials {
        Credentials {
            access_token: "sk-ant-oat01-x".into(),
            refresh_token: "sk-ant-ort01-y".into(),
            expires_at: 1_791_604_609_925,
            refresh_token_expires_at: None,
        }
    }

    #[test]
    fn credentials_roundtrip_through_disk() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("credentials.json");
        let creds = sample_creds();
        store_at(&path, &creds).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "credential file is user-only");
        }
        assert_eq!(read_credentials(&path).unwrap(), creds);
        // The temporary file was renamed into place, not left behind.
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("credentials.json")]);
    }

    #[test]
    fn store_at_replaces_an_existing_file_with_owner_only_mode() {
        let dir = temp_dir("replace");
        let path = dir.join("credentials.json");
        std::fs::write(&path, "old credentials").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let creds = sample_creds();
        store_at(&path, &creds).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "credential file is user-only");
        }
        assert_eq!(read_credentials(&path).unwrap(), creds);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("credentials.json")]);
    }

    #[test]
    fn the_temporary_file_is_a_sibling_of_the_destination() {
        // The rename into place is only atomic (and only possible) on one
        // filesystem; keeping the temp file in the destination's own
        // directory makes that true even when `~/.clanky` is a bind mount
        // from the host into a container.
        let dir = temp_dir("sibling");
        let path = dir.join("credentials.json");
        let tmp = temp_path(&path, 0);
        assert_eq!(tmp.parent(), path.parent());
        assert_eq!(tmp.parent(), Some(dir.as_path()));
        let name = tmp.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".credentials.json.tmp-"), "{name}");
    }

    #[test]
    fn expiry_applies_the_five_minute_skew() {
        // expires_in 28800s -> now + 28800s - 300s (28800-300 = 28500).
        let expires = expiry_from(28_800);
        assert!((expires - (now_ms() + 28_500 * 1000)).abs() <= 1_500);
    }

    #[test]
    fn expired_checks_against_the_stored_skew() {
        let creds = Credentials {
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: now_ms() - 1,
            refresh_token_expires_at: None,
        };
        assert!(creds.expired());
        let fresh = Credentials {
            expires_at: now_ms() + 60_000,
            ..creds.clone()
        };
        assert!(!fresh.expired());
    }
}
