//! Cloud attachment hosting: the resumable-upload state both cloud
//! surfaces share.
//!
//! The client hosts an over-limit attachment in the account's cloud drive
//! and sends a link instead of the bytes. Microsoft does it through
//! OneDrive (`crate::graph::drive`: `createUploadSession`, ranged PUTs to
//! the returned `uploadUrl`, `createLink`); Google through a Drive
//! resumable upload (`crate::gmail::drive`: session POST, ranged PUTs to
//! the `Location`, `permissions`, `webViewLink`). The wire shapes differ;
//! the byte-state machine of an upload session does not, so it lives here
//! once.
//!
//! Volatile, process-scoped state on `SharedHandles::cloud`. Uploaded
//! files are not authored fixture data, so they live outside the
//! `Fixture` image; `POST /test/fixture/reset` clears the entries but
//! never rewinds the id counters, so a URL or id handed out before a
//! reset can never name something minted after it.
//!
//! # The chunk rule
//!
//! A session pins the total length (Drive: the `X-Upload-Content-Length`
//! the session was opened with; OneDrive: the first chunk's
//! `Content-Range` total). Every chunk is validated - range shape, total,
//! body length - before anything changes. A chunk may not start past the
//! bytes already received (a gap); a chunk overlapping received bytes must
//! repeat them exactly, and only its tail is appended, so a client
//! replaying a chunk whose answer was lost is idempotent. The answer for a
//! window acknowledges at most what that window delivered
//! (`min(received, end + 1)`): a stale duplicate of an early window gets
//! the acknowledgment it earned, never a later offset the client would
//! refuse. Only a window whose acknowledgment reaches the total sees the
//! file, which is minted once and returned again on a replay.
//!
//! Completed uploads of both clouds are listed on `GET /test/cloud/files`
//! (`test_admin`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The externally visible base URL (`http://host:port`) of the listener
/// a request arrived on. `run.rs` layers it onto the Graph and Gmail
/// mounts from the bound socket address; upload URLs, session `Location`s
/// and share links are built from it, never from the request `Host`
/// header (the client admits these URLs only on its configured origin).
#[derive(Debug, Clone)]
pub struct MountBase(pub String);

/// Which cloud an upload or file belongs to. A session URL of one
/// provider never reaches a session of the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    OneDrive,
    GoogleDrive,
}

/// A stored, completed upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudFile {
    pub id: String,
    pub provider: Provider,
    pub account_id: String,
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    /// Sharing grants recorded against the file: OneDrive `createLink`
    /// `{type}:{scope}` pairs, Drive permission bodies as JSON text.
    pub shares: Vec<String>,
}

#[derive(Debug, Clone)]
struct Session {
    provider: Provider,
    account_id: String,
    name: String,
    mime_type: String,
    total: Option<u64>,
    received: Vec<u8>,
    file_id: Option<String>,
}

#[derive(Debug, Default)]
struct Inner {
    next_session: u64,
    next_file: u64,
    sessions: BTreeMap<String, Session>,
    files: BTreeMap<String, CloudFile>,
}

/// The shared upload store. Cloning is an `Arc` bump.
#[derive(Debug, Clone, Default)]
pub struct CloudStore(Arc<Mutex<Inner>>);

/// What a chunk PUT achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkOutcome {
    /// Bytes `0..next` are acknowledged; send from `next`.
    Partial { next: u64 },
    /// Every byte is in: the committed file.
    Complete(CloudFile),
}

/// Why a chunk PUT was refused. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkError {
    /// No session of this provider has the id.
    UnknownSession,
    /// `Content-Range` missing, malformed, or disagreeing with the body
    /// length or the session total.
    BadRange(String),
    /// A gap past the received bytes, or overlap bytes that differ.
    NotSatisfiable(String),
}

/// A new upload session's identity.
pub struct NewSession<'a> {
    pub provider: Provider,
    pub account_id: &'a str,
    pub name: &'a str,
    pub mime_type: &'a str,
    pub total: Option<u64>,
}

/// Parse `bytes a-b/total` (inclusive `b`).
fn parse_content_range(v: &str) -> Option<(u64, u64, u64)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let (a, b, total) = (
        a.trim().parse().ok()?,
        b.trim().parse().ok()?,
        total.trim().parse().ok()?,
    );
    (a <= b && b < total).then_some((a, b, total))
}

