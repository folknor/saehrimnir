//! Atomic file publication. The readiness sentinel (`<name> <port>` per
//! line) is what brokkr polls for, so it is written to a hidden sibling
//! temp file and renamed into place: a reader sees either nothing or the
//! whole file. `write_atomic` is shared by anything else published
//! beside it (the TLS cert PEM, written before the sentinel). Which
//! lines are written and when: `reference/orchestration.md`.

use std::io;
use std::path::Path;

use tokio::fs;

/// One line of the readiness sentinel: `<name> <port>`.
#[derive(Debug, Clone, Copy)]
pub struct ProtocolPort {
    /// Wire name as it appears in the sentinel: the protocol name
    /// in upper-case (`JMAP`, `IMAP`, ...). `reference/orchestration.md`
    /// lists which names are written and when.
    pub name: &'static str,
    pub port: u16,
}

/// Atomically write the readiness sentinel to `path`.
///
/// Format: one `<name> <port>\n` line per entry. Writes to a sibling
/// temp file in the same directory, then renames into place. Same-
/// filesystem rename is atomic on POSIX.
pub async fn write_ready(path: &Path, ports: &[ProtocolPort]) -> io::Result<()> {
    let mut body = String::new();
    for p in ports {
        body.push_str(&format!("{} {}\n", p.name, p.port));
    }
    write_atomic(path, body.as_bytes()).await
}

/// Write `bytes` to `path` via a sibling temp file and a rename, so a
/// reader never observes a partial file.
pub async fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no filename"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(".tmp");
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, bytes).await?;
    fs::rename(&tmp_path, path).await?;
    Ok(())
}
