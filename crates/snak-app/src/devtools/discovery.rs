//! The per-run token and the discovery file that tells agents where the
//! endpoint listens. Both stay owner-only; the token never reaches the log.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::Serialize;

const TOKEN_BYTES: usize = 32;

/// What `snak-devtools` reads to find and call a running instance.
#[derive(Serialize)]
pub struct Discovery<'a> {
    pub pid: u32,
    pub port: u16,
    pub token: &'a str,
    pub demo: bool,
    pub version: &'a str,
}

/// The folder for discovery files: `devtools` next to the log.
pub fn dir() -> Option<PathBuf> {
    Some(crate::log::path()?.parent()?.join("devtools"))
}

pub fn file_for(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.json"))
}

/// Where `screenshot` writes this process's capture, overwritten each time.
pub fn screenshot_for(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}-screenshot.png"))
}

/// 32 bytes from the system's random source, as hex.
pub fn new_token() -> std::io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Writes the file with mode 0600 inside a 0700 folder, replacing one an
/// earlier process with the same pid left behind.
#[cfg(unix)]
pub fn write(dir: &Path, discovery: &Discovery<'_>) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let path = file_for(dir, discovery.pid);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let json = serde_json::to_vec_pretty(discovery).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(&json)?;
    Ok(path)
}

#[cfg(not(unix))]
pub fn write(_: &Path, _: &Discovery<'_>) -> std::io::Result<PathBuf> {
    Err(std::io::Error::other(
        "devtools needs owner-only files, which only unix systems give here",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn tokens_are_long_and_differ_each_time() {
        let a = new_token().expect("token");
        let b = new_token().expect("token");
        assert_eq!(a.len(), TOKEN_BYTES * 2);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn the_file_is_owner_only_and_replaces_a_stale_one() {
        let dir = std::env::temp_dir().join(format!(
            "snak-discovery-test-{}-{}",
            std::process::id(),
            new_token().expect("token")
        ));
        let discovery = Discovery {
            pid: 42,
            port: 1234,
            token: "secret",
            demo: true,
            version: "0.0.0",
        };
        let path = write(&dir, &discovery).expect("first write");
        let path_again = write(&dir, &discovery).expect("second write over the first");
        assert_eq!(path, path_again);
        let mode = |p: &Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);
        let read: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        assert_eq!(read["port"], 1234);
        assert_eq!(read["token"], "secret");
        let _ = std::fs::remove_dir_all(dir);
    }
}