impl CloudStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().expect("cloud store lock poisoned")
    }

    /// Open an upload session; returns its id (`upload-N`).
    pub fn open_session(&self, s: &NewSession<'_>) -> String {
        let mut inner = self.lock();
        inner.next_session += 1;
        let id = format!("upload-{}", inner.next_session);
        inner.sessions.insert(
            id.clone(),
            Session {
                provider: s.provider,
                account_id: s.account_id.to_string(),
                name: s.name.to_string(),
                mime_type: s.mime_type.to_string(),
                total: s.total,
                received: Vec::new(),
                file_id: None,
            },
        );
        id
    }

    /// Apply one chunk. See the module docs for the rule.
    pub fn put_chunk(
        &self,
        provider: Provider,
        session_id: &str,
        content_range: Option<&str>,
        body: &[u8],
    ) -> Result<ChunkOutcome, ChunkError> {
        let mut inner = self.lock();
        let Inner {
            next_file,
            sessions,
            files,
            ..
        } = &mut *inner;
        let session = sessions
            .get_mut(session_id)
            .filter(|s| s.provider == provider)
            .ok_or(ChunkError::UnknownSession)?;
        let (a, b, total) = content_range
            .and_then(parse_content_range)
            .ok_or_else(|| ChunkError::BadRange("Content-Range must be bytes a-b/total".into()))?;
        if session.total.is_some_and(|t| t != total) {
            return Err(ChunkError::BadRange(
                "Content-Range total disagrees with the session length".into(),
            ));
        }
        if u64::try_from(body.len()).ok() != Some(b - a + 1) {
            return Err(ChunkError::BadRange(
                "body length disagrees with Content-Range".into(),
            ));
        }
        let received = session.received.len() as u64;
        if a > received {
            return Err(ChunkError::NotSatisfiable(format!(
                "chunk starts at {a} but only {received} bytes are received"
            )));
        }
        let overlap_end = received.min(b + 1);
        let start = usize::try_from(a).map_err(|_| ChunkError::BadRange("range".into()))?;
        let overlap =
            usize::try_from(overlap_end - a).map_err(|_| ChunkError::BadRange("range".into()))?;
        if session.received[start..start + overlap] != body[..overlap] {
            return Err(ChunkError::NotSatisfiable(
                "chunk repeats received bytes with different content".into(),
            ));
        }
        session.total = Some(total);
        session.received.extend_from_slice(&body[overlap..]);
        let ack = (session.received.len() as u64).min(b + 1);
        if ack < total {
            return Ok(ChunkOutcome::Partial { next: ack });
        }
        if let Some(id) = &session.file_id {
            let file = files.get(id).cloned().ok_or(ChunkError::UnknownSession)?;
            return Ok(ChunkOutcome::Complete(file));
        }
        *next_file += 1;
        let id = match provider {
            Provider::OneDrive => format!("driveitem-{next_file}"),
            Provider::GoogleDrive => format!("gdrive-file-{next_file}"),
        };
        let name = match provider {
            // OneDrive's `conflictBehavior: rename` resolves at commit.
            Provider::OneDrive => unique_name(files, &session.account_id, &session.name),
            Provider::GoogleDrive => session.name.clone(),
        };
        let file = CloudFile {
            id: id.clone(),
            provider,
            account_id: session.account_id.clone(),
            name,
            mime_type: session.mime_type.clone(),
            bytes: session.received.clone(),
            shares: Vec::new(),
        };
        files.insert(id.clone(), file.clone());
        session.file_id = Some(id);
        Ok(ChunkOutcome::Complete(file))
    }

    /// Cancel a session. `true` when a live (uncommitted) session of this
    /// provider was dropped; a committed session is never "cancelled" and
    /// its file stays.
    pub fn cancel(&self, provider: Provider, session_id: &str) -> bool {
        let mut inner = self.lock();
        let live = inner
            .sessions
            .get(session_id)
            .is_some_and(|s| s.provider == provider && s.file_id.is_none());
        if live {
            inner.sessions.remove(session_id);
        }
        live
    }

    /// The file `id` of `provider` owned by `account_id`.
    pub fn file(&self, provider: Provider, account_id: &str, id: &str) -> Option<CloudFile> {
        self.lock()
            .files
            .get(id)
            .filter(|f| f.provider == provider && f.account_id == account_id)
            .cloned()
    }

    /// Record a sharing grant on a file. Returns the grant's 1-based
    /// position on the file (stable: a repeated grant gets its first
    /// position back) and whether it was new.
    pub fn share(
        &self,
        provider: Provider,
        account_id: &str,
        file_id: &str,
        grant: String,
    ) -> Option<(usize, bool)> {
        let mut inner = self.lock();
        let file = inner
            .files
            .get_mut(file_id)
            .filter(|f| f.provider == provider && f.account_id == account_id)?;
        if let Some(pos) = file.shares.iter().position(|g| *g == grant) {
            return Some((pos + 1, false));
        }
        file.shares.push(grant);
        Some((file.shares.len(), true))
    }

    /// Every stored file, by id. Test introspection.
    pub fn files(&self) -> Vec<CloudFile> {
        self.lock().files.values().cloned().collect()
    }

    /// Drop every session and file; counters keep counting.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.sessions.clear();
        inner.files.clear();
    }
}

