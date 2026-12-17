//! On-disk SMTP submission spool: every logged submission written as
//! `<n>.eml` (the captured octets) plus `<n>.json` (the
//! `GET /test/smtp/submissions` object), for consumers that can read
//! files but cannot make HTTP calls. Contract in
//! `reference/ratatoskr-smtp-surface.md` § "Submission spool".
//!
//! Publication rules:
//! - `<n>` is the submission's acceptance order (its
//!   [`crate::smtp::Submission::seq`]), decimal, zero-padded to at least
//!   four digits, never reused within a process.
//! - Each file is written to a hidden temp name and renamed into place,
//!   the JSON first and the EML last, so an `.eml` present means its
//!   pair is complete. Final names are written once per run.
//! - The directory is claimed at startup ([`Spool::claim`]): every entry
//!   matching this module's name grammar is removed, nothing else is
//!   touched. That runs before the readiness sentinel, so no pair left by
//!   an earlier run is visible once readiness exists.

use std::path::{Path, PathBuf};

/// A claimed spool directory.
#[derive(Debug)]
pub struct Spool {
    dir: PathBuf,
}

impl Spool {
    /// Create `dir` if needed and remove every entry in it that matches
    /// the spool's name grammar ([`is_spool_name`]). An error leaves the
    /// directory in an unknown state; the caller runs with the spool off.
    pub fn claim(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_str().is_some_and(is_spool_name) {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Publish submission `seq`: `json` then `eml`, each temp + rename.
    /// Returns the file stem (`0001`). Blocking; call off the async
    /// workers.
    pub fn publish(&self, seq: u64, json: &[u8], eml: &[u8]) -> std::io::Result<String> {
        let stem = stem(seq);
        self.write_one(&stem, "json", json)?;
        self.write_one(&stem, "eml", eml)?;
        Ok(stem)
    }

    fn write_one(&self, stem: &str, ext: &str, bytes: &[u8]) -> std::io::Result<()> {
        let tmp = self.dir.join(format!(".{stem}.{ext}.tmp"));
        let dst = self.dir.join(format!("{stem}.{ext}"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &dst)
    }
}

/// The file stem of submission `seq`: decimal, at least four digits.
pub fn stem(seq: u64) -> String {
    format!("{seq:04}")
}

/// Whether `name` is one the spool writes: `<digits>.eml`,
/// `<digits>.json`, or their temp forms `.<digits>.eml.tmp` /
/// `.<digits>.json.tmp`, with at least four digits. Startup cleanup and
/// the request-log collision check both read this one rule.
pub fn is_spool_name(name: &str) -> bool {
    let core = match name.strip_prefix('.') {
        Some(rest) => match rest.strip_suffix(".tmp") {
            Some(core) => core,
            None => return false,
        },
        None => name,
    };
    let Some((digits, ext)) = core.split_once('.') else {
        return false;
    };
    digits.len() >= 4 && digits.bytes().all(|b| b.is_ascii_digit()) && matches!(ext, "eml" | "json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_grammar() {
        for ok in [
            "0001.eml",
            "0001.json",
            "10000.eml",
            ".0042.json.tmp",
            ".0042.eml.tmp",
        ] {
            assert!(is_spool_name(ok), "{ok}");
        }
        for no in [
            "001.eml",
            "requests.jsonl",
            "0001.txt",
            "0001.eml.tmp",
            ".0001.eml",
            "00a1.eml",
            "0001.json.bak",
            "tls-cert.pem",
        ] {
            assert!(!is_spool_name(no), "{no}");
        }
        assert_eq!(stem(7), "0007");
        assert_eq!(stem(12345), "12345");
    }
}