/// `path` (a drive-relative `folder/name`), or the same folder with the
/// name renamed `stem N.ext`, the smallest `N` no OneDrive file of the
/// account already holds - OneDrive's `conflictBehavior: rename`.
fn unique_name(files: &BTreeMap<String, CloudFile>, account_id: &str, path: &str) -> String {
    let taken = |n: &str| {
        files
            .values()
            .any(|f| f.provider == Provider::OneDrive && f.account_id == account_id && f.name == n)
    };
    if !taken(path) {
        return path.to_string();
    }
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), path),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (1u64..)
        .map(|n| format!("{dir}{stem} {n}{ext}"))
        .find(|n| !taken(n))
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(store: &CloudStore, total: Option<u64>) -> String {
        store.open_session(&NewSession {
            provider: Provider::GoogleDrive,
            account_id: "a",
            name: "f.bin",
            mime_type: "application/octet-stream",
            total,
        })
    }

    #[test]
    fn a_stale_window_gets_the_ack_it_earned() {
        let store = CloudStore::default();
        let id = session(&store, Some(6));
        let p = Provider::GoogleDrive;
        assert_eq!(
            store.put_chunk(p, &id, Some("bytes 0-1/6"), b"ab"),
            Ok(ChunkOutcome::Partial { next: 2 })
        );
        assert_eq!(
            store.put_chunk(p, &id, Some("bytes 2-3/6"), b"cd"),
            Ok(ChunkOutcome::Partial { next: 4 })
        );
        // A delayed duplicate of the first window.
        assert_eq!(
            store.put_chunk(p, &id, Some("bytes 0-1/6"), b"ab"),
            Ok(ChunkOutcome::Partial { next: 2 })
        );
        let Ok(ChunkOutcome::Complete(f)) = store.put_chunk(p, &id, Some("bytes 4-5/6"), b"ef")
        else {
            panic!("final chunk completes");
        };
        assert_eq!(f.bytes, b"abcdef");
        // A replay of the final window returns the same file, no second mint.
        let Ok(ChunkOutcome::Complete(g)) = store.put_chunk(p, &id, Some("bytes 4-5/6"), b"ef")
        else {
            panic!("replay completes");
        };
        assert_eq!(g.id, f.id);
        assert_eq!(store.files().len(), 1);
    }

    #[test]
    fn gaps_differing_overlaps_and_bad_ranges_change_nothing() {
        let store = CloudStore::default();
        let id = session(&store, Some(4));
        let p = Provider::GoogleDrive;
        assert!(matches!(
            store.put_chunk(p, &id, Some("bytes 2-3/4"), b"cd"),
            Err(ChunkError::NotSatisfiable(_))
        ));
        assert!(matches!(
            store.put_chunk(p, &id, Some("bytes 0-1/5"), b"ab"),
            Err(ChunkError::BadRange(_))
        ));
        assert!(matches!(
            store.put_chunk(p, &id, Some("bytes 0-2/4"), b"ab"),
            Err(ChunkError::BadRange(_))
        ));
        store.put_chunk(p, &id, Some("bytes 0-1/4"), b"ab").unwrap();
        assert!(matches!(
            store.put_chunk(p, &id, Some("bytes 1-2/4"), b"Xc"),
            Err(ChunkError::NotSatisfiable(_))
        ));
        // Overlapping, matching bytes append only the tail.
        assert_eq!(
            store.put_chunk(p, &id, Some("bytes 1-2/4"), b"bc"),
            Ok(ChunkOutcome::Partial { next: 3 })
        );
        assert!(matches!(
            store.put_chunk(Provider::OneDrive, &id, Some("bytes 3-3/4"), b"d"),
            Err(ChunkError::UnknownSession)
        ));
    }

    #[test]
    fn clear_keeps_counters_so_old_ids_never_return() {
        let store = CloudStore::default();
        let first = session(&store, None);
        store.clear();
        let second = session(&store, None);
        assert_ne!(first, second);
        assert!(!store.cancel(Provider::GoogleDrive, &first));
    }
}
