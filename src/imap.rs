//! IMAP server.
//!
//! Per-connection state machine driven by `serve_connection` over any
//! `AsyncRead + AsyncWrite` (a `TcpStream` in production, a
//! `tokio::io::DuplexStream` in tests). The accept loop in [`serve`]
//! spawns one task per accepted socket and stops accepting when the
//! shared shutdown future fires.
//!
//! Accepts credentials except for the reserved password (see
//! [`REJECT_AUTH_PASSWORD`]). Transport is plaintext with `STARTTLS` when
//! the process has a TLS acceptor, or TLS from the first byte on the
//! opt-in implicit-TLS listener ([`Transport`]). The commands handled
//! are the arms of `Conn::dispatch`; anything else returns tagged
//! `BAD`. See `docs/protocols/imap.md` for the wire contract.
//!
//! # Transport
//!
//! Connections run over a type-erased `Box<dyn tls::Stream>` so
//! `STARTTLS` swaps the stream in place. [`Handles`] bundles the process
//! handles (fixture, dispatcher, token store, request log, latency knob,
//! optional TLS acceptor) a connection is served with. The opt-in
//! `--imaps-port` listener ([`Transport::ImplicitTls`]) is announced as
//! a conditional `IMAPS` sentinel line. See
//! `docs/protocols/imap.md` § "Connection lifecycle".
//!
//! # Selection, rights and shared folders
//!
//! `SELECT #user/<owner>/<path>` records the owner on the connection's
//! `Selection`, and every selected-mailbox read (`UID FETCH`,
//! `UID SEARCH`, `IDLE`) scopes through `Conn::effective_account`, so a
//! shared SELECT reads the owner's messages while the connection stays
//! authenticated as the borrowing account. Rights are read LIVE from the
//! fixture per command (`Fixture::rights_for`), never snapshotted at
//! SELECT, so a change-script `acl_grant` / `acl_revoke` is visible on an
//! open connection. Every write to the selection (`UID STORE`,
//! `UID EXPUNGE`, `CLOSE`, the source of `UID MOVE`) goes through the one gate
//! `Conn::selection_write_refusal` under the mutation's own write guard:
//! CLOSE silently skips a refused expunge. For other commands, an
//! EXAMINE selection refuses `NO [READ-ONLY]`, then the live rights
//! must hold `e` (EXPUNGE) or `te` (MOVE); STORE is judged per flag
//! through `flag_right`, the same table PERMANENTFLAGS derives from.
//! `UID COPY` / `UID MOVE` resolve personal and `#user/` targets alike
//! and check both sides under their write guard (`copy_move_target`).
//! Rights changes on the open selection are announced untagged before
//! the next command and on IDLE wakes; read access stays latched. See
//! `docs/protocols/imap.md` for the rights table and the
//! NAMESPACE / ACL surface.
//!
//! # UID space and incarnations
//!
//! UIDs come from `Fixture::mailbox_uid_history` (slots are never
//! reclaimed, so UIDNEXT only grows) and UIDVALIDITY from
//! `Fixture::imap_uidvalidity`. A session whose selected mailbox changed
//! incarnation (deleted, UID-space reset, or a `/test/fixture/reset`
//! rewind, tracked by `reset_epoch`) is closed with `* BYE`: checked
//! before every command and again under the guard each UID-resolving
//! command uses (`Conn::selection_is_stale`). See
//! `docs/protocols/imap.md` § "Mailbox incarnations" and
//! § "UID-space reset".
//!
//! # Selected mailbox updates
//!
//! Command boundaries and IDLE share one announced sequence map. UID
//! commands snapshot the diff under the guard that numbers their own
//! responses, then send it first. A sequence-number SEARCH defers
//! removals and keeps the old positions until a safe boundary.
//! With `defer_read_updates`, UID reads also retain old positions
//! and leave all unsolicited changes pending for IDLE or a write.
//! `Conn::cmd_idle` registers a waiter on the owning account before its
//! first sync. Each wake triggers the same diff, so coalescing wakes
//! loses no updates. IDLE has no observability log of its own.
//!
//! # Mutations
//!
//! `UID STORE`, `UID COPY`, `UID MOVE`, `UID EXPUNGE`, `CLOSE`, `APPEND` and
//! `CREATE` / `RENAME` / `DELETE` each take a brief write guard,
//! mutate the shared `Fixture` and record a transition, so the change
//! surfaces on every other protocol's change feed. Mailbox ids mint
//! through `Fixture::mint_mailbox_id` and `DELETE` through
//! `Fixture::destroy_mailbox_cascade`, both shared with Graph and Gmail.

mod utf7;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::tls::TlsAcceptor;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;

use jiff::{Timestamp, civil};

use crate::fixture::{
    Address, Attachment, Email, Fixture, IMAP_DELETED_KEYWORD, Mailbox, OWNER_RIGHTS, Role,
};

/// Greeting line emitted as soon as the connection is accepted, before
/// the client says anything. Per RFC 3501 sec 7.1, an `* OK` greeting
/// puts the connection in the Not Authenticated state.
pub const GREETING: &str = "* OK saehrimnir IMAP4rev1 ready\r\n";

/// Capabilities advertised in response to `CAPABILITY` and on every
/// `OK [CAPABILITY ...]` resp-text. The pre-auth `CAPABILITY` reply
/// appends `STARTTLS` when it is on offer (`Conn::offers_starttls`);
/// nothing is ever `LOGINDISABLED`, since auth accepts anything over
/// either transport. The `AUTH=` mechanisms are every one
/// `cmd_authenticate` completes.
pub const CAPABILITIES: &str = "IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR \
     IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400";

/// Other-users namespace prefix (RFC 2342). Mailboxes another account
/// has shared with the authenticated one (via a fixture `[[acl]]`
/// grant) surface under `#user/<owner>/<path>`. Advertised by
/// `NAMESPACE`; recognised on `LIST` / `SELECT` / `MYRIGHTS` /
/// `GETACL`.
pub use crate::mailbox_tree::SHARED_NAMESPACE_PREFIX;

/// Fixture opt-ins under `[quirks.imap]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub conflicting_literals: bool,
    pub reject_non_sync_literals: bool,
    pub partial_status: bool,
    pub omit_status_uidvalidity: bool,
    pub lenient_login: bool,
    pub lenient_plain: bool,
    pub close_without_expunge: bool,
    pub defer_read_updates: bool,
    pub omit_header_separator: bool,
    pub reject_header_fields: bool,
}

/// Reserved password for testing authentication failures. LOGIN and
/// AUTHENTICATE PLAIN / LOGIN reject this exact, case-sensitive value
/// with NO [AUTHENTICATIONFAILED] before binding the account.
pub const REJECT_AUTH_PASSWORD: &str = "saehrimnir-reject-auth";

/// True when a presented basic-auth password is the reserved
/// rejection sentinel (see `REJECT_AUTH_PASSWORD`).
pub(crate) fn is_reject_password(pass: &str) -> bool {
    pass == REJECT_AUTH_PASSWORD
}

/// Per-connection state machine, RFC 3501 sec 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    NotAuthenticated,
    Authenticated,
    Selected,
    Logout,
}

/// The process-wide handles every IMAP connection is served with.
/// Cheap to clone (each is an `Arc` underneath).
#[derive(Clone)]
pub struct Handles {
    pub fixture: crate::shared::FixtureHandle,
    /// `None` for callback-free scenarios (TOML fixtures or Lua
    /// scenarios that registered no `on()` handlers); when present,
    /// protocol commands consult it before generating their default
    /// responses.
    pub dispatcher: Option<Arc<crate::lua::Dispatcher>>,
    pub token_store: crate::oauth::TokenStore,
    pub request_log: crate::request_log::RequestLog,
    pub latency: crate::latency::LatencyKnob,
    /// The process TLS acceptor. `Some` makes a plaintext connection
    /// advertise and honour `STARTTLS`; it is also what the
    /// implicit-TLS listener handshakes with. `None` (the test
    /// default) keeps the plaintext wire byte-identical to a server
    /// with no TLS at all.
    pub tls: Option<Arc<TlsAcceptor>>,
}

impl Handles {
    /// Handles over `fixture` with every other handle fresh and no TLS.
    pub fn new(fixture: crate::shared::FixtureHandle) -> Self {
        Self {
            fixture,
            dispatcher: None,
            token_store: crate::oauth::TokenStore::default(),
            request_log: crate::request_log::RequestLog::default(),
            latency: crate::latency::LatencyKnob::default(),
            tls: None,
        }
    }
}

/// How an accepted socket starts out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Plaintext greeting; `STARTTLS` upgrades if an acceptor exists.
    Plain,
    /// TLS handshake before the greeting (the `imaps` port). Requires
    /// `Handles::tls`.
    ImplicitTls,
}

/// Run the accept loop until `shutdown` flips. Each accepted connection
/// runs in its own task; in-flight connections drop when their socket
/// is closed or when the shutdown signal interrupts a read.
pub async fn serve(
    listener: TcpListener,
    handles: Handles,
    transport: Transport,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    loop {
        tokio::select! {
            biased;
            _ = crate::shutdown::requested(&mut shutdown) => return Ok(()),
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer)) => {
                        let handles = handles.clone();
                        let mut sd = shutdown.clone();
                        tokio::spawn(async move {
                            let r = match transport {
                                Transport::Plain => serve_connection(stream, handles, &mut sd).await,
                                Transport::ImplicitTls => serve_tls_connection(stream, handles, &mut sd).await,
                            };
                            if let Err(e) = r {
                                eprintln!("saehrimnir: imap connection {peer}: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        eprintln!("saehrimnir: imap accept error: {e}");
                    }
                }
            }
        }
    }
}

/// Drive a single plaintext IMAP connection (greeting first, then
/// commands; `STARTTLS` upgrades in place when `handles.tls` is set).
pub async fn serve_connection<S>(
    stream: S,
    handles: Handles,
    shutdown: &mut watch::Receiver<bool>,
) -> std::io::Result<()>
where
    S: crate::tls::Stream + 'static,
{
    let connection_id = crate::connection_id::next();
    run_connection(Box::new(stream), false, connection_id, handles, shutdown).await
}

/// Drive a single implicit-TLS IMAP connection: the TLS handshake runs
/// before anything else, then the greeting goes out over TLS. Errors
/// when `handles.tls` is `None`.
pub async fn serve_tls_connection<S>(
    stream: S,
    handles: Handles,
    shutdown: &mut watch::Receiver<bool>,
) -> std::io::Result<()>
where
    S: crate::tls::Stream + 'static,
{
    let Some(acceptor) = handles.tls.clone() else {
        return Err(std::io::Error::other(
            "implicit-TLS IMAP connection without a TLS acceptor",
        ));
    };
    // Allocated per accepted socket, before the handshake, like the
    // plain path: a socket whose handshake fails still had an id.
    let connection_id = crate::connection_id::next();
    let Some(tls) = handshake(&acceptor, Box::new(stream), shutdown).await? else {
        return Ok(());
    };
    run_connection(tls, true, connection_id, handles, shutdown).await
}

/// Server-side TLS handshake raced against shutdown. `Ok(None)` means
/// shutdown won and the connection should just end.
async fn handshake(
    acceptor: &TlsAcceptor,
    stream: Box<dyn crate::tls::Stream>,
    shutdown: &mut watch::Receiver<bool>,
) -> std::io::Result<Option<Box<dyn crate::tls::Stream>>> {
    tokio::select! {
        biased;
        _ = crate::shutdown::requested(shutdown) => Ok(None),
        r = crate::tls::accept(acceptor, stream) => r.map(Some),
    }
}

async fn run_connection(
    stream: Box<dyn crate::tls::Stream>,
    tls_active: bool,
    connection_id: u64,
    handles: Handles,
    shutdown: &mut watch::Receiver<bool>,
) -> std::io::Result<()> {
    let Handles {
        fixture,
        dispatcher,
        token_store,
        request_log,
        latency,
        tls,
    } = handles;
    let (primary_account_id, quirks) = {
        let fix = fixture.read().expect("fixture lock poisoned");
        let mut quirks = fix.quirks.imap;
        // A malformed identity must never select among accounts.
        if fix.accounts.len() != 1 {
            quirks.lenient_login = false;
            quirks.lenient_plain = false;
        }
        (fix.primary_account().id.clone(), quirks)
    };
    let mut conn = Conn {
        io: BufReader::new(stream),
        state: State::NotAuthenticated,
        quirks,
        fixture,
        dispatcher,
        token_store,
        request_log,
        latency,
        selection: None,
        account_id: primary_account_id,
        connection_id,
        qresync_enabled: false,
        condstore_enabled: false,
        tls,
        tls_active,
    };

    conn.write_line(GREETING.trim_end_matches("\r\n")).await?;

    loop {
        let (line, message) = match conn.read_command_line(shutdown).await? {
            ReadOutcome::Line(line, message) => (line, message),
            ReadOutcome::AppendTooBig(tag) => {
                conn.write_line(&format!(
                    "{tag} NO [TOOBIG] APPEND exceeds {APPEND_LIMIT} octets"
                ))
                .await?;
                continue;
            }
            ReadOutcome::Refused { tag, reason } => {
                let tag = if tag.is_empty() { "*" } else { tag.as_str() };
                conn.write_line(&format!("{tag} BAD {reason}")).await?;
                continue;
            }
            ReadOutcome::Unframeable(reason) => {
                let _ = conn.write_line(&format!("* BYE {reason}")).await;
                return Ok(());
            }
            ReadOutcome::PeerClosed => return Ok(()),
            ReadOutcome::Shutdown => {
                let _ = conn.write_line("* BYE saehrimnir shutting down").await;
                return Ok(());
            }
        };
        conn.latency.sleep_for("imap").await;
        // Any command on a stale selection, NOOP included (it is how a
        // polling client learns of changes), ends the session. The
        // UID-resolving commands repeat the check under their own guard.
        let stale = conn.selection_is_stale(&conn.fix_read());
        if stale {
            return conn.bye_stale_selection().await;
        }
        // Rights are checked per command, so a mid-session ACL change
        // is announced before the next command runs (RFC 4314 section 4).
        conn.refresh_selection_status().await?;
        conn.dispatch(&line, message.as_deref(), shutdown).await?;
        if conn.state == State::Logout {
            return Ok(());
        }
    }
}

/// What a SELECT/EXAMINE pinned the selection to, both values read
/// under the guard that produced the response. UIDVALIDITY catches a
/// UID-space reset; the fixture's `reset_epoch` catches a
/// `/test/fixture/reset` rewind, which can restore a baseline with the
/// same UIDVALIDITY and older UID contents.
#[derive(Clone, Copy)]
struct SelectedEpoch {
    uidvalidity: u32,
    reset_epoch: u64,
}

/// The mailbox a successful SELECT / EXAMINE opened, and everything the
/// session pinned about it. `None` on the connection whenever nothing is
/// selected: a failed SELECT / EXAMINE clears it (RFC 3501 6.3.1), as
/// does CLOSE.
struct Selection {
    /// Fixture id of the selected mailbox.
    mailbox_id: String,
    /// Account whose messages the mailbox holds: the shared folder's
    /// owner for a `#user/<owner>/...` selection, else the connection's
    /// own account. Every selected-mailbox read scopes through it, so a
    /// shared SELECT reads the owner's messages while the connection
    /// stays authenticated as the borrowing account.
    owner: String,
    /// The incarnation the SELECT / EXAMINE announced. UIDs must not
    /// change meaning within a session (RFC 3501 2.3.1.1), so once the
    /// live mailbox stops matching it - a UID-space reset, a delete, any
    /// `/test/fixture/reset` rewind - every UID this session holds is
    /// void and the connection is closed with `* BYE`, as real servers
    /// do (RFC 2683 3.4.3). See [`Conn::selection_is_stale`].
    epoch: SelectedEpoch,
    /// Opened with EXAMINE: read-only whatever the rights (RFC 3501
    /// 6.3.2). Every write on the selection refuses
    /// (`Conn::selection_write_refusal`).
    examined: bool,
    /// The PERMANENTFLAGS and access the session was last told. Rights
    /// are read live per command, so when they move mid-session the
    /// difference is announced untagged (`Conn::refresh_selection_status`).
    announced: SelectionStatus,
    view: MailboxView,
}

/// The sequence map announced by SELECT / EXAMINE and subsequent updates.
/// Every sync accounts for all changes through one owner modseq. This
/// also makes polling an unchanged mailbox cheap.
struct MailboxView {
    uids: Vec<u32>,
    modseq: u64,
    /// A sequence-number SEARCH left expunged slots in the map. Even
    /// with no further transitions, the next safe command must sync.
    deferred: bool,
}

/// What the rights on a selection let the client do, in the two shapes
/// the wire reports: the PERMANENTFLAGS list and READ-WRITE / READ-ONLY.
/// Derived only by [`selection_status`].
#[derive(Clone, PartialEq, Eq)]
struct SelectionStatus {
    /// Space-joined PERMANENTFLAGS content, without the parentheses.
    permanent_flags: String,
    read_write: bool,
}

/// Per-connection bag: the stream plus the session state every command
/// handler reads and writes.
struct Conn {
    /// The connection's byte stream, plaintext or TLS. Type-erased so
    /// `STARTTLS` can swap the plaintext stream for a `TlsStream` over
    /// it mid-session. `BufReader` passes writes straight through.
    io: BufReader<Box<dyn crate::tls::Stream>>,
    state: State,
    /// The process TLS acceptor, if any. Gates whether `STARTTLS` is
    /// advertised and honoured.
    tls: Option<Arc<TlsAcceptor>>,
    /// Whether this connection is already encrypted (implicit-TLS
    /// port, or a completed `STARTTLS`). An encrypted connection
    /// neither advertises nor accepts `STARTTLS` again.
    tls_active: bool,
    quirks: Quirks,
    fixture: crate::shared::FixtureHandle,
    dispatcher: Option<Arc<crate::lua::Dispatcher>>,
    /// Token store. Used to resolve `AUTHENTICATE XOAUTH2` /
    /// `OAUTHBEARER` bearer tokens to the account they authorize,
    /// matching the OAuth flow Gmail / gcal / People use.
    token_store: crate::oauth::TokenStore,
    /// Cross-protocol request log handle. Cheap to clone (it's an
    /// `Arc<Mutex<...>>`); tests that don't care just pass
    /// `RequestLog::default()`.
    request_log: crate::request_log::RequestLog,
    /// Per-protocol latency knob (test-only). Consulted before each
    /// dispatched command so harness scripts can simulate slow links.
    latency: crate::latency::LatencyKnob,
    /// The open selection, if any. Set by a successful SELECT/EXAMINE,
    /// cleared by a failed one and by CLOSE.
    selection: Option<Selection>,
    /// Account this connection is scoped to. Default = primary;
    /// LOGIN and AUTHENTICATE parse the supplied credential and
    /// rebind to a matching declared account if the username (or
    /// the bearer token, for XOAUTH2 / OAUTHBEARER) resolves. A
    /// credential that doesn't match any account leaves this on
    /// primary, matching the v0 "no auth in v0" baseline.
    account_id: String,
    /// Per-accepted-TCP-connection id stamped onto every entry this
    /// connection records into [`request_log`]. Allocated once per
    /// `serve_connection` call from `connection_id::next()`; lets
    /// harness scripts group entries by session (one LOGIN +
    /// N SELECTs vs N LOGINs + N SELECTs).
    connection_id: u64,
    /// Whether the client has `ENABLE QRESYNC`d this session (RFC 7162
    /// Section 3.1). Gates the expunge-report shape on `UID MOVE` /
    /// `UID EXPUNGE`: a QRESYNC-enabled connection gets `* VANISHED`,
    /// otherwise `* N EXPUNGE` (RFC 6851 Section 3 / RFC 7162 Section
    /// 3.2.10).
    qresync_enabled: bool,
    /// Whether a CONDSTORE-enabling command (RFC 7162 Section 3.1) has
    /// run on this connection: `ENABLE CONDSTORE` / `ENABLE QRESYNC`,
    /// `SELECT` / `EXAMINE` with `(CONDSTORE)` or `(QRESYNC ...)`, a
    /// `FETCH` naming `MODSEQ` or carrying `CHANGEDSINCE`, a `STORE`
    /// carrying `UNCHANGEDSINCE`, or a `STATUS` asking for
    /// `HIGHESTMODSEQ`. Latched for the connection's lifetime. Once set,
    /// every untagged FETCH a STORE causes carries `MODSEQ` (RFC 7162
    /// Section 3.1, which also requires UID; UID STORE always sends it).
    /// A client that never enables CONDSTORE sees no MODSEQ it did not
    /// ask for.
    condstore_enabled: bool,
}

enum ReadOutcome {
    /// Command syntax with text literals spliced in for take_literal.
    /// The APPEND message, when present, travels separately as octets.
    Line(String, Option<Vec<u8>>),
    AppendTooBig(String),
    /// A command refused while framing it, with its tag (empty when none
    /// could be read). By the time this is returned the reader stands
    /// at the start of the next command.
    Refused {
        tag: String,
        reason: &'static str,
    },
    /// The command cannot be framed, so the stream cannot be resynced:
    /// answer `* BYE` and close.
    Unframeable(&'static str),
    PeerClosed,
    Shutdown,
}

/// Octets one command may occupy, lines and literals together. A
/// synchronizing literal that would pass it is refused before the
/// client sends it; a line or non-synchronizing literal that passes it
/// cannot be skipped reliably and closes the connection.
const MAX_COMMAND_OCTETS: usize = 1 << 20;
/// Global RFC 7889 ceiling (25 MiB), advertised in CAPABILITIES.
const APPEND_LIMIT: usize = 25 << 20;

/// A trailing literal marker on a command line segment (RFC 3501 4.3,
/// `{n}`; RFC 7888 `{n+}`): the text before it, the octet count, and
/// whether it is the non-synchronizing form. `None` when the segment
/// does not end in one.
fn literal_marker(segment: &[u8]) -> Option<(&[u8], usize, bool)> {
    let body = segment.strip_suffix(b"}")?;
    let open = body.iter().rposition(|&b| b == b'{')?;
    let (digits, plus) = match body[open + 1..].strip_suffix(b"+") {
        Some(d) => (d, true),
        None => (&body[open + 1..], false),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    // An absurd count does not parse; treat it as over budget.
    let n = std::str::from_utf8(digits)
        .ok()?
        .parse()
        .unwrap_or(usize::MAX);
    Some((&body[..open], n, plus))
}

impl Conn {
    async fn write_line(&mut self, s: &str) -> std::io::Result<()> {
        self.io.write_all(s.as_bytes()).await?;
        self.io.write_all(b"\r\n").await?;
        self.io.flush().await
    }

    /// Acquire a brief read guard on the shared fixture. Callers must
    /// drop the guard before any `.await` or dispatcher callback;
    /// holding it across an await would block every subsequent
    /// connection attempting a write (`Email/set` / `Mailbox/set` on
    /// the JMAP listener) and risk deadlock with the dispatcher. In
    /// practice each command pulls owned data out of the guard
    /// (`Vec<ListEntry>`, `Counts`, etc.) and writes the wire bytes
    /// after the guard drops.
    fn fix_read(&self) -> std::sync::RwLockReadGuard<'_, Fixture> {
        self.fixture.read().expect("fixture lock poisoned")
    }

    /// Read the next top-level command line, racing against shutdown so
    /// SIGTERM during an idle connection exits cleanly.
    async fn read_command_line(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> std::io::Result<ReadOutcome> {
        tokio::select! {
            biased;
            _ = crate::shutdown::requested(shutdown) => Ok(ReadOutcome::Shutdown),
            r = self.read_framed_command() => r,
        }
    }

    /// Frame one command off the wire (RFC 3501 4.3): read a line; while
    /// it ends in a literal marker, read that many octets and the line
    /// that follows. A synchronizing `{n}` is answered `+` before its
    /// octets are read, or refused with a tagged BAD instead (the client
    /// then abandons the command and sends no octets). A `{n+}` needs no
    /// continuation. If refused, its octets are still consumed within
    /// the framing budget.
    /// Framing counts octets first and checks UTF-8 after, per line and
    /// per text literal, keeping every splice on a char boundary. The
    /// final APPEND literal gets its own size budget and byte buffer.
    async fn read_framed_command(&mut self) -> std::io::Result<ReadOutcome> {
        use tokio::io::AsyncReadExt;
        let mut command = String::new();
        let mut message = None;
        let mut budget = MAX_COMMAND_OCTETS;
        let mut tag: Option<String> = None;
        let mut refusal: Option<&'static str> = None;
        // A valid {n+} mailbox can precede a {n+} APPEND message.
        // Keep recognising the latter under its own 25 MiB budget
        // even when the quirk will reject the entire command.
        let mut literal_refusal = None;
        loop {
            // Bounded read: a line longer than what is left of the
            // budget is not buffered whole.
            let mut raw = Vec::new();
            let limit = u64::try_from(budget).expect("budget fits in u64") + 2;
            let n = (&mut self.io)
                .take(limit)
                .read_until(b'\n', &mut raw)
                .await?;
            if n == 0 {
                return Ok(ReadOutcome::PeerClosed);
            }
            if raw.last() != Some(&b'\n') {
                return Ok(if n as u64 == limit {
                    ReadOutcome::Unframeable("command too long")
                } else {
                    // EOF inside a line.
                    ReadOutcome::PeerClosed
                });
            }
            budget = budget.saturating_sub(n);
            let segment = raw
                .strip_suffix(b"\r\n")
                .or_else(|| raw.strip_suffix(b"\n"))
                .unwrap_or(&raw);
            if tag.is_none() {
                let end = segment.iter().position(|&b| b == b' ').unwrap_or(0);
                tag = Some(String::from_utf8_lossy(&segment[..end]).into_owned());
            }
            if message.is_some() && segment.iter().any(|&b| b != b' ') {
                refusal.get_or_insert("unexpected data after APPEND message");
            }
            let Some((text, len, plus)) = literal_marker(segment) else {
                // The final segment. Trailing spaces are trimmed here,
                // not by the command parser, so a literal ending the
                // command keeps its payload whole.
                let mut end = segment.len();
                while end > 0 && segment[end - 1] == b' ' {
                    end -= 1;
                }
                match std::str::from_utf8(&segment[..end]) {
                    Ok(s) => command.push_str(s),
                    Err(_) => {
                        refusal.get_or_insert("command is not valid UTF-8");
                    }
                }
                break;
            };
            match std::str::from_utf8(text) {
                Ok(s) => command.push_str(s),
                Err(_) => {
                    refusal.get_or_insert("command is not valid UTF-8");
                }
            }
            let parsed = parse_command_line(&command);
            let is_append = parsed
                .as_ref()
                .is_some_and(|p| p.command.eq_ignore_ascii_case("APPEND"));
            let append_message = is_append
                && refusal.is_none()
                && message.is_none()
                && text.ends_with(b" ")
                && parsed.is_some_and(|p| parse_append(p.args).is_some());
            if plus {
                let capabilities = self.capabilities();
                match capabilities.split_ascii_whitespace().find(|token| {
                    token.eq_ignore_ascii_case("LITERAL+") || token.eq_ignore_ascii_case("LITERAL-")
                }) {
                    Some(token) if token.eq_ignore_ascii_case("LITERAL-") && len > 4096 => {
                        refusal.get_or_insert(if is_append {
                            "[TOOBIG] LITERAL- exceeds 4096 octets"
                        } else {
                            "LITERAL- exceeds 4096 octets"
                        });
                    }
                    None => {
                        refusal.get_or_insert("LITERAL+ is not advertised");
                    }
                    Some(_) if self.quirks.reject_non_sync_literals => {
                        literal_refusal = Some("non-synchronizing literal refused");
                    }
                    _ => {}
                }
            }
            if append_message && len > APPEND_LIMIT {
                return Ok(if plus {
                    ReadOutcome::Unframeable("[TOOBIG] APPEND message too large")
                } else {
                    ReadOutcome::AppendTooBig(tag.unwrap_or_default())
                });
            }
            if len > budget && !append_message {
                if plus {
                    // Its octets are already in flight and too many to
                    // skip: the stream cannot be resynced.
                    return Ok(ReadOutcome::Unframeable("[TOOBIG] literal too large"));
                }
                refusal.get_or_insert("literal too large");
            }
            if !plus {
                if let Some(reason) = refusal.or(literal_refusal) {
                    // Refused before `+`: the client sends no octets and
                    // abandons the command.
                    return Ok(ReadOutcome::Refused {
                        tag: tag.unwrap_or_default(),
                        reason,
                    });
                }
                self.write_line("+ Ready for literal data").await?;
            }
            let mut payload = vec![0u8; len];
            match self.io.read_exact(&mut payload).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(ReadOutcome::PeerClosed);
                }
                Err(e) => return Err(e),
            }
            if append_message {
                if payload.contains(&0) {
                    refusal.get_or_insert("NUL requires a binary literal");
                }
                message = Some(payload);
                continue;
            }
            budget -= len;
            match String::from_utf8(payload) {
                Ok(s) => {
                    command.push_str(&format!("{{{len}}}\r\n"));
                    command.push_str(&s);
                }
                Err(_) => {
                    refusal.get_or_insert("literal is not valid UTF-8");
                }
            }
        }
        Ok(match refusal.or(literal_refusal) {
            Some(reason) => ReadOutcome::Refused {
                tag: tag.unwrap_or_default(),
                reason,
            },
            None => ReadOutcome::Line(command, message),
        })
    }

    async fn dispatch(
        &mut self,
        line: &str,
        message: Option<&[u8]>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        let parsed = match parse_command_line(line) {
            Some(p) => p,
            None => {
                return self.write_line("* BAD malformed command line").await;
            }
        };

        let cmd_upper = parsed.command.to_ascii_uppercase();
        // For UID FETCH / UID SEARCH / etc. we record the
        // sub-command so request-log assertions can match the full
        // verb. Each dispatched line produces one row even when
        // `UID FETCH 1:*` matches many messages.
        //
        // The bare-`UID` branch (no sub-command) records as
        // `"UID"`, which conflates a malformed line with a
        // legitimate-but-empty UID command. The dispatcher BADs
        // the response in either case so the conflation is
        // invisible to the wire client; tests that need to
        // distinguish should inspect `detail.args`.
        let recorded = if cmd_upper == "UID" {
            let sub = parsed
                .args
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            if sub.is_empty() {
                "UID".to_string()
            } else {
                format!("UID {sub}")
            }
        } else {
            cmd_upper.clone()
        };
        // /test/requests is exposed unauthenticated, so for the
        // auth verbs we only record the mechanism (or an empty
        // string for LOGIN, which has no mechanism token).
        // `LOGIN <user> <pass>` and `AUTHENTICATE PLAIN <base64>`
        // would otherwise leak credentials verbatim. The `+`
        // continuation line for AUTHENTICATE is read inside
        // `cmd_authenticate` and never reaches `dispatch`, so no
        // redaction needed there.
        // APPEND logs only the mailbox and octet count.
        let append_summary;
        let logged_args: &str = if cmd_upper == "LOGIN" {
            ""
        } else if cmd_upper == "AUTHENTICATE" {
            parsed.args.split_whitespace().next().unwrap_or("")
        } else if cmd_upper == "APPEND" {
            append_summary = message
                .zip(parse_append(parsed.args))
                .map_or_else(String::new, |(bytes, req)| {
                    format!("{:?} {} octets", req.mailbox, bytes.len())
                });
            &append_summary
        } else {
            parsed.args
        };
        // For `UID FETCH`, surface the parsed FETCH item list and a
        // `body` flag: `true` when any item asks for message bytes
        // (`BODY[...]`, `BODY.PEEK[...]`, `RFC822*`, part fetches),
        // `false` for metadata-only fetches (FLAGS, UID, MODSEQ,
        // INTERNALDATE, BODYSTRUCTURE, RFC822.SIZE). Lets a script
        // assert "no body refetch" while still permitting a flag-only
        // reconciliation pass. See `docs/request-log.md`.
        //
        // One `json!` value and one log-mutex acquire per command LINE
        // (never per matched message) is the accepted cost of the log
        // storing `serde_json::Value` details: it is bounded by the
        // command rate, which every command's own socket round trip
        // already bounds, so a bespoke detail type is not warranted.
        let mut detail = serde_json::json!({ "tag": parsed.tag, "args": logged_args });
        if recorded == "UID FETCH" {
            // At this layer `parsed.command == "UID"` and `parsed.args
            // == "FETCH <set> <attrs> [<modifiers>]"`. Drop the FETCH
            // sub-verb and the sequence-set, then strip any trailing
            // modifier list before parsing the attribute set.
            // The tail stays verbatim: a header name in it can be a literal.
            let attr_tail = split_after_set(parsed.args)
                .and_then(|(_, rest)| split_after_set(rest))
                .map_or("", |(_, tail)| tail);
            let (attrs_str, _modifiers) = split_attrs_and_modifiers(attr_tail);
            let attrs = parse_fetch_attrs(attrs_str).unwrap_or_default();
            let body = attrs.iter().any(|a| matches!(a, FetchAttr::Body { .. }));
            let attr_names: Vec<String> = attrs.iter().map(fetch_attr_name).collect();
            detail["attrs"] = serde_json::json!(attr_names);
            detail["body"] = serde_json::json!(body);
        }
        self.request_log
            .record_with_conn("imap", recorded, detail, Some(self.connection_id));
        // A replacement SELECT starts with CLOSED. CLOSE and LOGOUT
        // discard the selection. IDLE syncs after its continuation, UID
        // commands under their own guard, and extension enablers after
        // negotiation. Never expunge during plain FETCH / STORE / SEARCH
        // (RFC 3501 7.4.1), even though these verbs currently get BAD.
        if self.selection.is_some()
            && !matches!(
                cmd_upper.as_str(),
                "SELECT"
                    | "EXAMINE"
                    | "CLOSE"
                    | "LOGOUT"
                    | "IDLE"
                    | "UID"
                    | "ENABLE"
                    | "STATUS"
                    | "APPEND"
                    | "FETCH"
                    | "STORE"
                    | "SEARCH"
            )
        {
            self.catch_up(UpdatePoint::Poll).await?;
            if self.state == State::Logout {
                return Ok(());
            }
        }
        match cmd_upper.as_str() {
            "CAPABILITY" => self.cmd_capability(parsed.tag).await,
            "STARTTLS" => self.cmd_starttls(parsed.tag, parsed.args, shutdown).await,
            "NOOP" => self.cmd_noop(parsed.tag).await,
            "LOGOUT" => self.cmd_logout(parsed.tag).await,
            "LOGIN" => self.cmd_login(parsed.tag, parsed.args).await,
            "AUTHENTICATE" => self.cmd_authenticate(parsed.tag, parsed.args).await,
            "ENABLE" => self.cmd_enable(parsed.tag, parsed.args).await,
            "NAMESPACE" => self.cmd_namespace(parsed.tag).await,
            "MYRIGHTS" => self.cmd_myrights(parsed.tag, parsed.args).await,
            "GETACL" => self.cmd_getacl(parsed.tag, parsed.args).await,
            "LIST" => self.cmd_list(parsed.tag, parsed.args).await,
            "CREATE" => self.cmd_create(parsed.tag, parsed.args).await,
            "RENAME" => self.cmd_rename(parsed.tag, parsed.args).await,
            "DELETE" => self.cmd_delete(parsed.tag, parsed.args).await,
            "STATUS" => self.cmd_status(parsed.tag, parsed.args).await,
            "SELECT" => self.cmd_select(parsed.tag, parsed.args, true).await,
            "EXAMINE" => self.cmd_select(parsed.tag, parsed.args, false).await,
            "UID" => self.cmd_uid(parsed.tag, parsed.args).await,
            "IDLE" => self.cmd_idle(parsed.tag, shutdown).await,
            "CLOSE" => self.cmd_close(parsed.tag, parsed.args).await,
            "APPEND" => self.cmd_append(parsed.tag, parsed.args, message).await,
            other => {
                self.write_line(&format!("{} BAD {other} not implemented in v0", parsed.tag))
                    .await
            }
        }
    }

    // ── Commands ────────────────────────────────────────────────────

    /// `STARTTLS` is on offer only before authentication, on a
    /// plaintext connection, in a process that has a TLS acceptor
    /// (RFC 3501 6.2.1). The post-auth `[CAPABILITY ...]` resp-texts
    /// on LOGIN / AUTHENTICATE never carry it.
    fn offers_starttls(&self) -> bool {
        self.tls.is_some() && !self.tls_active && self.state == State::NotAuthenticated
    }

    fn capability_override(&self) -> Option<String> {
        let fixture = self.fix_read();
        let capabilities = if self.is_authenticated() {
            &fixture.imap.authenticated_capabilities
        } else {
            &fixture.imap.capabilities
        };
        capabilities.as_ref().map(|tokens| tokens.join(" "))
    }

    fn capabilities(&self) -> std::borrow::Cow<'static, str> {
        self.capability_override().map_or(
            std::borrow::Cow::Borrowed(CAPABILITIES),
            std::borrow::Cow::Owned,
        )
    }

    async fn cmd_capability(&mut self, tag: &str) -> std::io::Result<()> {
        let line = match self.capability_override() {
            Some(capabilities) => format!("* CAPABILITY {capabilities}"),
            None if self.offers_starttls() => format!("* CAPABILITY {CAPABILITIES} STARTTLS"),
            None => format!("* CAPABILITY {CAPABILITIES}"),
        };
        self.write_line(&line).await?;
        self.write_line(&format!("{tag} OK CAPABILITY completed"))
            .await
    }

    /// RFC 3501 6.2.1 / RFC 2595. Refused with `BAD` when not on offer
    /// (no acceptor, already encrypted, or already authenticated). A
    /// client that pipelined bytes after the `STARTTLS` line has them
    /// sitting in our read buffer, where they would be read as if they
    /// had arrived over TLS (the plaintext command-injection attack);
    /// the connection is closed instead. On success the plaintext
    /// stream is handed to the acceptor and every later byte, in both
    /// directions, is TLS. Session state is otherwise unchanged: the
    /// client is still Not Authenticated and re-issues CAPABILITY.
    async fn cmd_starttls(
        &mut self,
        tag: &str,
        args: &str,
        shutdown: &mut watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        if !args.trim().is_empty() {
            return self
                .write_line(&format!("{tag} BAD STARTTLS takes no arguments"))
                .await;
        }
        let acceptor = match &self.tls {
            Some(a) if self.offers_starttls() => Arc::clone(a),
            _ => {
                let why = if self.tls.is_none() {
                    "STARTTLS not supported"
                } else if self.tls_active {
                    "TLS already active"
                } else {
                    "STARTTLS only before authentication"
                };
                return self.write_line(&format!("{tag} BAD {why}")).await;
            }
        };
        if !self.io.buffer().is_empty() {
            let _ = self.write_line("* BYE data pipelined after STARTTLS").await;
            self.state = State::Logout;
            return Ok(());
        }
        self.write_line(&format!("{tag} OK Begin TLS negotiation now"))
            .await?;
        // Swap a throwaway stream in so the real one can be moved into
        // the handshake; it is replaced (or the connection ends) below.
        let placeholder: Box<dyn crate::tls::Stream> =
            Box::new(tokio::io::join(tokio::io::empty(), tokio::io::sink()));
        let plain = std::mem::replace(&mut self.io, BufReader::new(placeholder)).into_inner();
        match handshake(&acceptor, plain, shutdown).await? {
            Some(tls) => {
                self.io = BufReader::new(tls);
                self.tls_active = true;
            }
            None => self.state = State::Logout,
        }
        Ok(())
    }

    async fn cmd_noop(&mut self, tag: &str) -> std::io::Result<()> {
        self.write_line(&format!("{tag} OK NOOP completed")).await
    }

    async fn cmd_logout(&mut self, tag: &str) -> std::io::Result<()> {
        self.write_line("* BYE saehrimnir signing off").await?;
        self.write_line(&format!("{tag} OK LOGOUT completed"))
            .await?;
        self.state = State::Logout;
        if self.tls_active {
            self.io.get_mut().shutdown().await?;
        }
        Ok(())
    }

    async fn cmd_login(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if self.state != State::NotAuthenticated {
            return self
                .write_line(&format!("{tag} BAD LOGIN only valid pre-auth"))
                .await;
        }
        let Some((user, pass)) = parse_login_args(args, self.quirks.lenient_login) else {
            return self
                .write_line(&format!("{tag} BAD LOGIN expects username and password"))
                .await;
        };
        if is_reject_password(&pass) {
            return self
                .write_line(&format!(
                    "{tag} NO [AUTHENTICATIONFAILED] LOGIN failed: invalid credentials"
                ))
                .await;
        }
        if let Some(id) = self.account_id_for_username(&user) {
            self.account_id = id;
        }
        self.state = State::Authenticated;
        self.write_line(&format!(
            "{tag} OK [CAPABILITY {}] LOGIN completed",
            self.capabilities()
        ))
        .await
    }

    /// Look up the account a SASL identity binds the connection to.
    /// `identity` is typically email-shaped (`alice@example.com`);
    /// case-insensitive match against `account.name`. None when no
    /// account matches; the caller leaves `self.account_id` at its
    /// current value (primary by default).
    fn account_id_for_username(&self, identity: &str) -> Option<String> {
        let fixture = self.fix_read();
        let trimmed = identity.trim();
        fixture
            .accounts
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(trimmed))
            .map(|a| a.id.clone())
    }

    /// Resolve a bearer token (XOAUTH2 / OAUTHBEARER) to the account
    /// it authorizes. None for an unknown token, or one minted for an
    /// account the fixture does not declare (the same rule the HTTP
    /// listeners apply, `oauth::declared_account_for_token`), so the
    /// caller falls through to the `user=` field.
    fn account_id_for_bearer(&self, token: &str) -> Option<String> {
        let fixture = self.fix_read();
        crate::oauth::declared_account_for_token(&fixture, &self.token_store, token)
    }

    async fn cmd_authenticate(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if self.state != State::NotAuthenticated {
            return self
                .write_line(&format!("{tag} BAD AUTHENTICATE only valid pre-auth"))
                .await;
        }
        let mut parts = args.splitn(2, ' ');
        let mech = parts.next().unwrap_or("").to_ascii_uppercase();
        let initial_response = parts.next().map(|s| s.trim_start_matches(' ').to_string());
        match mech.as_str() {
            "LOGIN" => self.authenticate_login(tag, initial_response).await,
            "PLAIN" | "XOAUTH2" | "OAUTHBEARER" => {
                // SASL-IR: if the client sent the response on the same
                // line, no continuation needed. Otherwise prompt with
                // `+\r\n` and read one continuation line.
                let response_b64 = match initial_response {
                    Some(s) => s,
                    None => match self.sasl_continuation(tag, "+").await? {
                        Some(cont) => cont,
                        None => return Ok(()),
                    },
                };
                if mech == "PLAIN" {
                    let Some((user, pass)) =
                        parse_plain_response(&response_b64, self.quirks.lenient_plain)
                    else {
                        return self
                            .write_line(&format!("{tag} BAD AUTHENTICATE PLAIN invalid response"))
                            .await;
                    };
                    if is_reject_password(&pass) {
                        return self
                            .write_line(&format!(
                                "{tag} NO [AUTHENTICATIONFAILED] {mech} failed: invalid credentials"
                            ))
                            .await;
                    }
                    if let Some(id) = self.account_id_for_username(&user) {
                        self.account_id = id;
                    }
                } else if let Some(decoded) = sasl_decode_b64(&response_b64) {
                    // Resolved once, at AUTH: the binding is the session's
                    // identity, not a live token check. A later
                    // `POST /test/fixture/reset` or token invalidation
                    // leaves it bound, by design - IMAP never enforces
                    // credentials and the account survives the rewind.
                    if let Some(token) = sasl_extract_bearer(&decoded)
                        && let Some(id) = self.account_id_for_bearer(&token)
                    {
                        self.account_id = id;
                    } else if let Some(user) = sasl_extract_username(mech.as_str(), &decoded)
                        && let Some(id) = self.account_id_for_username(&user)
                    {
                        self.account_id = id;
                    }
                }
                self.state = State::Authenticated;
                self.write_line(&format!(
                    "{tag} OK [CAPABILITY {}] {mech} authentication accepted",
                    self.capabilities()
                ))
                .await
            }
            "" => {
                self.write_line(&format!("{tag} BAD AUTHENTICATE missing mechanism"))
                    .await
            }
            other => {
                self.write_line(&format!("{tag} NO unsupported SASL mechanism {other:?}"))
                    .await
            }
        }
    }

    /// Send a SASL continuation `prompt` and read the response.
    /// `Ok(None)` means the exchange is over and nothing more may be
    /// written for this tag. The peer closed, cancelled with `*` or
    /// sent an invalid line (already answered `BAD` here).
    async fn sasl_continuation(
        &mut self,
        tag: &str,
        prompt: &str,
    ) -> std::io::Result<Option<String>> {
        self.write_line(prompt).await?;
        let mut line = Vec::new();
        self.io.read_until(b'\n', &mut line).await?;
        if !line.ends_with(b"\n") {
            return Ok(None); // peer closed mid-handshake
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            self.write_line(&format!("{tag} BAD AUTHENTICATE response is not base64"))
                .await?;
            return Ok(None);
        };
        let cont = strip_crlf(text);
        if cont.trim() == "*" {
            self.write_line(&format!("{tag} BAD AUTHENTICATE aborted"))
                .await?;
            return Ok(None);
        }
        Ok(Some(cont.to_string()))
    }

    /// `AUTHENTICATE LOGIN`: the de facto two-step mechanism
    /// (draft-murchison-sasl-login). The server prompts `Username:` then
    /// `Password:` (each base64), and the client answers each with a
    /// base64 line. Under SASL-IR the username may ride the command line,
    /// in which case only the password is prompted for. The username binds
    /// the account like `LOGIN`; the password is accepted unless it is the
    /// reserved rejection sentinel.
    async fn authenticate_login(
        &mut self,
        tag: &str,
        initial_response: Option<String>,
    ) -> std::io::Result<()> {
        // base64("Username:") and base64("Password:").
        const USERNAME_PROMPT: &str = "+ VXNlcm5hbWU6";
        const PASSWORD_PROMPT: &str = "+ UGFzc3dvcmQ6";
        let user_b64 = match initial_response {
            Some(s) => s,
            None => match self.sasl_continuation(tag, USERNAME_PROMPT).await? {
                Some(cont) => cont,
                None => return Ok(()),
            },
        };
        let Some(pass_b64) = self.sasl_continuation(tag, PASSWORD_PROMPT).await? else {
            return Ok(());
        };
        let (Some(user), Some(pass)) = (sasl_decode_b64(&user_b64), sasl_decode_b64(&pass_b64))
        else {
            return self
                .write_line(&format!(
                    "{tag} BAD AUTHENTICATE LOGIN response is not base64"
                ))
                .await;
        };
        if is_reject_password(&String::from_utf8_lossy(&pass)) {
            return self
                .write_line(&format!(
                    "{tag} NO [AUTHENTICATIONFAILED] LOGIN failed: invalid credentials"
                ))
                .await;
        }
        if let Some(user) = sasl_extract_username("LOGIN", &user)
            && let Some(id) = self.account_id_for_username(&user)
        {
            self.account_id = id;
        }
        self.state = State::Authenticated;
        self.write_line(&format!(
            "{tag} OK [CAPABILITY {}] LOGIN authentication accepted",
            self.capabilities()
        ))
        .await
    }

    async fn cmd_enable(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if self.state == State::NotAuthenticated {
            return self
                .write_line(&format!("{tag} BAD ENABLE requires authentication"))
                .await;
        }
        // ENABLED lists the extensions enabled by this command (RFC 5161).
        let mut enabled = Vec::new();
        for ext in args.split_whitespace() {
            if ext.eq_ignore_ascii_case("QRESYNC") {
                enabled.push("QRESYNC");
                // Latch QRESYNC so the expunge-report shape on a later
                // UID MOVE / UID EXPUNGE switches to `* VANISHED`.
                self.qresync_enabled = true;
                // RFC 7162 3.2.3: enabling QRESYNC implies CONDSTORE.
                self.condstore_enabled = true;
            } else if ext.eq_ignore_ascii_case("CONDSTORE") {
                enabled.push("CONDSTORE");
                self.condstore_enabled = true;
            }
        }
        if !enabled.is_empty() {
            self.write_line(&format!("* ENABLED {}", enabled.join(" ")))
                .await?;
        }
        self.catch_up(UpdatePoint::Poll).await?;
        if self.state == State::Logout {
            return Ok(());
        }
        self.write_line(&format!("{tag} OK ENABLE completed")).await
    }

    async fn cmd_list(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD LIST requires authentication"))
                .await;
        }
        let config = self.fix_read().imap.clone();
        let special_use =
            config.list_special_use && args.to_ascii_uppercase().ends_with(" RETURN (SPECIAL-USE)");
        let args = if special_use {
            &args[..args.len() - " RETURN (SPECIAL-USE)".len()]
        } else {
            args
        };
        let (mut reference, pattern) = match parse_two_mailbox_operands(args) {
            Some(p) => p,
            None => {
                return self
                    .write_line(&format!("{tag} BAD LIST expects \"reference\" \"pattern\""))
                    .await;
            }
        };
        // The reserved namespace prefix overrides the reference. Otherwise
        // the reference names a hierarchy level and is matched literally.
        if shared_namespace_path(&pattern).is_some() {
            reference.clear();
        } else if !reference.is_empty() && !reference.ends_with('/') {
            reference.push('/');
        }
        let shared = shared_namespace_path(if reference.is_empty() {
            &pattern
        } else {
            &reference
        })
        .is_some();

        if pattern.is_empty() {
            let root = if shared && self.fix_read().imap_advertises_other_namespace() {
                SHARED_NAMESPACE_PREFIX
            } else {
                ""
            };
            self.write_line(&format!(
                "* LIST (\\Noselect) \"/\" {}",
                quote_mailbox(root)
            ))
            .await?;
            return self.write_line(&format!("{tag} OK LIST completed")).await;
        }
        let pattern = if reference.is_empty() {
            pattern.as_str()
        } else {
            pattern.strip_prefix('/').unwrap_or(&pattern)
        };
        let matches = |path: &str| {
            strip_list_prefix(path, &reference).is_some_and(|name| pattern_matches(pattern, name))
        };
        let entries: Vec<_> = {
            let fixture = self.fix_read();
            // Only an explicitly named #user/ namespace can reach shared
            // paths. Filter by the lookup right before deriving any names.
            if shared {
                list_shared_mailboxes(&fixture, &self.account_id)
                    .into_iter()
                    .filter(|s| holds(&s.rights, "l"))
                    .map(|s| (s.path, s.attributes))
                    .collect()
            } else {
                list_mailboxes(&fixture, &self.account_id)
                    .into_iter()
                    .map(|e| (e.path, e.attributes))
                    .collect()
            }
        };

        // A trailing % also lists matching hierarchy levels. Infer them
        // from visible descendants, and let a real LIST entry take priority.
        let mut parents = BTreeMap::new();
        if pattern.ends_with('%') {
            let names: HashSet<_> = entries
                .iter()
                .map(|(path, _)| path.to_ascii_lowercase())
                .collect();
            for (path, _) in &entries {
                for (delimiter, _) in path.match_indices('/') {
                    let parent = &path[..delimiter];
                    if matches(parent) {
                        let key = parent.to_ascii_lowercase();
                        if !names.contains(&key) {
                            parents.entry(key).or_insert(parent);
                        }
                    }
                }
            }
        }
        let mailboxes = entries
            .iter()
            .filter(|(path, _)| matches(path))
            .map(|(path, attrs)| {
                let mut attrs = attrs.clone();
                attrs.retain(|attr| {
                    !config
                        .list_suppress_flags
                        .iter()
                        .any(|flag| flag.eq_ignore_ascii_case(attr))
                });
                if config.list_unmarked_subtrees.iter().any(|root| {
                    path.strip_prefix(root)
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                }) {
                    attrs.push("\\UnMarked".into());
                }
                if config.list_children && !special_use {
                    let prefix = format!("{path}/");
                    let children = entries.iter().any(|(name, _)| name.starts_with(&prefix));
                    attrs.insert(
                        0,
                        if children {
                            "\\HasChildren"
                        } else {
                            "\\HasNoChildren"
                        }
                        .into(),
                    );
                }
                (path.as_str(), attrs.join(" "))
            });
        let parents = parents
            .into_values()
            .map(|path| (path, "\\Noselect".to_string()));
        for (path, attrs) in mailboxes.chain(parents) {
            self.write_line(&format!("* LIST ({attrs}) \"/\" {}", quote_mailbox(path)))
                .await?;
        }
        self.write_line(&format!("{tag} OK LIST completed")).await
    }

    /// `NAMESPACE` (RFC 2342). Advertises the personal namespace
    /// (empty prefix, `/` delimiter), the other-users namespace
    /// (`#user/` prefix) that surfaces shared folders, and a NIL
    /// shared namespace. Bifrost uses the returned other-users prefix
    /// to list shared folders.
    ///
    /// The other-users namespace is advertised only when the fixture
    /// can ever share a mailbox (`imap_advertises_other_namespace`:
    /// static ACLs, scripted `acl_grant`s, or a non-personal account).
    /// A personal-only fixture answers personal-namespace-only, so
    /// clients see the common personal-server shape and never learn a
    /// `#user/` root that could not possibly grow folders.
    async fn cmd_namespace(&mut self, tag: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD NAMESPACE requires authentication"))
                .await;
        }
        let advertises_other = self
            .fixture
            .read()
            .expect("fixture lock poisoned")
            .imap_advertises_other_namespace();
        let line = if advertises_other {
            format!("* NAMESPACE ((\"\" \"/\")) ((\"{SHARED_NAMESPACE_PREFIX}\" \"/\")) NIL")
        } else {
            "* NAMESPACE ((\"\" \"/\")) NIL NIL".to_string()
        };
        self.write_line(&line).await?;
        self.write_line(&format!("{tag} OK NAMESPACE completed"))
            .await
    }

    /// `MYRIGHTS <mailbox>` (RFC 4314). Reports the rights the
    /// authenticated account holds on the named mailbox - full
    /// [`OWNER_RIGHTS`] for a personal mailbox it owns, or the granted
    /// rights for a `#user/<owner>/...` shared folder. `NO` when the
    /// mailbox doesn't resolve or the account holds no rights on it.
    async fn cmd_myrights(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD MYRIGHTS requires authentication"))
                .await;
        }
        let Some(name) = parse_mailbox_operand(args) else {
            return self
                .write_line(&format!("{tag} BAD MYRIGHTS expects \"mailbox\""))
                .await;
        };
        let Some(resolved) = self.resolve_mailbox(&name) else {
            return self
                .write_line(&format!(
                    "{tag} NO MYRIGHTS unknown or inaccessible mailbox"
                ))
                .await;
        };
        self.write_line(&format!(
            "* MYRIGHTS {} {}",
            quote_mailbox(&resolved.path),
            resolved.rights
        ))
        .await?;
        self.write_line(&format!("{tag} OK MYRIGHTS completed"))
            .await
    }

    /// `GETACL <mailbox>` (RFC 4314). Lists every identifier and its
    /// rights on the mailbox: the owning account (always
    /// [`OWNER_RIGHTS`]) plus each declared `[[acl]]` grant.
    ///
    /// Reading an ACL needs the administer right `a` (RFC 4314 section
    /// 4), so an owner always may and a grantee only when its grant
    /// carries `a`. A grantee without `l` gets the same bare NO as an
    /// unknown name: RFC 4314 section 6 forbids GETACL revealing a
    /// mailbox the caller cannot LIST. One with `l` but not `a` already
    /// sees the mailbox, so it is told why (`NO [NOPERM]`). Rights are
    /// read live, in the same guard as the ACL itself.
    async fn cmd_getacl(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD GETACL requires authentication"))
                .await;
        }
        let Some(name) = parse_mailbox_operand(args) else {
            return self
                .write_line(&format!("{tag} BAD GETACL expects \"mailbox\""))
                .await;
        };
        // Owner identifier first (full rights), then each grant in
        // declared order. Read from owned data so the guard drops
        // before the write.
        let listing: Result<(String, Vec<(String, String)>), String> = (|| {
            let fix = self.fix_read();
            let resolved = resolve_mailbox_in(&fix, &self.account_id, &name)
                .filter(|r| holds(&r.rights, "l"))
                .ok_or_else(|| "NO GETACL unknown or inaccessible mailbox".to_string())?;
            if !holds(&resolved.rights, "a") {
                return Err(format!(
                    "NO [NOPERM] GETACL requires the administer right (requires \"a\", holds {:?})",
                    resolved.rights
                ));
            }
            let owner_name = fix
                .account(&resolved.account_id)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| resolved.account_id.clone());
            let mut pairs = vec![(owner_name, OWNER_RIGHTS.to_string())];
            for g in fix.acls_for_mailbox(&resolved.fixture_id) {
                let ident = fix
                    .account(&g.identifier)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| g.identifier.clone());
                pairs.push((ident, g.rights.clone()));
            }
            Ok((resolved.path, pairs))
        })();
        let (path, pairs) = match listing {
            Ok(l) => l,
            Err(tail) => return self.write_line(&format!("{tag} {tail}")).await,
        };
        let rendered: String = pairs
            .iter()
            .map(|(id, rights)| format!("{} {rights}", imap_astring(id)))
            .collect::<Vec<_>>()
            .join(" ");
        self.write_line(&format!("* ACL {} {rendered}", quote_mailbox(&path)))
            .await?;
        self.write_line(&format!("{tag} OK GETACL completed")).await
    }

    /// The account whose messages the currently selected mailbox
    /// belongs to: the shared folder's owner when one is selected,
    /// otherwise the connection's own account. Every selected-mailbox
    /// read scopes through this.
    fn effective_account(&self) -> &str {
        self.selection
            .as_ref()
            .map_or(&self.account_id, |s| s.owner.as_str())
    }

    /// Fixture id of the selected mailbox. Only called from handlers
    /// that already required the Selected state.
    fn selected_id(&self) -> String {
        self.selection
            .as_ref()
            .map(|s| s.mailbox_id.clone())
            .expect("Selected state requires selected mailbox")
    }

    /// Snapshot all external changes before resolving UIDs or mutating.
    /// Under this same guard the command can then use live positions.
    /// Send the snapshot even on a rights refusal or a failed target.
    /// None means the tagged refusal or BYE has already been sent.
    async fn uid_write<T>(
        &mut self,
        tag: &str,
        write: impl FnOnce(&Self, &mut Fixture) -> Result<T, String>,
    ) -> std::io::Result<Option<(T, u64)>> {
        let snapshot = {
            let mut fix = self.fixture.write().expect("fixture lock poisoned");
            (!self.selection_is_stale(&fix)).then(|| {
                let updates = self.pending_updates(&fix, UpdatePoint::Flush);
                let outcome = write(self, &mut fix);
                let modseq = fix.imap_highestmodseq(self.effective_account());
                (updates, outcome, modseq)
            })
        };
        let Some((updates, outcome, modseq)) = snapshot else {
            self.bye_stale_selection().await?;
            return Ok(None);
        };
        self.emit_updates(updates).await?;
        match outcome {
            Ok(result) => {
                // STORE (even .SILENT) and COPY must not echo our own
                // changes on the next poll. MOVE and EXPUNGE also remove
                // their reported UIDs from the map before completing.
                let sel = self
                    .selection
                    .as_mut()
                    .expect("UID command requires SELECT");
                sel.view.modseq = modseq;
                Ok(Some((result, modseq)))
            }
            Err(tail) => {
                self.write_line(&format!("{tag} {tail}")).await?;
                Ok(None)
            }
        }
    }

    fn note_removed(&mut self, removed: &[u32]) {
        if !removed.is_empty() {
            let sel = self
                .selection
                .as_mut()
                .expect("UID command requires SELECT");
            let gone: HashSet<_> = removed.iter().copied().collect();
            sel.view.uids.retain(|uid| !gone.contains(uid));
        }
    }

    /// The rights the authenticated account holds on the selected
    /// mailbox right now: read LIVE from the fixture, never from a
    /// SELECT-time snapshot, so a change-script `acl_grant` /
    /// `acl_revoke` moves every gate without a reselect. A personal
    /// selection holds [`OWNER_RIGHTS`]; a revoked grant holds nothing.
    fn live_selection_rights(&self, fix: &Fixture) -> String {
        self.selection
            .as_ref()
            .and_then(|s| fix.rights_for(&s.mailbox_id, &self.account_id))
            .unwrap_or_default()
    }

    /// The one write gate on the selected mailbox, for every command
    /// that mutates it (UID STORE, UID EXPUNGE, CLOSE, the source side of UID
    /// MOVE; UID COPY writes only its target and never comes here).
    /// Takes the caller's WRITE guard, so the rights it checks are the
    /// rights the mutation then runs under - no revoke can land between
    /// the two. Returns the tagged-response tail to refuse with.
    ///
    /// Order: an EXAMINE selection refuses every write whatever the
    /// rights (RFC 3501 6.3.2 - `READ-ONLY` names the selection's state,
    /// not a missing right); then the live rights must hold `needed`
    /// (`e` for EXPUNGE, `te` for MOVE; STORE passes `""` and filters per
    /// flag itself, see [`flag_right`]).
    fn selection_write_refusal(&self, fix: &Fixture, verb: &str, needed: &str) -> Option<String> {
        if self.selection.as_ref().is_some_and(|s| s.examined) {
            return Some(format!(
                "NO [READ-ONLY] {verb} not permitted on a read-only (EXAMINE) selection"
            ));
        }
        let held = self.live_selection_rights(fix);
        (!holds(&held, needed)).then(|| {
            format!(
                "NO [NOPERM] {verb} not permitted on the selected folder (requires {needed:?}, holds {held:?})"
            )
        })
    }

    /// Announce, untagged, whatever the live rights on the selection now
    /// let the client do that differs from what it was last told:
    /// `PERMANENTFLAGS` first, then `READ-WRITE` / `READ-ONLY`. RFC 4314
    /// section 4 asks a server that checks rights per command to do this
    /// when they change. Runs before each command and on IDLE entry and
    /// wakes. Read access is latched for the open selection (RFC 4314
    /// does not require `r` to be rechecked after SELECT), so a full
    /// revoke announces `PERMANENTFLAGS ()` + `READ-ONLY` while FETCH
    /// keeps serving.
    async fn refresh_selection_status(&mut self) -> std::io::Result<()> {
        let Some(examined) = self.selection.as_ref().map(|s| s.examined) else {
            return Ok(());
        };
        let live = {
            let fix = self.fix_read();
            selection_status(&self.live_selection_rights(&fix), examined)
        };
        let Some(announced) = self.selection.as_ref().map(|s| s.announced.clone()) else {
            return Ok(());
        };
        if live.permanent_flags != announced.permanent_flags {
            self.write_line(&format!(
                "* OK [PERMANENTFLAGS ({})] permanent flags changed",
                live.permanent_flags
            ))
            .await?;
        }
        if live.read_write != announced.read_write {
            let code = if live.read_write {
                "READ-WRITE"
            } else {
                "READ-ONLY"
            };
            self.write_line(&format!("* OK [{code}] access changed"))
                .await?;
        }
        if let Some(sel) = self.selection.as_mut() {
            sel.announced = live;
        }
        Ok(())
    }

    /// Resolve a mailbox name - personal or `#user/...` shared - for
    /// the authenticated account. See [`resolve_mailbox_in`].
    fn resolve_mailbox(&self, name: &str) -> Option<ResolvedMailbox> {
        resolve_mailbox_in(&self.fix_read(), &self.account_id, name)
    }

    async fn cmd_status(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD STATUS requires authentication"))
                .await;
        }
        let parsed = match parse_status_args(args, self.quirks.partial_status) {
            Some(p) => p,
            None => {
                return self
                    .write_line(&format!("{tag} BAD STATUS expects \"name\" (item ...)"))
                    .await;
            }
        };
        // Name resolution, the read-right check and every reported value
        // come from ONE guard, so a change step (a UID-space reset in
        // particular) cannot pair one incarnation's UIDNEXT with
        // another's UIDVALIDITY. The name resolves exactly as SELECT
        // resolves it, personal or `#user/<owner>/...`, and a shared
        // mailbox reports its OWNER's counts and modseq.
        if parsed.items.contains(&StatusItem::HighestModSeq) {
            self.condstore_enabled = true;
        }
        let snapshot = {
            let fix = self.fix_read();
            (!self.selection_is_stale(&fix)).then(|| {
                let updates = self.pending_updates(&fix, UpdatePoint::Poll);
                let status =
                    open_for_read(&fix, &self.account_id, &parsed.name, "STATUS").map(|resolved| {
                        let counts =
                            mailbox_counts(&fix, &resolved.account_id, &resolved.fixture_id);
                        let uidvalidity = fix.imap_uidvalidity(&resolved.fixture_id);
                        let hms = fix.imap_highestmodseq(&resolved.account_id);
                        (resolved, counts, uidvalidity, hms)
                    });
                (updates, status)
            })
        };
        let Some((updates, snapshot)) = snapshot else {
            return self.bye_stale_selection().await;
        };
        self.emit_updates(updates).await?;
        let (entry, counts, uidvalidity, hms) = match snapshot {
            Ok(s) => s,
            Err(tail) => return self.write_line(&format!("{tag} {tail}")).await,
        };
        let mut items = Vec::with_capacity(parsed.items.len());
        for item in &parsed.items {
            let pair = match item {
                StatusItem::Messages => format!("MESSAGES {}", counts.exists),
                StatusItem::Unseen => format!("UNSEEN {}", counts.unseen),
                StatusItem::Recent => "RECENT 0".to_string(),
                StatusItem::UidNext => format!("UIDNEXT {}", counts.uidnext),
                StatusItem::UidValidity if self.quirks.omit_status_uidvalidity => continue,
                StatusItem::UidValidity => format!("UIDVALIDITY {uidvalidity}"),
                StatusItem::HighestModSeq => format!("HIGHESTMODSEQ {hms}"),
            };
            items.push(pair);
        }
        self.write_line(&format!(
            "* STATUS {} ({})",
            quote_mailbox(&entry.path),
            items.join(" ")
        ))
        .await?;
        self.write_line(&format!("{tag} OK STATUS completed")).await
    }

    /// Whether the selected mailbox no longer is the incarnation this
    /// session's SELECT announced: it is gone, its UIDVALIDITY moved (a
    /// change-script UID-space reset), or a `/test/fixture/reset` rewind
    /// happened since - with or without moving the UIDVALIDITY, since a
    /// rewind to the same value can still bring back a UID this session
    /// saw expunged.
    /// Takes the caller's guard so a UID-resolving command checks the
    /// epoch under the SAME guard it resolves UIDs with; a separate read
    /// would let a reset land in between and the command act on
    /// renumbered UIDs. `false` when nothing is selected.
    fn selection_is_stale(&self, fix: &Fixture) -> bool {
        let Some(sel) = self.selection.as_ref() else {
            return false;
        };
        let id = sel.mailbox_id.as_str();
        fix.reset_epoch != sel.epoch.reset_epoch
            || !fix.mailboxes.iter().any(|m| m.id == id)
            || fix.imap_uidvalidity(id) != sel.epoch.uidvalidity
    }

    /// End a session whose selection went stale (see
    /// [`Self::selection_is_stale`]). A later selection after a UID-space
    /// reset reports the new UIDVALIDITY.
    async fn bye_stale_selection(&mut self) -> std::io::Result<()> {
        self.state = State::Logout;
        self.write_line("* BYE selected mailbox changed incarnation")
            .await
    }

    fn is_authenticated(&self) -> bool {
        matches!(self.state, State::Authenticated | State::Selected)
    }

    async fn cmd_select(&mut self, tag: &str, args: &str, read_write: bool) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD SELECT requires authentication"))
                .await;
        }
        // Per RFC 3501 6.3.1 any SELECT / EXAMINE closes the current
        // selection first; a failed one - malformed arguments included -
        // leaves the connection with none.
        self.state = State::Authenticated;
        // RFC 7162 3.2.11: a server advertising CONDSTORE / QRESYNC tells
        // the client when a SELECT / EXAMINE implicitly closes the previous
        // mailbox, whether or not the new one then opens, so untagged data
        // before it is not read as the new mailbox's.
        if self.selection.take().is_some() {
            self.write_line("* OK [CLOSED] previous mailbox closed")
                .await?;
        }
        // RFC 7162 select-parameters ride after the mailbox name: a
        // CONDSTORE client sends `SELECT INBOX (CONDSTORE)`, and a
        // QRESYNC-capable client may send `SELECT INBOX (QRESYNC
        // (<uidvalidity> <modseq> [<known-uids>]))`. A name-only parse
        // would reject the trailing paren group and reply BAD.
        let select = match parse_select_args(args) {
            Some(s) => s,
            None => {
                return self
                    .write_line(&format!("{tag} BAD SELECT expects \"name\" [(modifiers)]"))
                    .await;
            }
        };
        // RFC 7162 3.2.3: the QRESYNC select-parameter is a protocol
        // error unless this connection ENABLEd QRESYNC, and it does not
        // enable it implicitly.
        if select.qresync.is_some() && !self.qresync_enabled {
            return self
                .write_line(&format!(
                    "{tag} BAD QRESYNC parameter requires ENABLE QRESYNC"
                ))
                .await;
        }
        let name = select.name.clone();
        let verb = if read_write { "SELECT" } else { "EXAMINE" };
        let examined = !read_write;

        // Resolution, the read-right check and everything the response
        // reports are read under ONE guard: a change step landing between
        // two reads (a UID-space reset in particular) would otherwise pair
        // one incarnation's UIDVALIDITY with another's UIDNEXT / VANISHED
        // set, or open a mailbox whose grant was just revoked. The
        // projections own their data, so the guard drops before the
        // first write.
        let snapshot = {
            let fix = self.fix_read();
            match open_for_read(&fix, &self.account_id, &name, verb) {
                Err(tail) => Err(tail),
                Ok(resolved) => {
                    let owner = resolved.account_id.clone();
                    let entry_id = resolved.fixture_id.clone();
                    let status = selection_status(&resolved.rights, examined);
                    let counts = mailbox_counts(&fix, &owner, &entry_id);
                    let first_unseen_idx = mailbox_messages(&fix, &owner, &entry_id)
                        .iter()
                        .position(|(_, e)| !has_keyword(e, "$seen"));
                    let uidvalidity = fix.imap_uidvalidity(&entry_id);
                    let highestmodseq = fix.imap_highestmodseq(&owner);
                    // RFC 7162 QRESYNC: when the client opened with a
                    // `(QRESYNC (...))` parameter, report the UIDs that have been
                    // expunged so it can prune its cache without a full `UID
                    // SEARCH ALL` diff. We resolve "gone" straight from the
                    // mailbox's UID history (a retired slot is `None`), bounded
                    // to the client's known-UID set when it supplied one (the
                    // optional 3rd QRESYNC element). No known set -> report every
                    // gone slot; the client ignores UIDs it never knew.
                    // A QRESYNC parameter naming another UIDVALIDITY describes a
                    // previous incarnation of this mailbox (a recreate or a
                    // UID-space reset); RFC 7162 3.2.5.1 has the server ignore
                    // it, so no VANISHED is reported against UIDs that never
                    // belonged to this one.
                    let qresync = select
                        .qresync
                        .as_ref()
                        .filter(|qr| qr.uidvalidity == uidvalidity);
                    let gone = qresync
                        .map(|qr| expunged_uids(&fix, &entry_id, qr.known_uids.as_ref()))
                        .unwrap_or_default();
                    // RFC 7162 3.2.5.1: after the VANISHED (EARLIER), one
                    // `FETCH (UID FLAGS MODSEQ)` per message whose modseq
                    // is above the client's, numbered in the mailbox as it
                    // is now, bounded to the known-UID set when the client
                    // sent one (a SHOULD). The MODSEQ filter is the one
                    // `UID FETCH (CHANGEDSINCE)` applies.
                    let changed: Vec<String> = qresync
                        .map(|qr| {
                            mailbox_messages(&fix, &owner, &entry_id)
                                .iter()
                                .enumerate()
                                .filter(|(_, (uid, _))| {
                                    qr.known_uids.as_ref().is_none_or(|k| k.matches(*uid))
                                })
                                .filter_map(|(i, (uid, email))| {
                                    let modseq = fix.email_modseq(&owner, &email.id);
                                    (modseq > qr.modseq).then(|| {
                                        let seq = u32::try_from(i + 1).expect("seq fits in u32");
                                        flags_fetch_line(seq, *uid, modseq, email, true)
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let view = MailboxView {
                        uids: mailbox_messages(&fix, &owner, &entry_id)
                            .into_iter()
                            .map(|(uid, _)| uid)
                            .collect(),
                        modseq: highestmodseq,
                        deferred: false,
                    };
                    // Captured under this guard, not re-read when the
                    // selection is recorded below: a reset landing while the
                    // response is written must leave this session holding the
                    // epoch of the image it announced, so it is seen stale.
                    let reset_epoch = fix.reset_epoch;
                    Ok((
                        owner,
                        entry_id,
                        status,
                        counts,
                        first_unseen_idx,
                        uidvalidity,
                        highestmodseq,
                        gone,
                        changed,
                        view,
                        reset_epoch,
                    ))
                }
            }
        };
        let (
            owner,
            entry_id,
            status,
            counts,
            first_unseen_idx,
            uidvalidity,
            highestmodseq,
            gone,
            changed,
            view,
            reset_epoch,
        ) = match snapshot {
            Ok(s) => s,
            Err(tail) => return self.write_line(&format!("{tag} {tail}")).await,
        };

        // Untagged responses, RFC 3501 sec 6.3.1. Order does not
        // matter, but we emit a stable order for byte-determinism.
        self.write_line(&format!("* {} EXISTS", counts.exists))
            .await?;
        self.write_line("* 0 RECENT").await?;
        self.write_line("* FLAGS (\\Seen \\Flagged \\Draft \\Answered \\Deleted)")
            .await?;
        // PERMANENTFLAGS lists only what the live rights let this
        // session change (RFC 4314 section 4); an EXAMINE changes nothing.
        self.write_line(&format!(
            "* OK [PERMANENTFLAGS ({})] flags writable",
            status.permanent_flags
        ))
        .await?;
        if let Some(idx) = first_unseen_idx {
            self.write_line(&format!("* OK [UNSEEN {}] first unseen", idx + 1))
                .await?;
        }
        // RFC 7162 3.1: `(CONDSTORE)` (and `(QRESYNC ...)`) on a
        // successful SELECT / EXAMINE enable CONDSTORE.
        if select.condstore || select.qresync.is_some() {
            self.condstore_enabled = true;
        }
        self.write_line(&format!("* OK [UIDVALIDITY {uidvalidity}] folder identity"))
            .await?;
        self.write_line(&format!(
            "* OK [UIDNEXT {}] predicted next UID",
            counts.uidnext
        ))
        .await?;
        self.write_line(&format!("* OK [HIGHESTMODSEQ {highestmodseq}] modseq"))
            .await?;
        if !gone.is_empty() {
            self.write_line(&format!(
                "* VANISHED (EARLIER) {}",
                format_uid_ranges(&gone)
            ))
            .await?;
        }
        for line in &changed {
            self.write_response(line).await?;
        }

        // A SELECT the account holds no write-shaped right on opens
        // READ-ONLY, which is how a client learns a shared folder is
        // read-only without a separate MYRIGHTS round trip. The verb
        // names the command that was issued, not the access level
        // granted: an EXAMINE always reports EXAMINE, and a SELECT
        // downgraded to READ-ONLY still reports SELECT.
        let access = if status.read_write {
            "READ-WRITE"
        } else {
            "READ-ONLY"
        };
        self.state = State::Selected;
        self.selection = Some(Selection {
            mailbox_id: entry_id,
            owner,
            epoch: SelectedEpoch {
                uidvalidity,
                reset_epoch,
            },
            examined,
            announced: status,
            view,
        });
        self.write_line(&format!("{tag} OK [{access}] {verb} completed"))
            .await
    }

    async fn cmd_close(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if self.state != State::Selected {
            return self
                .write_line(&format!("{tag} BAD CLOSE requires SELECT"))
                .await;
        }
        if !args.trim().is_empty() {
            return self
                .write_line(&format!("{tag} BAD CLOSE takes no arguments"))
                .await;
        }
        // RFC 3501 6.4.2 and RFC 4314 section 4: EXAMINE and missing
        // expunge rights still close successfully. Skip uid_write's
        // pending updates and never report removals or HIGHESTMODSEQ
        // to the closing session (RFC 7162 3.2.8).
        let stale = {
            let mut fix = self.fixture.write().expect("fixture lock poisoned");
            let stale = self.selection_is_stale(&fix);
            if !stale
                && self.selection_write_refusal(&fix, "CLOSE", "e").is_none()
                && !self.quirks.close_without_expunge
            {
                self.expunge_deleted(&mut fix, None);
            }
            stale
        };
        if stale {
            return self.bye_stale_selection().await;
        }
        self.selection = None;
        self.state = State::Authenticated;
        self.write_line(&format!("{tag} OK CLOSE completed")).await
    }

    /// `CREATE <mailbox>` (RFC 3501 6.3.3). Creates a mailbox in the
    /// requesting account, persisting it into the shared fixture so a
    /// subsequent `LIST` reflects it. `/` is the hierarchy delimiter
    /// (matching our `LIST` output): the all-but-last segments resolve
    /// to the parent mailbox, the final segment is the new leaf name.
    /// A client creates with the fully qualified path.
    async fn cmd_create(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD CREATE requires authentication"))
                .await;
        }
        let Some(name) = parse_mailbox_operand(args) else {
            return self
                .write_line(&format!("{tag} BAD CREATE expects \"mailbox\""))
                .await;
        };
        // RFC 3501: a trailing hierarchy delimiter requests a
        // superior-only mailbox; treat it as the same leaf name.
        let name = name.trim_end_matches('/').to_string();
        if name.is_empty() {
            return self
                .write_line(&format!("{tag} NO CREATE empty mailbox name"))
                .await;
        }
        let outcome: Result<(), String> = {
            let mut fix = self.fixture.write().expect("fixture lock poisoned");
            let entries = list_mailboxes(&fix, &self.account_id);
            mailbox_destination(&entries, &name)
                .and_then(|(parent_id, leaf)| {
                    let saved_seq = fix.synthetic_mailbox_seq;
                    let id = fix.mint_mailbox_id();
                    let mut mailboxes = fix.mailboxes.clone();
                    mailboxes.push(new_imap_mailbox(
                        id.clone(),
                        &self.account_id,
                        leaf,
                        parent_id,
                    ));
                    let diff = crate::fixture::MutationDiff {
                        mailbox_created: vec![id],
                        ..Default::default()
                    };
                    if let Err(reason) = fix.check_mailbox_edit(&mailboxes, &diff) {
                        fix.synthetic_mailbox_seq = saved_seq;
                        return Err(reason);
                    }
                    fix.mutate(|f| {
                        f.mailboxes = mailboxes;
                        diff
                    });
                    Ok(())
                })
                .map_err(|reason| format!("CREATE {reason}"))
        };
        match outcome {
            Ok(()) => self.write_line(&format!("{tag} OK CREATE completed")).await,
            Err(reason) => self.write_line(&format!("{tag} NO {reason}")).await,
        }
    }

    /// `RENAME <old> <new>` (RFC 3501 6.3.5). Resolves the existing
    /// mailbox by path, then sets its leaf name and re-parents it to
    /// match the new path - so RENAME doubles as a move when the new
    /// path has a different parent (this is exactly how a client
    /// moves a folder: a RENAME to a sibling
    /// path under a new parent). Children follow automatically since
    /// they reference the parent by id, not by path. Persisted into the
    /// fixture so a subsequent `LIST` reflects the change.
    /// INBOX keeps its identity and children. Its messages move to a
    /// new mailbox with its own UIDs.
    async fn cmd_rename(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD RENAME requires authentication"))
                .await;
        }
        let Some((old_name, new_name)) = parse_two_mailbox_operands(args) else {
            return self
                .write_line(&format!("{tag} BAD RENAME expects \"old\" \"new\""))
                .await;
        };
        let new_name = new_name.trim_end_matches('/').to_string();
        let outcome: Result<(), String> = (|| {
            let mut fix = self.fixture.write().expect("fixture lock poisoned");
            let entries = list_mailboxes(&fix, &self.account_id);
            let id = &entries
                .iter()
                .find(|e| e.path.eq_ignore_ascii_case(&old_name))
                .ok_or_else(|| format!("unknown mailbox {}", quote_mailbox(&old_name)))?
                .fixture_id;
            let (parent_id, leaf) = mailbox_destination(&entries, &new_name)?;
            if old_name.eq_ignore_ascii_case("INBOX") {
                return rename_inbox(&mut fix, &self.account_id, id, leaf, parent_id);
            }
            crate::mailbox_tree::check_reparent(&fix, &self.account_id, id, parent_id.as_deref())
                .map_err(|reason| format!("target {} {reason}", quote_mailbox(&new_name)))?;
            let mut mailboxes = fix.mailboxes.clone();
            let mailbox = mailboxes
                .iter_mut()
                .find(|m| &m.id == id)
                .expect("source mailbox resolved under the write guard");
            mailbox.name = leaf;
            mailbox.parent_id = parent_id;
            let diff = crate::fixture::MutationDiff {
                mailbox_updated: vec![id.clone()],
                ..Default::default()
            };
            fix.check_mailbox_edit(&mailboxes, &diff)?;
            fix.mutate(|f| {
                f.mailboxes = mailboxes;
                diff
            });
            Ok(())
        })()
        .map_err(|reason| format!("RENAME {reason}"));
        match outcome {
            Ok(()) => self.write_line(&format!("{tag} OK RENAME completed")).await,
            Err(reason) => self.write_line(&format!("{tag} NO {reason}")).await,
        }
    }

    /// `DELETE <mailbox>` (RFC 3501 6.3.4). Resolves by path and removes
    /// the mailbox WITH its messages, as a real server does: each member
    /// loses the membership, and one left in no mailbox is destroyed
    /// (the `UID EXPUNGE` rule), through
    /// `Fixture::destroy_mailbox_cascade`. Not relying on the client:
    /// a consumer that skips its own emptiness check must not leave
    /// emails naming a mailbox that is gone. `INBOX` is refused (RFC
    /// 3501 forbids deleting it), and so is a mailbox with inferiors -
    /// RFC 3501 would let a selectable parent become `\Noselect`, but
    /// the fixture has no `\Noselect` mailbox to model that, and a `NO`
    /// is always a server's to give.
    async fn cmd_delete(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !self.is_authenticated() {
            return self
                .write_line(&format!("{tag} BAD DELETE requires authentication"))
                .await;
        }
        let Some(name) = parse_mailbox_operand(args) else {
            return self
                .write_line(&format!("{tag} BAD DELETE expects \"mailbox\""))
                .await;
        };
        let name = name.trim_end_matches('/').to_string();
        let outcome: Result<(), String> = {
            let mut fix = self.fixture.write().expect("fixture lock poisoned");
            let entries = list_mailboxes(&fix, &self.account_id);
            let target = entries
                .iter()
                .find(|e| e.path.eq_ignore_ascii_case(&name))
                .map(|e| e.fixture_id.clone());
            match target {
                None => Err(format!("DELETE unknown mailbox {}", quote_mailbox(&name))),
                Some(id) => {
                    let has_children = fix
                        .mailboxes
                        .iter()
                        .any(|m| m.parent_id.as_deref() == Some(id.as_str()));
                    let is_inbox = fix
                        .mailbox_by_id(&id)
                        .is_some_and(|m| m.role == Some(Role::Inbox));
                    if is_inbox {
                        Err("DELETE of INBOX is not permitted".to_string())
                    } else if has_children {
                        Err(format!(
                            "DELETE mailbox {} has inferior mailboxes",
                            quote_mailbox(&name)
                        ))
                    } else {
                        let _ = fix.mutate(move |f| {
                            let mut diff = crate::fixture::MutationDiff::default();
                            f.destroy_mailbox_cascade(
                                &id,
                                crate::fixture::MemberPolicy::UnlinkDestroyOrphans,
                                &mut diff,
                            );
                            diff
                        });
                        Ok(())
                    }
                }
            }
        };
        match outcome {
            Ok(()) => self.write_line(&format!("{tag} OK DELETE completed")).await,
            Err(reason) => self.write_line(&format!("{tag} NO {reason}")).await,
        }
    }

    /// The server advertises `IDLE` (RFC 2177) and handles it in the
    /// Selected state. It replies `+ idling`, then parks: a wake from
    /// the shared push hub (driven
    /// by the test-admin state-mutation trigger, the same path that
    /// fires the JMAP WebSocket / Gmail Pub/Sub / Graph webhook
    /// surfaces) makes the connection diff the selected mailbox against
    /// the session's view and emit the unsolicited untagged responses a
    /// real server sends - `* VANISHED <uids>` (QRESYNC enabled) or
    /// `* n EXPUNGE` (highest sequence first) for removed messages,
    /// `* n EXISTS` when messages arrive, `* 0 RECENT` after membership
    /// changes, and `* n FETCH (UID FLAGS [MODSEQ])` for a flag change.
    /// The same diff runs once on entry, for changes since the view was
    /// last synced.
    /// `DONE` ends the
    /// idle with a tagged OK; a SIGTERM-driven shutdown emits `* BYE`
    /// and closes.
    async fn cmd_idle(
        &mut self,
        tag: &str,
        shutdown: &mut watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        if self.state != State::Selected {
            return self
                .write_line(&format!("{tag} BAD IDLE requires SELECT first"))
                .await;
        }
        // Register a waiter on the shared push hub for this connection's
        // account BEFORE the first sync, so a change landing after it is
        // seen either by that sync or by the wake it sends. The receiver
        // drops when this method returns (DONE / shutdown / peer close);
        // the hub prunes the stale registration on its next emit.
        // Wake on the *owning* account's state advance (the shared
        // folder's owner for a shared selection, else our own).
        let mut idle_rx = self
            .fixture
            .push()
            .register_imap_idle(self.effective_account().to_string());
        // Re-read the rights AFTER the waiter is registered: an ACL change
        // landing between the pre-command refresh and the registration
        // would otherwise go unannounced until some later wake.
        self.refresh_selection_status().await?;
        self.write_line("+ idling").await?;
        // Anything that changed since the session's view was last synced
        // (between SELECT and IDLE, or a previous IDLE) is reported now
        // rather than waiting for the next wake.
        self.emit_idle_updates().await?;
        if self.state == State::Logout {
            return Ok(());
        }
        loop {
            let mut line = String::new();
            tokio::select! {
                biased;
                _ = crate::shutdown::requested(shutdown) => {
                    let _ = self.write_line("* BYE saehrimnir shutting down").await;
                    self.state = State::Logout;
                    return Ok(());
                }
                r = self.io.read_line(&mut line) => {
                    let n = r?;
                    if n == 0 {
                        // Peer closed mid-idle; end the connection.
                        self.state = State::Logout;
                        return Ok(());
                    }
                    if strip_crlf(&line).trim().eq_ignore_ascii_case("DONE") {
                        // DONE can win the select over an already queued wake.
                        self.emit_idle_updates().await?;
                        if self.state == State::Logout {
                            return Ok(());
                        }
                        return self
                            .write_line(&format!("{tag} OK IDLE terminated"))
                            .await;
                    }
                    // RFC 2177: only DONE is valid while idling. Anything
                    // else is ignored (we keep idling) rather than
                    // desynchronising the connection.
                }
                _ = idle_rx.recv() => {
                    self.emit_idle_updates().await?;
                    if self.state == State::Logout {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn emit_idle_updates(&mut self) -> std::io::Result<()> {
        self.catch_up(UpdatePoint::Flush).await?;
        if self.state != State::Logout {
            self.refresh_selection_status().await?;
        }
        Ok(())
    }

    /// For IDLE and commands that do not themselves number messages.
    /// UID commands take this snapshot inside their own critical section.
    async fn catch_up(&mut self, point: UpdatePoint) -> std::io::Result<()> {
        let sync = {
            let fix = self.fix_read();
            (!self.selection_is_stale(&fix)).then(|| self.pending_updates(&fix, point))
        };
        match sync {
            Some(updates) => self.emit_updates(updates).await,
            None => self.bye_stale_selection().await,
        }
    }

    /// Caller has checked the selection epoch under this same guard.
    fn pending_updates(&self, fix: &Fixture, point: UpdatePoint) -> Option<ViewSync> {
        let silent = self.quirks.defer_read_updates && !matches!(point, UpdatePoint::Flush);
        if silent && matches!(point, UpdatePoint::Poll) {
            return None;
        }
        let defer_removals = silent || matches!(point, UpdatePoint::SequenceSearch);
        let sel = self.selection.as_ref()?;
        let modseq = fix.imap_highestmodseq(&sel.owner);
        if modseq == sel.view.modseq && (!sel.view.deferred || defer_removals) {
            return None;
        }
        Some(sync_view(
            fix,
            sel,
            modseq,
            self.condstore_enabled,
            defer_removals,
            silent,
        ))
    }

    /// With deferred reads, number live rows against a temporary map
    /// that retains removed slots. Only IDLE or a write can announce
    /// the changes and advance the selection's map and modseq.
    fn uid_read_view<'a>(&'a self, updates: &'a Option<ViewSync>) -> &'a MailboxView {
        let sel = self.selection.as_ref().expect("UID read requires SELECT");
        updates.as_ref().map_or(&sel.view, |sync| &sync.view)
    }

    async fn emit_updates(&mut self, sync: Option<ViewSync>) -> std::io::Result<()> {
        let Some(sync) = sync.filter(|sync| !sync.silent) else {
            return Ok(());
        };
        // Removals. Once QRESYNC is enabled every expunge report is
        // `* VANISHED <uids>`, IDLE included (RFC 7162 3.2.10.2: no
        // EARLIER, these are live expunges); otherwise `* n EXPUNGE`
        // with the view's sequence numbers, highest first so earlier
        // emissions don't renumber later ones (as `cmd_uid_expunge`).
        if self.qresync_enabled {
            let uids: Vec<u32> = sync.removed.iter().map(|(_, uid)| *uid).collect();
            if !uids.is_empty() {
                self.write_line(&format!("* VANISHED {}", format_uid_ranges(&uids)))
                    .await?;
            }
        } else {
            for (seq, _) in sync.removed.iter().rev() {
                self.write_line(&format!("* {seq} EXPUNGE")).await?;
            }
        }
        // Arrivals report the new mailbox total. RECENT counts flags
        // (RFC 3501 7.3.2), and this mock never sets \Recent.
        if sync.arrivals > 0 {
            self.write_line(&format!("* {} EXISTS", sync.view.uids.len()))
                .await?;
        }
        if sync.arrivals > 0 || !sync.removed.is_empty() {
            self.write_line("* 0 RECENT").await?;
        }
        // Flag changes on messages the session already knew.
        for line in &sync.changed {
            self.write_response(line).await?;
        }
        if let Some(sel) = self.selection.as_mut() {
            sel.view = sync.view;
        }
        Ok(())
    }

    async fn cmd_uid(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if self.state != State::Selected {
            return self
                .write_line(&format!("{tag} BAD UID requires SELECT"))
                .await;
        }
        let mut parts = args.splitn(2, ' ');
        let sub = parts.next().unwrap_or("").to_ascii_uppercase();
        // Leading spaces only: the tail may end inside a literal whose
        // payload ends in spaces.
        let rest = parts.next().unwrap_or("").trim_start_matches(' ');
        match sub.as_str() {
            "SEARCH" => self.cmd_uid_search(tag, rest).await,
            "FETCH" => self.cmd_uid_fetch(tag, rest).await,
            "STORE" => self.cmd_uid_store(tag, rest).await,
            "COPY" => self.cmd_uid_copy(tag, rest).await,
            "MOVE" => self.cmd_uid_move(tag, rest).await,
            "EXPUNGE" => self.cmd_uid_expunge(tag, rest).await,
            other => {
                self.write_line(&format!("{tag} BAD UID {other} not implemented in v0"))
                    .await
            }
        }
    }

    async fn cmd_uid_fetch(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        // Args: "<uid-set> (<attr>...)" or "<uid-set> <attr>" or
        // "<uid-set> (<attrs>) (CHANGEDSINCE <modseq>)". CHANGEDSINCE is
        // honoured per-message against the real per-email modseq (see
        // the snapshot filter below), so a mutated message surfaces in
        // the next delta FETCH while an untouched one is skipped.
        let (uid_set_str, after_set) = match split_after_set(args) {
            Some(p) => p,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID FETCH expects <set> <attrs>"))
                    .await;
            }
        };
        let set = match parse_uid_set(uid_set_str) {
            Some(s) => s,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID FETCH bad sequence-set"))
                    .await;
            }
        };
        let (attrs_str, modifiers_str) = split_attrs_and_modifiers(after_set);
        let mut attrs = match parse_fetch_attrs(attrs_str) {
            Some(a) => a,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID FETCH bad attribute list"))
                    .await;
            }
        };
        let (changedsince, vanished) = match parse_changedsince(modifiers_str) {
            // RFC 7162 3.2.6: VANISHED is only valid once QRESYNC is
            // enabled (and only alongside CHANGEDSINCE, which the parser
            // already enforces).
            Ok((_, true)) if !self.qresync_enabled => {
                return self
                    .write_line(&format!(
                        "{tag} BAD UID FETCH VANISHED requires ENABLE QRESYNC"
                    ))
                    .await;
            }
            Ok(v) => v,
            Err(()) => {
                return self
                    .write_line(&format!("{tag} BAD UID FETCH bad modifier list"))
                    .await;
            }
        };
        if self.quirks.reject_header_fields
            && attrs.iter().any(|attr| {
                matches!(
                    attr,
                    FetchAttr::Body {
                        section: BodySection::HeaderFields { .. },
                        ..
                    }
                )
            })
        {
            return self
                .write_line(&format!("{tag} BAD UID FETCH HEADER.FIELDS unsupported"))
                .await;
        }
        // RFC 7162 3.1.4.1: when CHANGEDSINCE is present the server MUST
        // include MODSEQ in every FETCH response, even if the client did
        // not list it.
        // RFC 7162 3.1: a FETCH naming MODSEQ or carrying CHANGEDSINCE is
        // CONDSTORE-enabling. Decided before the auto-append below so the
        // check reads the client's own request.
        if changedsince.is_some() || attrs.contains(&FetchAttr::ModSeq) {
            self.condstore_enabled = true;
        }
        if changedsince.is_some() && !attrs.contains(&FetchAttr::ModSeq) {
            attrs.push(FetchAttr::ModSeq);
        }
        // RFC 3501 6.4.8 / RFC 9051 6.4.9: every FETCH response caused by
        // a UID command MUST carry the UID data item, even when the client
        // did not list it. The client's raw read sends a bare
        // `UID FETCH <uid> (BODY.PEEK[])` and keys each response on its
        // UID; a response without one reads as "no answer for that UID",
        // i.e. an expunged message (`NotFound(Message)`). Prepended so a
        // client asking for UID explicitly sees no change in item order.
        if !attrs.contains(&FetchAttr::Uid) {
            attrs.insert(0, FetchAttr::Uid);
        }

        let selected_id = self.selected_id();

        // Reactive callback: a registered `on("imap", "UID FETCH",
        // ...)` handler can override the response. `nil` return =
        // pass through; a `{status = "...", message = "..."}` table
        // = emit just the tagged response (no FETCH untagged
        // updates).
        if let Some(d) = &self.dispatcher {
            let uid_set_owned = uid_set_str.to_string();
            let attrs_owned = attrs_str.to_string();
            let mailbox = selected_id.clone();
            let result = d.dispatch("imap", "UID FETCH", move |state| {
                crate::lua::req_set_str(state, "uid_set", &uid_set_owned)?;
                crate::lua::req_set_str(state, "attrs", &attrs_owned)?;
                crate::lua::req_set_str(state, "mailbox", &mailbox)?;
                Ok(())
            });
            if let crate::lua::Override::Tagged {
                status, message, ..
            } = result
            {
                // The callback can sleep (`wait`), so a reset can land
                // inside it; end the session on this command rather than
                // answer one more from a stale selection.
                if self.selection_is_stale(&self.fix_read()) {
                    return self.bye_stale_selection().await;
                }
                return self.write_line(&format!("{tag} {status} {message}")).await;
            }
        }

        // Take the diff, earlier removals and numbered rows together
        // after the callback. Clone matching emails so we can release
        // the guard and render one body at a time during the writes.
        // RFC 7162 3.2.6: with VANISHED, expunged UIDs in the requested
        // set are reported as `* VANISHED (EARLIER) <uids>` before the
        // FETCH responses. The mock keeps no per-expunge modseq, so it
        // reports every retired slot in the set; RFC 7162 permits a
        // server to over-report, and the client must tolerate it.
        // `*` resolves once for the command, so the VANISHED report and
        // the FETCH lines read the same set.
        let snapshot = {
            let fix = self.fix_read();
            let acct = self.effective_account();
            (!self.selection_is_stale(&fix)).then(|| {
                let updates = self.pending_updates(&fix, UpdatePoint::UidRead);
                let view = self.uid_read_view(&updates);
                let set = set.resolve_in(&fix, acct, &selected_id);
                let gone = if vanished {
                    expunged_uids(&fix, &selected_id, Some(&set))
                } else {
                    Vec::new()
                };
                let live = mailbox_messages(&fix, acct, &selected_id);
                let rows: Vec<_> = view
                    .numbered(live)
                    .filter(|(_, uid, _)| set.matches(*uid))
                    .filter_map(|(seq, uid, email)| {
                        // Per-message CONDSTORE modseq drives both the
                        // emitted `MODSEQ (...)` attr and the CHANGEDSINCE
                        // filter (RFC 7162 3.1.5): keep only messages whose
                        // modseq exceeds the client's cached value. A
                        // baseline-modseq message (1, untouched since load)
                        // survives `CHANGEDSINCE 0` but not `CHANGEDSINCE
                        // 1+`; a message last touched at counter N (modseq
                        // N+1) survives any `CHANGEDSINCE < N+1`, so a
                        // mutation surfaces in the next delta FETCH.
                        let modseq = fix.email_modseq(acct, &email.id);
                        if let Some(since) = changedsince
                            && modseq <= since
                        {
                            return None;
                        }
                        Some((seq, uid, modseq, email.clone()))
                    })
                    .collect();
                (updates, gone, rows)
            })
        };
        let Some((updates, gone, snapshot)) = snapshot else {
            return self.bye_stale_selection().await;
        };
        // RFC 7162 3.2.6 requires EARLIER before *any* FETCH,
        // including unsolicited flags in the command-boundary diff.
        if !gone.is_empty() {
            self.write_line(&format!(
                "* VANISHED (EARLIER) {}",
                format_uid_ranges(&gone)
            ))
            .await?;
        }

        self.emit_updates(updates).await?;

        // Per-attachment-byte sleep. Walk requested BODY[section]
        // attrs; each that resolves (through the MIME tree) to an
        // attachment leaf on this email sleeps with the per-blob_id
        // override so a script can stage one slow attachment among
        // several fast ones. Body leaves (plain / HTML) are not gated.
        for (seq, uid, modseq, email) in snapshot {
            for attr in &attrs {
                if let FetchAttr::Body {
                    section: BodySection::Part(p),
                    ..
                } = attr
                    && let Some(att) = section_attachment(&email, p)
                {
                    self.latency.sleep_for_attachment(&att.blob_id).await;
                }
            }
            let line = fetch_response_line(
                seq,
                uid,
                modseq,
                &email,
                &attrs,
                self.quirks.omit_header_separator,
            );
            self.write_response(line).await?;
        }
        self.write_line(&format!("{tag} OK UID FETCH completed"))
            .await
    }

    /// Like `write_line` but accepts a payload that may contain CRLFs
    /// inside an IMAP literal block. The full payload is written as
    /// one shot (no extra trailing CRLF appended by us; the caller's
    /// payload already terminates the FETCH response).
    async fn write_response(&mut self, payload: impl AsRef<[u8]>) -> std::io::Result<()> {
        self.io.write_all(payload.as_ref()).await?;
        self.io.flush().await
    }

    /// `UID STORE <set> <flag-op> <flags>` - persistent flag
    /// writeback. Mutates the fixture's `keywords` for every matched
    /// email and bumps `Fixture::state`, so the change surfaces in
    /// the next `Email/changes` (under `updated`) and in any
    /// subsequent `UID FETCH (FLAGS)` against the same connection.
    /// Emits a `* <seq> FETCH (UID x FLAGS (...))` per matched
    /// message unless `.SILENT` was requested, then a tagged OK.
    async fn cmd_uid_store(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        let (uid_set_str, after) = match split_after_set(args) {
            Some(p) => p,
            None => {
                return self
                    .write_line(&format!(
                        "{tag} BAD UID STORE expects <set> <flag-op> <flags>"
                    ))
                    .await;
            }
        };
        let set = match parse_uid_set(uid_set_str) {
            Some(s) => s,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID STORE bad sequence-set"))
                    .await;
            }
        };
        // RFC 7162 3.1.3: an optional `(UNCHANGEDSINCE <modseq>)` store
        // modifier sits between the set and the flag operation.
        let (unchanged_since, after) = match parse_store_modifiers(after) {
            Ok(p) => p,
            Err(()) => {
                return self
                    .write_line(&format!("{tag} BAD UID STORE bad modifier list"))
                    .await;
            }
        };
        let store_op = match parse_store_op(after) {
            Some(op) => op,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID STORE bad flag list"))
                    .await;
            }
        };

        let selected_id = self.selected_id();
        let acct = self.effective_account().to_string();
        // RFC 7162 3.1: UNCHANGEDSINCE is itself CONDSTORE-enabling, and
        // once CONDSTORE is enabled every untagged FETCH a STORE causes
        // carries UID and the message's new MODSEQ. Per 3.1.3 a `.SILENT`
        // store still reports MODSEQ (only FLAGS is suppressed).
        if unchanged_since.is_some() {
            self.condstore_enabled = true;
        }
        let report_modseq = self.condstore_enabled;
        // Mutate under a write guard, collect the per-message FETCH
        // lines for emission *after* the guard drops. Every matched
        // message contributes one transition entry under
        // `email_updated` so a JMAP `Email/changes` against the
        // pre-mutation state reflects the writeback.
        //
        // UIDs and sequence numbers come from the mailbox's UID history
        // (the same source `UID FETCH` / `UID SEARCH` use), never from
        // the email's position in the fixture: positions diverge from
        // UIDs as soon as a slot is retired or a message arrives.
        //
        // The write gate and the per-flag rights are read under this same
        // write guard, so a revoke cannot land between check and mutation.
        let Some(((lines, modified), _)) = self
            .uid_write(tag, |conn, fix| {
                let held = conn.live_selection_rights(fix);
                if let Some(tail) = conn
                    .selection_write_refusal(fix, "UID STORE", "")
                    .or_else(|| store_op.refusal(&held))
                {
                    return Err(tail);
                }
                let set = set.resolve_in(fix, &acct, &selected_id);
                let targets: Vec<(u32, u32, String, u64)> =
                    mailbox_messages(fix, &acct, &selected_id)
                        .into_iter()
                        .enumerate()
                        .filter(|(_, (uid, _))| set.matches(*uid))
                        .map(|(i, (uid, email))| {
                            let seq = u32::try_from(i + 1).expect("seq fits in u32");
                            let modseq = fix.email_modseq(&acct, &email.id);
                            (seq, uid, email.id.clone(), modseq)
                        })
                        .collect();
                let mut modified: Vec<u32> = Vec::new();
                let mut applied: Vec<(u32, u32, String)> = Vec::new();
                let _ = fix.mutate(|f| {
                    let mut diff = crate::fixture::MutationDiff::default();
                    for (seq, uid, id, modseq) in &targets {
                        // RFC 7162 3.1.3: a message whose MODSEQ is above the
                        // client's UNCHANGEDSINCE is left untouched and named
                        // in the tagged `[MODIFIED ...]` code.
                        if let Some(since) = unchanged_since
                            && *modseq > since
                        {
                            modified.push(*uid);
                            continue;
                        }
                        let Some(email) = f.emails.iter_mut().find(|e| &e.id == id) else {
                            continue;
                        };
                        if store_op.apply_in_place(email, &held) {
                            diff.email_updated.push(email.id.clone());
                        }
                        applied.push((*seq, *uid, id.clone()));
                    }
                    diff
                });
                let mut emitted = Vec::new();
                for (seq, uid, id) in applied {
                    let Some(email) = fix.emails.iter().find(|e| e.id == id) else {
                        continue;
                    };
                    let modseq = fix.email_modseq(&acct, &id);
                    let mut items = vec![format!("UID {uid}")];
                    if !store_op.silent {
                        items.push(format!("FLAGS ({})", flags_for(email)));
                    }
                    if report_modseq {
                        items.push(format!("MODSEQ ({modseq})"));
                    }
                    if items.len() > 1 {
                        emitted.push(format!("* {seq} FETCH ({})\r\n", items.join(" ")));
                    }
                }
                Ok((emitted, modified))
            })
            .await?
        else {
            return Ok(());
        };

        for line in lines {
            self.write_response(&line).await?;
        }
        if modified.is_empty() {
            self.write_line(&format!("{tag} OK UID STORE completed"))
                .await
        } else {
            self.write_line(&format!(
                "{tag} OK [MODIFIED {}] conditional STORE failed",
                format_uid_ranges(&modified)
            ))
            .await
        }
    }

    /// `UID COPY <set> <mailbox>` - per RFC 3501 §6.4.8. Adds the
    /// target mailbox to each matched email's `mailbox_ids` (since
    /// the fixture model expresses an email's presence in a folder
    /// via `mailbox_ids[]`, "copy" is a set-insert; the source
    /// mailbox keeps the email and its UID). Returns `NO TRYCREATE`
    /// when the target name does not resolve to a fixture mailbox.
    ///
    /// The tagged OK carries `[COPYUID ...]` (RFC 4315 section 3) for
    /// the messages that gained a slot in the target. A message already
    /// a member of the target - a COPY into the selected mailbox
    /// included - is a no-op here: one email holds at most one UID slot
    /// per mailbox, so the model cannot make the distinct second
    /// message real IMAP would, and no UID was assigned to report. It is
    /// left out of the COPYUID pairs rather than reported at the UID it
    /// already had, which would name the original as its own copy.
    ///
    /// A target of another owner than the selection's gets a new message
    /// instead ([`mint_cross_account_copy`], which also says why a
    /// same-owner copy keeps every flag).
    async fn cmd_uid_copy(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !matches!(self.state, State::Selected) {
            return self
                .write_line(&format!("{tag} BAD UID COPY requires SELECT first"))
                .await;
        }
        let (uid_set_str, target_raw) = match split_after_set(args) {
            Some(p) => p,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID COPY expects <set> <mailbox>"))
                    .await;
            }
        };
        let set = match parse_uid_set(uid_set_str) {
            Some(s) => s,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID COPY bad sequence-set"))
                    .await;
            }
        };
        let target_name = match parse_mailbox_operand(target_raw) {
            Some(n) => n,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID COPY expects \"mailbox\""))
                    .await;
            }
        };
        let selected_id = self.selected_id();
        let acct = self.effective_account().to_string();
        let Some((code, _)) = self
            .uid_write(tag, |conn, fix| {
                let target = copy_move_target(
                    fix,
                    &conn.account_id,
                    &selected_id,
                    &target_name,
                    "UID COPY",
                    None,
                )?;
                let target_id = target.fixture_id;
                let cross_owner = target.account_id != acct;
                let dst_uidvalidity = fix.imap_uidvalidity(&target_id);
                // Ascending by source uid, so the pairs line up.
                let matched = matched_messages(fix, &acct, &selected_id, &set);
                let mut pairs: Vec<(u32, u32)> = Vec::new();
                let _ = fix.mutate(|f| {
                    let mut diff = crate::fixture::MutationDiff::default();
                    for (_, uid, email_id) in matched {
                        let Some(idx) = f.emails.iter().position(|e| e.id == email_id) else {
                            continue;
                        };
                        if cross_owner {
                            let source = f.emails[idx].clone();
                            let (new_id, dst) = mint_cross_account_copy(
                                f,
                                &source,
                                &target.account_id,
                                &target_id,
                                &target.rights,
                            );
                            diff.email_created.push(new_id);
                            pairs.push((uid, dst));
                            continue;
                        }
                        let email = &mut f.emails[idx];
                        if !email.mailbox_ids.iter().any(|id| id == &target_id) {
                            email.mailbox_ids.push(target_id.clone());
                            diff.email_updated.push(email.id.clone());
                            // Allocate a fresh UID in the
                            // target mailbox; never reused.
                            let dst = f.assign_uid(&target_id, email_id.clone());
                            pairs.push((uid, dst));
                        }
                    }
                    diff
                });
                Ok(copyuid_code(dst_uidvalidity, &pairs, &target.rights))
            })
            .await?
        else {
            return Ok(());
        };
        self.write_line(&format!("{tag} OK {code}UID COPY completed"))
            .await
    }

    /// `APPEND <mailbox> [(<flags>)] ["<date-time>"] <literal>` (RFC 3501
    /// 6.3.11, one message; MULTIAPPEND is not advertised). The client drives
    /// it to save a draft (`(\Draft)` into the Drafts-role folder) and to
    /// file a sent message (`(\Seen)` into Sent), and reads the
    /// `[APPENDUID ...]` code UIDPLUS promises (RFC 4315 3).
    ///
    /// The target resolves for the AUTHENTICATED account, personal or
    /// `#user/` alike, whatever is selected; unknown is `NO [TRYCREATE]`,
    /// a revoked shared path `NO [NOPERM]`, and a target without the
    /// insert right `i` `NO [NOPERM]`. The message is projected by
    /// `Email::from_raw_rfc822` into the target's owning account with a
    /// fresh never-reissued id, the flags the caller could STORE there
    /// ([`keywords_settable`]), INTERNALDATE from the date-time argument
    /// or else `Fixture::delivery_anchor`, and server-side threading
    /// (`Fixture::reply_thread`). One `email_created` transition.
    /// APPENDUID is withheld when the caller lacks `r` on the target, as
    /// COPYUID is. Valid in Authenticated and Selected state, an EXAMINE
    /// selection included (APPEND writes only the target). An append to
    /// the selected mailbox announces EXISTS before the tagged response.
    async fn cmd_append(
        &mut self,
        tag: &str,
        args: &str,
        message: Option<&[u8]>,
    ) -> std::io::Result<()> {
        if !matches!(self.state, State::Authenticated | State::Selected) {
            return self
                .write_line(&format!("{tag} BAD APPEND requires authentication"))
                .await;
        }
        let Some((message, req)) = message.zip(parse_append(args)) else {
            return self
                .write_line(&format!(
                    "{tag} BAD APPEND expects <mailbox> [(<flags>)] [\"<date-time>\"] <literal>"
                ))
                .await;
        };
        // The framer parses the prefix before reading the message literal.
        // Decode only now so an invalid name still consumes that literal.
        let Some(mailbox) = utf7::decode(&req.mailbox) else {
            return self
                .write_line(&format!("{tag} BAD APPEND invalid mailbox encoding"))
                .await;
        };
        let snapshot = {
            let mut fix = self.fixture.write().expect("fixture lock poisoned");
            (!self.selection_is_stale(&fix)).then(|| {
                let outcome = match resolve_mailbox_in(&fix, &self.account_id, &mailbox) {
                    None if shared_mailbox_path_exists(&fix, &self.account_id, &mailbox) => {
                        Err(format!(
                            "NO [NOPERM] APPEND target {} access revoked",
                            quote_mailbox(&mailbox)
                        ))
                    }
                    None => Err(format!(
                        "NO [TRYCREATE] unknown mailbox {}",
                        quote_mailbox(&mailbox)
                    )),
                    Some(target) if !holds(&target.rights, "i") => Err(format!(
                        "NO [NOPERM] APPEND not permitted on the target folder (requires \"i\", holds {:?})",
                        target.rights
                    )),
                    Some(target) => {
                        let uidvalidity = fix.imap_uidvalidity(&target.fixture_id);
                        let mut uid = 0;
                        let _ = fix.mutate(|f| {
                            let received_at = req.date.unwrap_or_else(|| f.delivery_anchor());
                            let id = f.mint_email_id();
                            let mut email = crate::fixture::Email::from_raw_rfc822(
                                id.clone(),
                                target.account_id.clone(),
                                None,
                                vec![target.fixture_id.clone()],
                                keywords_settable(&req.flags, &target.rights),
                                received_at,
                                message,
                            );
                            if let Some(thread) = f.reply_thread(&email) {
                                email.thread_id = thread;
                            }
                            f.emails.push(email);
                            uid = f.assign_uid(&target.fixture_id, id.clone());
                            crate::fixture::MutationDiff {
                                email_created: vec![id.clone()],
                                ..Default::default()
                            }
                        });
                        Ok(if holds(&target.rights, "r") {
                            format!("[APPENDUID {uidvalidity} {uid}] ")
                        } else {
                            String::new()
                        })
                    }
                };
                // Include an append to the selected mailbox in EXISTS
                // before its tagged APPENDUID, after the full literal.
                (self.pending_updates(&fix, UpdatePoint::Flush), outcome)
            })
        };
        let Some((updates, outcome)) = snapshot else {
            return self.bye_stale_selection().await;
        };
        self.emit_updates(updates).await?;
        match outcome {
            Ok(code) => {
                self.write_line(&format!("{tag} OK {code}APPEND completed"))
                    .await
            }
            Err(tail) => self.write_line(&format!("{tag} {tail}")).await,
        }
    }

    /// The MOVE capability enables `UID MOVE <set> <mailbox>` (RFC 6851
    /// Section 3). It moves each matched message from the selected
    /// mailbox into the target:
    /// it gains the target mailbox (with a fresh UID via
    /// `Fixture::assign_uid`) and loses the source mailbox (its source
    /// slot retired via `retire_uid`, never reused - RFC 3501 Section
    /// 2.3.1.1 UID stability), so a resync reflects the move. Emits the
    /// RFC 6851 untagged expunge report - `* VANISHED <uids>` when the
    /// connection has `ENABLE QRESYNC`d, else `* N EXPUNGE`
    /// highest-sequence-first - preceded by an untagged
    /// `* OK [COPYUID ...]` and followed by a tagged OK carrying
    /// `[HIGHESTMODSEQ n]` (RFC 6851 Sections 4.3 / 4.4, RFC 9051
    /// Section 6.4.8).
    ///
    /// The client prefers `UID MOVE` whenever the server advertises the
    /// `MOVE` capability; otherwise it falls back
    /// to COPY + STORE `\Deleted` + UID EXPUNGE, but only when UIDPLUS
    /// is advertised. Returns `NO [TRYCREATE]` when the target does not
    /// resolve.
    async fn cmd_uid_move(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !matches!(self.state, State::Selected) {
            return self
                .write_line(&format!("{tag} BAD UID MOVE requires SELECT first"))
                .await;
        }
        let (uid_set_str, target_raw) = match split_after_set(args) {
            Some(p) => p,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID MOVE expects <set> <mailbox>"))
                    .await;
            }
        };
        let set = match parse_uid_set(uid_set_str) {
            Some(s) => s,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID MOVE bad sequence-set"))
                    .await;
            }
        };
        let target_name = match parse_mailbox_operand(target_raw) {
            Some(n) => n,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID MOVE expects \"mailbox\""))
                    .await;
            }
        };
        let selected_id = self.selected_id();

        // Collected for the wire report: `(src_uid, dst_uid)` pairs in
        // ascending source-uid order (COPYUID's two lists correspond
        // positionally), plus the expunged sequence numbers.
        let mut src_uids: Vec<u32> = Vec::new();
        let mut dst_uids: Vec<u32> = Vec::new();
        let mut expunged_seqs: Vec<u32> = Vec::new();
        // COPYUID names the DESTINATION's UIDVALIDITY (RFC 4315 3).
        let mut dst_uidvalidity: u32 = 1;
        let mut target_rights = String::new();

        let acct = self.effective_account().to_string();
        let Some(((), hms)) = self
            .uid_write(tag, |conn, fix| {
                let target = copy_move_target(
                    fix,
                    &conn.account_id,
                    &selected_id,
                    &target_name,
                    "UID MOVE",
                    Some(&|needed: &str| conn.selection_write_refusal(fix, "UID MOVE", needed)),
                )?;
                if target.fixture_id == selected_id {
                    return Ok(());
                }
                let target_id = target.fixture_id;
                let target_account = target.account_id;
                let cross_owner = target_account != acct;
                target_rights = target.rights;
                dst_uidvalidity = fix.imap_uidvalidity(&target_id);
                // `(seq, uid, id)` from the shared live view, already
                // ascending by uid, so the COPYUID source / dest
                // lists line up.
                let matched = matched_messages(fix, &acct, &selected_id, &set);
                let _ = fix.mutate(|f| {
                    let mut diff = crate::fixture::MutationDiff::default();
                    for (seq, uid, id) in &matched {
                        let Some(idx) = f.emails.iter().position(|e| &e.id == id) else {
                            continue;
                        };
                        if cross_owner {
                            // A new message in the target's account;
                            // the source then leaves the selected
                            // mailbox as an expunge would, destroyed
                            // when that was its last membership.
                            let source = f.emails[idx].clone();
                            let (new_id, dst) = mint_cross_account_copy(
                                f,
                                &source,
                                &target_account,
                                &target_id,
                                &target_rights,
                            );
                            diff.email_created.push(new_id);
                            f.emails[idx].mailbox_ids.retain(|m| m != &selected_id);
                            f.retire_uid(&selected_id, id);
                            if f.emails[idx].mailbox_ids.is_empty() {
                                let owner = f.emails[idx].account_id.clone();
                                f.emails.remove(idx);
                                diff.email_destroyed.push(id.clone());
                                diff.email_destroyed_accounts.push(owner);
                            } else {
                                diff.email_updated.push(id.clone());
                            }
                            src_uids.push(*uid);
                            dst_uids.push(dst);
                            expunged_seqs.push(*seq);
                            continue;
                        }
                        // Gain the target before dropping the source
                        // so the message is never momentarily
                        // folder-less. A message already in the
                        // target keeps the UID it holds there: a
                        // second slot would make one email two
                        // messages of the target, and `retire_uid`
                        // only ever clears one of them.
                        let dst = if f.emails[idx].mailbox_ids.iter().any(|m| m == &target_id) {
                            f.live_uid(&target_id, id)
                                .unwrap_or_else(|| f.assign_uid(&target_id, id.clone()))
                        } else {
                            f.emails[idx].mailbox_ids.push(target_id.clone());
                            f.assign_uid(&target_id, id.clone())
                        };
                        f.emails[idx].mailbox_ids.retain(|m| m != &selected_id);
                        f.retire_uid(&selected_id, id);
                        src_uids.push(*uid);
                        dst_uids.push(dst);
                        expunged_seqs.push(*seq);
                        diff.email_updated.push(id.clone());
                    }
                    diff
                });
                Ok(())
            })
            .await?
        else {
            return Ok(());
        };

        // COPYUID goes in an UNTAGGED OK sent BEFORE the expunge report
        // (RFC 9051 section 6.4.8 requires it; RFC 6851 section 4.3
        // advises it): the client learns the destination UIDs before it
        // is told the sources are gone. Unlike UID COPY, whose tagged OK
        // carries it. Destination incarnation's UIDVALIDITY; none when
        // nothing moved or the target is not selectable by the viewer.
        let moved = !src_uids.is_empty();
        self.note_removed(&src_uids);
        let pairs: Vec<(u32, u32)> = src_uids.iter().copied().zip(dst_uids).collect();
        let code = copyuid_code(dst_uidvalidity, &pairs, &target_rights);
        if !code.is_empty() {
            self.write_line(&format!("* OK {code}Moved")).await?;
        }

        // Untagged expunge report (RFC 6851 Section 3): VANISHED when
        // QRESYNC is enabled (RFC 7162 Section 3.2.10), else EXPUNGE
        // highest-sequence-first so earlier (higher) removals never
        // renumber the ones still to come.
        if self.qresync_enabled {
            if moved {
                let mut uids = src_uids;
                uids.sort_unstable();
                self.write_line(&format!("* VANISHED {}", format_uid_ranges(&uids)))
                    .await?;
            }
        } else {
            expunged_seqs.sort_by_key(|s| std::cmp::Reverse(*s));
            for seq in &expunged_seqs {
                self.write_line(&format!("* {seq} EXPUNGE")).await?;
            }
        }

        // RFC 6851 section 4.4: a server that stores mod-sequences (we
        // advertise CONDSTORE) sends the source mailbox's updated
        // HIGHESTMODSEQ once anything moved. The source is the
        // selection's owner, which `effective_account` names.
        if moved {
            return self
                .write_line(&format!(
                    "{tag} OK [HIGHESTMODSEQ {hms}] UID MOVE completed"
                ))
                .await;
        }
        self.write_line(&format!("{tag} OK UID MOVE completed"))
            .await
    }

    /// `UID EXPUNGE <set>` - per RFC 4315. Removes every matched
    /// email that carries the `\Deleted` flag from the *current*
    /// mailbox. Emits one `* <seq> EXPUNGE` per removed message,
    /// in descending sequence-number order so the wire is correct
    /// without per-line renumbering (each emission targets the
    /// then-highest-known sequence, so already-emitted entries do
    /// not shift). When the email no longer belongs to any mailbox
    /// after the operation, it is destroyed entirely; otherwise
    /// it survives in its other mailboxes.
    async fn cmd_uid_expunge(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        if !matches!(self.state, State::Selected) {
            return self
                .write_line(&format!("{tag} BAD UID EXPUNGE requires SELECT first"))
                .await;
        }
        let set = match parse_uid_set(args.trim()) {
            Some(s) => s,
            None => {
                return self
                    .write_line(&format!("{tag} BAD UID EXPUNGE bad sequence-set"))
                    .await;
            }
        };
        let Some((expunged_seqs, hms)) = self
            .uid_write(tag, |conn, fix| {
                if let Some(tail) = conn.selection_write_refusal(fix, "UID EXPUNGE", "e") {
                    return Err(tail);
                }
                Ok(conn.expunge_deleted(fix, Some(&set)))
            })
            .await?
        else {
            return Ok(());
        };
        let removed: Vec<u32> = expunged_seqs.iter().map(|(_, uid)| *uid).collect();
        self.note_removed(&removed);

        if self.qresync_enabled {
            // RFC 7162 3.2.10: once QRESYNC is enabled the server MUST
            // report expunges as `* VANISHED <uids>`, never `* n EXPUNGE`.
            let mut uids: Vec<u32> = expunged_seqs.iter().map(|(_, uid)| *uid).collect();
            uids.sort_unstable();
            if !uids.is_empty() {
                self.write_line(&format!("* VANISHED {}", format_uid_ranges(&uids)))
                    .await?;
            }
            // RFC 7162 3.2.9: with QRESYNC enabled, an expunge that
            // removed anything reports the updated HIGHESTMODSEQ on the
            // tagged OK (the same account-wide value UID MOVE sends).
            if !uids.is_empty() {
                return self
                    .write_line(&format!(
                        "{tag} OK [HIGHESTMODSEQ {hms}] UID EXPUNGE completed"
                    ))
                    .await;
            }
        } else {
            for (seq, _uid) in expunged_seqs {
                self.write_line(&format!("* {seq} EXPUNGE")).await?;
            }
        }
        self.write_line(&format!("{tag} OK UID EXPUNGE completed"))
            .await
    }

    /// Remove marked messages in one transition. CLOSE covers the whole
    /// live mailbox. UID EXPUNGE restricts it and reports (seq, uid) in
    /// descending sequence order so earlier positions stay valid.
    fn expunge_deleted(&self, fix: &mut Fixture, set: Option<&UidSet>) -> Vec<(u32, u32)> {
        let sel = self.selection.as_ref().expect("expunge requires SELECT");
        let mailbox = &sel.mailbox_id;
        let live = mailbox_messages(fix, &sel.owner, mailbox);
        let set = set.map(|set| {
            let last = live
                .last()
                .map_or_else(|| fix.uidnext(mailbox), |(uid, _)| *uid);
            set.resolve(last)
        });
        let victims: Vec<_> = live
            .into_iter()
            .enumerate()
            .rev()
            .filter(|(_, (uid, email))| {
                set.as_ref().is_none_or(|set| set.matches(*uid))
                    && has_keyword(email, IMAP_DELETED_KEYWORD)
            })
            .map(|(i, (uid, email))| {
                let seq = u32::try_from(i + 1).expect("seq fits in u32");
                (seq, uid, email.id.clone())
            })
            .collect();
        if victims.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::with_capacity(victims.len());
        let _ = fix.mutate(|f| {
            let mut diff = crate::fixture::MutationDiff::default();
            for (seq, uid, id) in victims {
                let idx = f
                    .emails
                    .iter()
                    .position(|e| e.id == id)
                    .expect("live message");
                f.emails[idx].mailbox_ids.retain(|m| m != mailbox);
                f.retire_uid(mailbox, &id);
                if f.emails[idx].mailbox_ids.is_empty() {
                    let email = f.emails.remove(idx);
                    diff.email_destroyed.push(id);
                    diff.email_destroyed_accounts.push(email.account_id);
                } else {
                    diff.email_updated.push(id);
                }
                removed.push((seq, uid));
            }
            diff
        });
        removed
    }

    async fn cmd_uid_search(&mut self, tag: &str, args: &str) -> std::io::Result<()> {
        let selected_id = self.selected_id();
        // Parse first (no fixture access); the BAD-criteria branch
        // returns through `.await` and we must not hold the read
        // guard across that.
        let matches = match parse_uid_search(args) {
            Ok(m) => m,
            Err(SearchRefusal::Bad) => {
                return self
                    .write_line(&format!("{tag} BAD UID SEARCH unsupported criteria"))
                    .await;
            }
            Err(SearchRefusal::BadCharset) => {
                return self
                    .write_line(&format!(
                        "{tag} NO [BADCHARSET (US-ASCII UTF-8)] UID SEARCH charset not supported"
                    ))
                    .await;
            }
        };
        let point = if matches.iter().any(SearchKey::uses_sequence_numbers) {
            UpdatePoint::SequenceSearch
        } else {
            UpdatePoint::UidRead
        };
        let snapshot = {
            let fix = self.fix_read();
            (!self.selection_is_stale(&fix)).then(|| {
                let acct = self.effective_account();
                let updates = self.pending_updates(&fix, point);
                let view = self.uid_read_view(&updates);
                let live = mailbox_messages(&fix, acct, &selected_id);
                let last_uid = live
                    .last()
                    .map_or_else(|| fix.uidnext(&selected_id), |(uid, _)| *uid);
                let last_seq = u32::try_from(view.uids.len()).expect("seq fits in u32");
                let keys: Vec<_> = matches
                    .iter()
                    .map(|k| k.resolve(last_uid, last_seq))
                    .collect();
                let hits: Vec<_> = view
                    .numbered(live)
                    .filter_map(|(seq, uid, email)| {
                        let mut msg = SearchMsg {
                            seq,
                            uid,
                            email,
                            rendered: None,
                        };
                        keys.iter().all(|k| k.matches(&mut msg)).then_some(uid)
                    })
                    .collect();
                (updates, hits)
            })
        };
        let Some((updates, hits)) = snapshot else {
            return self.bye_stale_selection().await;
        };
        self.emit_updates(updates).await?;

        let line = if hits.is_empty() {
            "* SEARCH".to_string()
        } else {
            let mut s = String::from("* SEARCH");
            for u in &hits {
                s.push(' ');
                s.push_str(&u.to_string());
            }
            s
        };
        self.write_line(&line).await?;
        self.write_line(&format!("{tag} OK UID SEARCH completed"))
            .await
    }
}

// ── Mailbox projection ──────────────────────────────────────────────

/// IMAP wire view of a fixture mailbox.
#[derive(Debug)]
struct ListEntry {
    /// The fixture mailbox id this entry came from. Used to look up
    /// counts.
    fixture_id: String,
    /// Wire-visible path, including parent chain joined by `/`. Inbox
    /// is forced to `INBOX` (uppercase) regardless of fixture casing.
    path: String,
    /// IMAP attributes (e.g. `\Inbox`, `\Sent`). Each entry already
    /// includes the leading backslash.
    attributes: Vec<String>,
}

/// A mailbox name resolved for SELECT / STATUS / MYRIGHTS / GETACL /
/// a COPY or MOVE target. Covers both
/// personal mailboxes (owned by the authenticated account) and shared
/// folders reached through the `#user/...` namespace.
struct ResolvedMailbox {
    /// Owning account - the one whose messages the mailbox holds.
    account_id: String,
    fixture_id: String,
    /// Canonical wire path (`INBOX`, or `#user/<owner>/<path>`).
    path: String,
    /// Rights the authenticated account holds on it.
    rights: String,
}

/// One shared folder visible to a viewer account through the
/// other-users namespace. Parallel to [`ListEntry`] but carries the
/// owning account and the viewer's rights.
struct SharedListEntry {
    fixture_id: String,
    owner_account_id: String,
    /// `#user/<owner-name>/<owner-path>` wire path.
    path: String,
    attributes: Vec<String>,
    rights: String,
}

/// Enumerate the mailboxes other accounts have shared with `viewer`,
/// projected into the `#user/<owner>/<path>` other-users namespace.
/// Driven by the fixture `[[acl]]` grants whose `identifier` is the
/// viewer; the owner segment is the owning account's `name`, and the
/// mailbox path is its own personal path (so a shared INBOX surfaces
/// as `#user/<owner>/INBOX`).
fn list_shared_mailboxes(fixture: &Fixture, viewer: &str) -> Vec<SharedListEntry> {
    let mut out = Vec::new();
    for grant in fixture.acls_for_viewer(viewer) {
        let Some(mailbox) = fixture.mailbox_by_id(&grant.mailbox_id) else {
            continue;
        };
        let owner_account_id = mailbox.account_id.clone();
        let owner_name = fixture
            .account(&owner_account_id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| owner_account_id.clone());
        // The owner's personal path for this mailbox (INBOX, Work/X, ...).
        let owner_entries = list_mailboxes(fixture, &owner_account_id);
        let Some(owner_entry) = owner_entries
            .into_iter()
            .find(|e| e.fixture_id == grant.mailbox_id)
        else {
            continue;
        };
        out.push(SharedListEntry {
            fixture_id: grant.mailbox_id.clone(),
            owner_account_id,
            path: format!(
                "{SHARED_NAMESPACE_PREFIX}{}/{}",
                crate::mailbox_tree::encode_component(&owner_name),
                owner_entry.path
            ),
            attributes: owner_entry.attributes,
            rights: grant.rights.clone(),
        });
    }
    out
}

/// Whether `path` names an existing other-user mailbox, irrespective of the
/// viewer's current ACL. SELECT uses this after normal shared resolution
/// failed so a revoked grant returns the permission-shaped NOPERM response
/// instead of pretending the known mailbox never existed.
fn shared_mailbox_path_exists(fixture: &Fixture, viewer: &str, path: &str) -> bool {
    let Some(rest) = shared_namespace_path(path) else {
        return false;
    };
    fixture.accounts.iter().any(|account| {
        if account.id == viewer {
            return false;
        }
        // Owner segment matched ASCII-case-insensitively, as the
        // accessible-path lookup in `resolve_mailbox_in` matches the
        // whole path: a case variant that resolved before a revoke must
        // still read as a known mailbox after it.
        let owner = format!("{}/", crate::mailbox_tree::encode_component(&account.name));
        let Some(owner_path) = rest
            .get(..owner.len())
            .filter(|head| head.eq_ignore_ascii_case(&owner))
            .map(|_| &rest[owner.len()..])
        else {
            return false;
        };
        list_mailboxes(fixture, &account.id)
            .into_iter()
            .any(|entry| entry.path.eq_ignore_ascii_case(owner_path))
    })
}

fn shared_namespace_path(path: &str) -> Option<&str> {
    let (prefix, rest) = path.split_at_checked(SHARED_NAMESPACE_PREFIX.len())?;
    prefix
        .eq_ignore_ascii_case(SHARED_NAMESPACE_PREFIX)
        .then_some(rest)
}

fn list_mailboxes(fixture: &Fixture, account_id: &str) -> Vec<ListEntry> {
    let mut paths = crate::mailbox_tree::imap_paths(fixture.mailboxes_for(account_id))
        .expect("live mailbox tree is valid");
    fixture
        .mailboxes_for(account_id)
        .map(|m| ListEntry {
            fixture_id: m.id.clone(),
            path: paths
                .remove(m.id.as_str())
                .expect("every mailbox has a path"),
            attributes: role_attributes(m.role),
        })
        .collect()
}

fn new_imap_mailbox(
    id: String,
    account_id: &str,
    name: String,
    parent_id: Option<String>,
) -> Mailbox {
    Mailbox {
        id,
        account_id: account_id.to_string(),
        name,
        role: None,
        parent_id,
        sort_order: None,
        is_subscribed: true,
    }
}

/// Move INBOX memberships in source UID order so the new mailbox
/// preserves message sequence order and allocates its own UID slots.
fn rename_inbox(
    fixture: &mut Fixture,
    account_id: &str,
    inbox_id: &str,
    name: String,
    parent_id: Option<String>,
) -> Result<(), String> {
    let moved_ids: Vec<String> = mailbox_messages(fixture, account_id, inbox_id)
        .into_iter()
        .map(|(_, email)| email.id.clone())
        .collect();
    let saved_seq = fixture.synthetic_mailbox_seq;
    let new_id = fixture.mint_mailbox_id();
    let mut mailboxes = fixture.mailboxes.clone();
    mailboxes.push(new_imap_mailbox(
        new_id.clone(),
        account_id,
        name,
        parent_id,
    ));
    let diff = crate::fixture::MutationDiff {
        mailbox_created: vec![new_id.clone()],
        email_updated: moved_ids.clone(),
        ..Default::default()
    };
    if let Err(reason) = fixture.check_mailbox_edit(&mailboxes, &diff) {
        fixture.synthetic_mailbox_seq = saved_seq;
        return Err(reason);
    }
    fixture.mutate(|f| {
        f.mailboxes = mailboxes;
        for email in f.emails.iter_mut().filter(|e| e.account_id == account_id) {
            if let Some(membership) = email
                .mailbox_ids
                .iter_mut()
                .find(|id| id.as_str() == inbox_id)
            {
                membership.clone_from(&new_id);
            }
        }
        for id in &moved_ids {
            f.assign_uid(&new_id, id.clone());
            f.retire_uid(inbox_id, id);
        }
        diff
    });
    Ok(())
}

fn mailbox_destination(
    entries: &[ListEntry],
    path: &str,
) -> Result<(Option<String>, String), String> {
    if entries.iter().any(|e| e.path.eq_ignore_ascii_case(path)) {
        return Err(format!("target {} already exists", quote_mailbox(path)));
    }
    let (parent, wire_leaf) = path
        .rsplit_once('/')
        .map_or((None, path), |(parent, leaf)| (Some(parent), leaf));
    let leaf = crate::mailbox_tree::decode_imap_leaf(wire_leaf, parent.is_none())
        .ok_or_else(|| format!("invalid mailbox name {}", quote_mailbox(path)))?;
    let parent = parent
        .map(|parent| {
            entries
                .iter()
                .find(|e| e.path.eq_ignore_ascii_case(parent))
                .map(|entry| entry.fixture_id.clone())
                .ok_or_else(|| format!("unknown parent for {}", quote_mailbox(path)))
        })
        .transpose()?;
    Ok((parent, leaf))
}

fn role_attributes(role: Option<Role>) -> Vec<String> {
    match role {
        Some(Role::Inbox) => vec!["\\Inbox".to_string()],
        Some(Role::Archive) => vec!["\\Archive".to_string()],
        Some(Role::Drafts) => vec!["\\Drafts".to_string()],
        Some(Role::Sent) => vec!["\\Sent".to_string()],
        Some(Role::Trash) => vec!["\\Trash".to_string()],
        Some(Role::Junk) => vec!["\\Junk".to_string()],
        Some(Role::Important) => vec!["\\Important".to_string()],
        None => vec![],
    }
}

#[derive(Debug)]
struct Counts {
    exists: u64,
    unseen: u64,
    uidnext: u64,
}

/// Live (uid, email) pairs in UID order. Their one-based positions
/// give sequence numbers after announcing pending membership changes.
/// A sequence-number SEARCH uses the same live candidates but numbers
/// them in the announced map, which can still contain removed slots.
///
/// UIDs come from `Fixture::mailbox_uid_history`: the slot index plus
/// one is the IMAP UID, never reused. A slot counts only if it holds
/// an email that is live in `account_id` (the selection's owner, i.e.
/// `effective_account()`) AND still lists `mailbox_id` in its
/// `mailbox_ids`; retired (`None`) slots and any slot failing either
/// test are skipped before sequence numbers are assigned. Live email
/// lookups go through a one-shot `id -> &Email` map so a big mailbox
/// doesn't go quadratic.
fn mailbox_messages<'a>(
    fixture: &'a Fixture,
    account_id: &'a str,
    mailbox_id: &str,
) -> Vec<(u32, &'a Email)> {
    let by_id: HashMap<&str, &Email> = fixture
        .emails_for(account_id)
        .map(|e| (e.id.as_str(), e))
        .collect();
    fixture
        .uid_history(mailbox_id)
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| {
            slot.as_deref().and_then(|id| {
                by_id
                    .get(id)
                    .filter(|e| e.mailbox_ids.iter().any(|m| m == mailbox_id))
                    .map(|e| {
                        let uid = u32::try_from(i + 1).expect("uid fits in u32");
                        (uid, *e)
                    })
            })
        })
        .collect()
}

/// Whether `held` carries every RFC 4314 right letter in `needed`.
fn holds(held: &str, needed: &str) -> bool {
    needed.chars().all(|c| held.contains(c))
}

/// Resolve a mailbox name - personal (`INBOX`, `Work/Reports`) or
/// shared (`#user/<owner>/<path>`) - for `viewer` to the owning
/// account, the fixture mailbox id, the canonical wire path, and the
/// rights `viewer` holds on it. `None` when the name doesn't resolve or
/// the viewer has no access (no ACL grant on a shared folder); callers
/// that must tell those two apart ask [`shared_mailbox_path_exists`].
/// A free function over `&Fixture` so COPY / MOVE can resolve inside
/// the write guard their mutation runs under.
fn resolve_mailbox_in(fix: &Fixture, viewer: &str, name: &str) -> Option<ResolvedMailbox> {
    if shared_namespace_path(name).is_some() {
        let entry = list_shared_mailboxes(fix, viewer)
            .into_iter()
            .find(|s| s.path.eq_ignore_ascii_case(name))?;
        Some(ResolvedMailbox {
            account_id: entry.owner_account_id,
            fixture_id: entry.fixture_id,
            path: entry.path,
            rights: entry.rights,
        })
    } else {
        let entry = list_mailboxes(fix, viewer)
            .into_iter()
            .find(|e| e.path.eq_ignore_ascii_case(name))?;
        Some(ResolvedMailbox {
            account_id: viewer.to_string(),
            fixture_id: entry.fixture_id,
            path: entry.path,
            rights: OWNER_RIGHTS.to_string(),
        })
    }
}

/// Resolve a mailbox a command is about to READ - SELECT, EXAMINE,
/// STATUS - and require the read right `r` on it (RFC 4314 section 4:
/// all three need `r`; a grant such as `lte` lists and resolves but does
/// not open). Returns the tagged-response tail to refuse with:
///
/// - a shared path naming a real mailbox the viewer holds no grant on
///   (typically one whose grant was revoked after discovery) is
///   `NO [NOPERM] <verb> access revoked`, never an unqualified NO:
///   the client maps NOPERM on a previously shared scope to ScopeRevoked,
///   which disables only that scope. A bare NO has no permission code;
/// - a grant without `r` is `NO [NOPERM]` naming the missing right;
/// - anything else unresolvable is `NO <verb> unknown mailbox`.
fn open_for_read(
    fix: &Fixture,
    viewer: &str,
    name: &str,
    verb: &str,
) -> Result<ResolvedMailbox, String> {
    let Some(resolved) = resolve_mailbox_in(fix, viewer, name) else {
        if shared_mailbox_path_exists(fix, viewer, name) {
            return Err(format!("NO [NOPERM] {verb} access revoked"));
        }
        return Err(format!("NO {verb} unknown mailbox"));
    };
    if !holds(&resolved.rights, "r") {
        return Err(format!(
            "NO [NOPERM] {verb} requires the read right (requires \"r\", holds {:?})",
            resolved.rights
        ));
    }
    Ok(resolved)
}

/// The source-side write gate `copy_move_target` runs for a MOVE: given
/// the rights the move needs on the source, the refusal tail, if any.
type MoveGate<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// Resolve and authorise a `UID COPY` / `UID MOVE` target, under the
/// caller's write guard, returning the target's fixture id or the whole
/// tagged-response tail to refuse with. The checks, in order:
///
/// 1. The name resolves in the viewer's personal namespace or its
///    other-users (`#user/<owner>/...`) namespace. A shared path naming
///    a real mailbox whose grant is gone is `NOPERM` (as on SELECT); an
///    unknown name is `TRYCREATE`.
/// 2. Source, MOVE only, through `move_gate` (the caller's
///    `Conn::selection_write_refusal`, so MOVE shares the one write gate
///    STORE and EXPUNGE use): refused on an EXAMINE selection, and
///    needing `t` + `e` on the source (RFC 6851 section 4.2: the union of
///    the STORE `\Deleted`, COPY and EXPUNGE rights), read live. COPY
///    passes `None`: it writes only the target, so it is legal from an
///    EXAMINE selection and needs nothing beyond it on the source.
/// 3. Destination rights: `i` (RFC 4314 section 4 puts COPY's insert
///    right on the destination, not the source).
///
/// The owner is not a check: a target owned by the selection's owner is
/// a plain in-account membership add, and one owned by another account
/// gets a new message minted in that account (see
/// [`mint_cross_account_copy`]). The caller decides which by comparing
/// the returned `account_id` with the selection's owner.
///
/// MOVE into the selected mailbox itself is a no-op the caller accepts;
/// RFC 6851 section 3.3 allows it whenever COPY there would be, so it
/// needs `i` on the target but not the source's `t` / `e` (an EXAMINE
/// selection still refuses it: MOVE is a write verb on the source).
fn copy_move_target(
    fix: &Fixture,
    viewer: &str,
    selected_id: &str,
    target_name: &str,
    verb: &str,
    move_gate: Option<&MoveGate<'_>>,
) -> Result<ResolvedMailbox, String> {
    let Some(target) = resolve_mailbox_in(fix, viewer, target_name) else {
        if shared_mailbox_path_exists(fix, viewer, target_name) {
            return Err(format!(
                "NO [NOPERM] {verb} target {} access revoked",
                quote_mailbox(target_name)
            ));
        }
        return Err(format!(
            "NO [TRYCREATE] unknown mailbox {}",
            quote_mailbox(target_name)
        ));
    };
    if let Some(gate) = move_gate {
        let needed = if target.fixture_id == selected_id {
            ""
        } else {
            "te"
        };
        if let Some(tail) = gate(needed) {
            return Err(tail);
        }
    }
    if !holds(&target.rights, "i") {
        return Err(format!(
            "NO [NOPERM] {verb} not permitted on the target folder (requires \"i\", holds {:?})",
            target.rights
        ));
    }
    Ok(target)
}

/// The `[COPYUID ...] ` response code (with its trailing space) a
/// successful `UID COPY` puts before its tagged text (and `UID MOVE`
/// before the text of its untagged pre-expunge OK), or
/// the empty string when there is none to send. `pairs` are
/// `(source uid, destination uid)` in ascending source order; RFC 4315
/// section 3 lists them positionally. None is sent when no message
/// gained a destination UID, nor when the viewer's `target_rights` lack
/// `r`: RFC 4315 section 3 (and RFC 9051 section 6.4.7, as a MUST NOT)
/// withholds COPYUID from a client that could not SELECT the target.
fn copyuid_code(uidvalidity: u32, pairs: &[(u32, u32)], target_rights: &str) -> String {
    if pairs.is_empty() || !holds(target_rights, "r") {
        return String::new();
    }
    let join = |f: fn(&(u32, u32)) -> u32| {
        pairs
            .iter()
            .map(|p| f(p).to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "[COPYUID {uidvalidity} {} {}] ",
        join(|p| p.0),
        join(|p| p.1)
    )
}

/// The keywords a NEW message created in a folder where the caller holds
/// `rights` may carry (RFC 4314 section 4: COPY and APPEND set only the
/// flags the caller could STORE there). Each keyword is canonicalised
/// first (`\Seen` and `$seen` are one flag to [`flag_right`]), `\Recent`
/// is session state and never stored, and duplicates collapse.
fn keywords_settable<S: AsRef<str>>(keywords: &[S], rights: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in keywords {
        let canonical = imap_flag_to_keyword(k.as_ref());
        if canonical.eq_ignore_ascii_case("\\Recent") || canonical.eq_ignore_ascii_case("$recent") {
            continue;
        }
        if rights.contains(flag_right(&canonical)) && !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

/// A COPY / MOVE whose target is owned by another account than the
/// selection's owner - a shared `#user/<owner>/...` selection copied into
/// the borrower's own mailbox (a client's bulk move out of a shared
/// folder), or a personal selection copied into someone else's shared
/// folder. A fixture `Email` belongs to exactly one account, so a
/// membership add would build an email straddling two; instead the copy
/// is a NEW message in the target account, as real IMAP makes it: a
/// fresh never-reissued id, the source's content and INTERNALDATE, the
/// keywords the caller may set on the target ([`keywords_settable`]),
/// threaded within the target account ([`Fixture::reply_thread`], else
/// its own thread), and attachment blob ids prefixed with the new id so
/// an account-wide blob lookup in the target (JMAP download) cannot land
/// on another message's bytes. Multipart boundaries derive from content,
/// so the new ids do not change the message bytes.
///
/// Within one owner a copy stays a membership add on the same `Email`,
/// whose flags are therefore shared by every mailbox holding it - the
/// Gmail-shaped model JMAP keywords and Gmail labels project. That is a
/// deliberate departure from IMAP COPY (which makes an independent
/// message, whose flags RFC 4314 filters by the target's rights): the
/// owner boundary is the one place the mock creates a new message,
/// because it is the one place a membership add cannot be represented.
///
/// Returns the new email id and its UID in `target_id`. Runs inside the
/// caller's `Fixture::mutate`; the caller records `email_created`.
fn mint_cross_account_copy(
    f: &mut Fixture,
    source: &Email,
    target_account: &str,
    target_id: &str,
    target_rights: &str,
) -> (String, u32) {
    let id = f.mint_email_id();
    let mut copy = source.clone();
    copy.id = id.clone();
    copy.import_blob_id = None;
    // The copy is a Graph item of its own, not the source's.
    copy.graph_id = None;
    copy.account_id = target_account.to_string();
    copy.mailbox_ids = vec![target_id.to_string()];
    copy.keywords = keywords_settable(&source.keywords, target_rights);
    // Fixture-authored blob ids are arbitrary, so the prefixed id is
    // checked against the target account's blobs and suffixed until it
    // is free.
    for i in 0..copy.attachments.len() {
        let candidate = {
            let base = format!("{id}-{}", copy.attachments[i].blob_id);
            let taken = |candidate: &str| {
                f.emails_for(target_account)
                    .flat_map(|e| e.attachments.iter())
                    .chain(copy.attachments[..i].iter())
                    .any(|a| a.blob_id == candidate)
            };
            let mut candidate = base.clone();
            let mut n = 1;
            while taken(&candidate) {
                n += 1;
                candidate = format!("{base}-{n}");
            }
            candidate
        };
        copy.attachments[i].blob_id = candidate;
    }
    copy.thread_id = id.clone();
    if let Some(thread) = f.reply_thread(&copy) {
        copy.thread_id = thread;
    }
    f.emails.push(copy);
    let uid = f.assign_uid(target_id, id.clone());
    (id, uid)
}

/// `(seq, uid, email_id)` for every message of [`mailbox_messages`]
/// whose UID is in `set`, ascending. Owned ids, so a mutating command
/// can compute its targets and then take `Fixture::mutate`.
fn matched_messages(
    fixture: &Fixture,
    account_id: &str,
    mailbox_id: &str,
    set: &UidSet,
) -> Vec<(u32, u32, String)> {
    let set = set.resolve_in(fixture, account_id, mailbox_id);
    mailbox_messages(fixture, account_id, mailbox_id)
        .into_iter()
        .enumerate()
        .filter(|(_, (uid, _))| set.matches(*uid))
        .map(|(i, (uid, email))| {
            let seq = u32::try_from(i + 1).expect("seq fits in u32");
            (seq, uid, email.id.clone())
        })
        .collect()
}

/// One `* <seq> FETCH (UID u FLAGS (..)[ MODSEQ (m)])` line reporting a
/// message's flags, the shape every unsolicited flag report takes
/// (QRESYNC SELECT, command boundaries, IDLE). MODSEQ rides along once
/// CONDSTORE is enabled (RFC 7162 3.2.4).
fn flags_fetch_line(seq: u32, uid: u32, modseq: u64, email: &Email, with_modseq: bool) -> String {
    let attrs: &[FetchAttr] = if with_modseq {
        &[FetchAttr::Uid, FetchAttr::Flags, FetchAttr::ModSeq]
    } else {
        &[FetchAttr::Uid, FetchAttr::Flags]
    };
    String::from_utf8(fetch_response_line(seq, uid, modseq, email, attrs, false))
        .expect("flag responses contain only text")
}

/// How a command uses the selected mailbox snapshot.
#[derive(Clone, Copy)]
enum UpdatePoint {
    /// NOOP, STATUS and other commands without numbered rows.
    Poll,
    UidRead,
    SequenceSearch,
    /// IDLE, UID writes and APPEND always deliver pending updates.
    Flush,
}

/// What the live mailbox holds that a session view does not know, as
/// [`sync_view`] computes it under one guard.
struct ViewSync {
    /// Temporary numbering only. Do not send or advance the session view.
    silent: bool,
    /// UIDs in the view that are no longer live, with their 1-based
    /// position in the view (the IMAP sequence number).
    removed: Vec<(u32, u32)>,
    /// Live UIDs the view does not hold.
    arrivals: usize,
    /// Flag changes numbered after the membership updates above.
    changed: Vec<String>,
    view: MailboxView,
}

impl MailboxView {
    /// A retired slot cannot match, but it still occupies its announced
    /// position until its removal goes on the wire.
    fn numbered<'a>(
        &self,
        live: Vec<(u32, &'a Email)>,
    ) -> impl Iterator<Item = (u32, u32, &'a Email)> {
        let mut positions = (1u32..).zip(&self.uids);
        live.into_iter().map(move |(uid, email)| {
            let (seq, _) = positions
                .find(|(_, known)| **known == uid)
                .expect("every live UID has a position");
            (seq, uid, email)
        })
    }
}

/// Merge two ascending UID lists. Within an incarnation every arrival
/// sorts after every previously announced UID. A SEARCH containing
/// sequence numbers keeps removed slots, including trailing ones, in
/// the new map (RFC 7162 3.2.10.2). Deferred reads do the same.
fn sync_view(
    fixture: &Fixture,
    sel: &Selection,
    modseq: u64,
    with_modseq: bool,
    defer_removals: bool,
    silent: bool,
) -> ViewSync {
    let live = mailbox_messages(fixture, &sel.owner, &sel.mailbox_id);
    let mut uids = Vec::with_capacity(live.len());
    let mut live = live.into_iter().peekable();
    let mut removed = Vec::new();
    let mut changed = Vec::new();
    let mut deferred = false;
    for (i, &uid) in sel.view.uids.iter().enumerate() {
        if let Some((_, email)) = live.next_if(|(current, _)| *current == uid) {
            uids.push(uid);
            if silent {
                continue;
            }
            let current = fixture.email_modseq(&sel.owner, &email.id);
            if current > sel.view.modseq {
                let seq = u32::try_from(uids.len()).expect("seq fits in u32");
                changed.push(flags_fetch_line(seq, uid, current, email, with_modseq));
            }
        } else if defer_removals {
            deferred = true;
            uids.push(uid);
        } else {
            removed.push((u32::try_from(i + 1).expect("seq fits in u32"), uid));
        }
    }
    let arrivals = live.len();
    uids.extend(live.map(|(uid, _)| uid));
    ViewSync {
        silent,
        removed,
        arrivals,
        changed,
        view: MailboxView {
            uids,
            modseq,
            deferred,
        },
    }
}

/// One pass over the shared live view. It allocates what
/// [`mailbox_messages`] allocates (an id map and the view), deliberately:
/// SELECT / STATUS counts must agree with the numbering every other
/// command uses, and going through the one view is what guarantees it.
fn mailbox_counts(fixture: &Fixture, account_id: &str, mailbox_id: &str) -> Counts {
    let mut exists: u64 = 0;
    let mut unseen: u64 = 0;
    for (_, email) in mailbox_messages(fixture, account_id, mailbox_id) {
        exists += 1;
        if !has_keyword(email, "$seen") {
            unseen += 1;
        }
    }
    Counts {
        exists,
        unseen,
        // UIDNEXT is monotonically increasing across the fixture's
        // lifetime: history.len() + 1 keeps growing even after a
        // delete clears a slot.
        uidnext: u64::from(fixture.uidnext(mailbox_id)),
    }
}

// ── Tiny IMAP-arg parsers ───────────────────────────────────────────

/// Parse exactly one mailbox astring, decoding its wire spelling. Returns
/// `None` on empty input or trailing junk.
fn parse_mailbox_operand(args: &str) -> Option<String> {
    let mut p = AstringParser { s: args, i: 0 };
    let a = p.next_astring()?;
    p.skip_spaces();
    if p.i != p.s.len() {
        return None;
    }
    utf7::decode(&a)
}

fn parse_login_args(args: &str, lenient: bool) -> Option<(String, String)> {
    let mut p = AstringParser { s: args, i: 0 };
    let user = p.read_astring(true)?;
    if lenient && p.eof() {
        return Some((user, String::new()));
    }
    p.require_space()?;
    // Some peers accept an unquoted wildcard in a password. Keep
    // quoted strings, literal framing and the two-argument limit strict.
    let pass = if lenient && !p.peek('"') && !p.peek('{') {
        let atom = p.next_atom()?;
        if !atom
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"{\\".contains(&b))
        {
            return None;
        }
        atom
    } else {
        p.read_astring(true)?
    };
    p.skip_spaces();
    p.eof().then_some((user, pass))
}

/// Parse exactly two astrings (either quoted or atom), returning their
/// raw string contents. Returns `None` on syntax error.
fn parse_two_astrings(args: &str) -> Option<(String, String)> {
    let mut p = AstringParser { s: args, i: 0 };
    let a = p.next_astring()?;
    p.skip_spaces();
    let b = p.next_astring()?;
    p.skip_spaces();
    if p.i != p.s.len() {
        return None;
    }
    Some((a, b))
}

// Both LIST operands are mailbox strings too, even when empty or patterned.
fn parse_two_mailbox_operands(args: &str) -> Option<(String, String)> {
    let (first, second) = parse_two_astrings(args)?;
    Some((utf7::decode(&first)?, utf7::decode(&second)?))
}

#[derive(Debug, PartialEq, Eq)]
enum StatusItem {
    Messages,
    Unseen,
    Recent,
    UidNext,
    UidValidity,
    HighestModSeq,
}

#[derive(Debug)]
struct StatusArgs {
    name: String,
    items: Vec<StatusItem>,
}

fn parse_status_args(args: &str, partial: bool) -> Option<StatusArgs> {
    let mut p = AstringParser { s: args, i: 0 };
    let name = utf7::decode(&p.next_astring()?)?;
    p.require_space()?;
    if !p.consume('(') {
        return None;
    }
    let mut items = Vec::new();
    while !p.consume(')') {
        items.push(match p.next_atom()?.to_ascii_uppercase().as_str() {
            "MESSAGES" => StatusItem::Messages,
            "UNSEEN" => StatusItem::Unseen,
            "RECENT" => StatusItem::Recent,
            "UIDNEXT" => StatusItem::UidNext,
            "UIDVALIDITY" => StatusItem::UidValidity,
            "HIGHESTMODSEQ" => StatusItem::HighestModSeq,
            _ if partial => continue,
            _ => return None,
        });
    }
    p.skip_spaces();
    (partial || (!items.is_empty() && p.eof())).then_some(StatusArgs { name, items })
}

// ── SASL helpers (AUTHENTICATE / account binding) ────────────────────

pub(crate) use crate::b64::decode_sasl as sasl_decode_b64;

/// Extract a bearer token from a SASL XOAUTH2 / OAUTHBEARER blob.
/// Both shapes use `\x01`-separated key=value pairs; we look for the
/// `auth=Bearer <token>` field. Returns None when the blob doesn't
/// carry one (e.g. SASL PLAIN, or a malformed XOAUTH2 payload).
pub(crate) fn sasl_extract_bearer(decoded: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(decoded).ok()?;
    for field in s.split('\x01') {
        if let Some(rest) = field
            .strip_prefix("auth=Bearer ")
            .or_else(|| field.strip_prefix("auth=bearer "))
        {
            let token = rest.trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

/// Extract the username from a SASL PLAIN / LOGIN / XOAUTH2 /
/// OAUTHBEARER response. PLAIN uses `authzid\0user\0pass` (authzid
/// is usually empty). XOAUTH2 / OAUTHBEARER prefix with `user=...`.
/// LOGIN's first round-trip is literally the username; the
/// `AUTHENTICATE LOGIN` handler runs the `Password:` prompt itself.
/// Returns None on malformed bytes; the caller leaves the binding
/// unchanged.
pub(crate) fn sasl_extract_username(mech: &str, decoded: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(decoded).ok()?;
    match mech {
        "PLAIN" => {
            // `authzid\0user\0pass`. authzid may be empty.
            let parts: Vec<&[u8]> = decoded.split(|b| *b == 0).collect();
            if parts.len() >= 3 {
                let user = std::str::from_utf8(parts[1]).ok()?;
                if user.is_empty() {
                    None
                } else {
                    Some(user.to_string())
                }
            } else {
                None
            }
        }
        "XOAUTH2" | "OAUTHBEARER" => {
            for field in s.split('\x01') {
                if let Some(rest) = field.strip_prefix("user=") {
                    let user = rest.trim();
                    if !user.is_empty() {
                        return Some(user.to_string());
                    }
                }
                // OAUTHBEARER uses GS2 header `n,a=<user>,` for the
                // optional authorization identity. Capture it.
                if let Some(rest) = field.strip_prefix("n,a=")
                    && let Some(end) = rest.find(',')
                {
                    let user = &rest[..end];
                    if !user.is_empty() {
                        return Some(user.to_string());
                    }
                }
            }
            None
        }
        "LOGIN" => {
            // The decoded answer to the `Username:` prompt. Drop
            // trailing whitespace.
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => None,
    }
}

/// RFC 4616 PLAIN has exactly three UTF-8 fields. Only the authorization
/// identity may be empty. Bind by authentication identity, even when
/// another field happens to contain text resembling a bearer token.
fn parse_plain_response(encoded: &str, lenient: bool) -> Option<(String, String)> {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

    // Normally require one base64 token, with or without padding.
    // The shared SASL decoder also joins space-separated fragments.
    let decoded = if lenient {
        sasl_decode_b64(encoded)?
    } else if encoded.ends_with('=') {
        STANDARD.decode(encoded).ok()?
    } else {
        STANDARD_NO_PAD.decode(encoded).ok()?
    };
    let (first, rest) = std::str::from_utf8(&decoded).ok()?.split_once('\0')?;
    let (user, pass) = match rest.split_once('\0') {
        Some(pair) => pair,
        // Accept user NUL password without the initial authzid separator.
        None if lenient => (first, rest),
        None => return None,
    };
    if user.is_empty() || (pass.is_empty() && !lenient) || pass.contains('\0') {
        return None;
    }
    Some((user.to_string(), pass.to_string()))
}

/// Read a literal the command reader spliced in (`{n}\r\n` then exactly
/// `n` octets, see [`Conn::read_framed_command`]) starting at byte `at`
/// of `s`. Returns the payload and the index just past it. The reader
/// validated each payload as UTF-8 on its own, so both ends fall on char
/// boundaries; `get` still refuses rather than panics if they do not.
fn take_literal(s: &str, at: usize) -> Option<(&str, usize)> {
    let rest = s.get(at..)?.strip_prefix('{')?;
    let close = rest.find('}')?;
    let digits = &rest[..close];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: usize = digits.parse().ok()?;
    let marker_end = at + 1 + close + 1;
    if !s.get(marker_end..)?.starts_with("\r\n") {
        return None;
    }
    let start = marker_end + 2;
    let end = start.checked_add(n)?;
    Some((s.get(start..end)?, end))
}

/// A parsed `APPEND` (one message).
struct AppendRequest<'a> {
    mailbox: String,
    flags: Vec<&'a str>,
    date: Option<Timestamp>,
}

/// Parse the mailbox, optional flags and date before the message literal.
fn parse_append(args: &str) -> Option<AppendRequest<'_>> {
    let mut p = AstringParser { s: args, i: 0 };
    let mailbox = p.next_astring()?;
    let mut flags = Vec::new();
    if p.consume('(') {
        let close = args[p.i..].find(')')? + p.i;
        flags = args[p.i..close].split_whitespace().collect();
        if !flags.iter().all(|f| storable_flag(f)) {
            return None;
        }
        p.i = close + 1;
    }
    let mut date = None;
    if p.consume('"') {
        let close = args[p.i..].find('"')? + p.i;
        date = Some(parse_imap_date_time(&args[p.i..close])?);
        p.i = close + 1;
    }
    p.skip_spaces();
    (p.i == args.len()).then_some(AppendRequest {
        mailbox,
        flags,
        date,
    })
}

/// RFC 3501 `date-time` content (the quotes stripped):
/// `dd-Mon-yyyy hh:mm:ss +zzzz`, the day possibly space-padded. Every
/// field is range-checked; `None` rather than a panic on anything else.
fn parse_imap_date_time(s: &str) -> Option<Timestamp> {
    let (date, rest) = s.trim_start().split_once(' ')?;
    let (time, zone) = rest.split_once(' ')?;
    let mut d = date.split('-');
    let day_str = d.next()?;
    if !(1..=2).contains(&day_str.len()) || !day_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: i8 = day_str.parse().ok()?;
    let month_name = d.next()?;
    let year_str = d.next()?;
    if d.next().is_some() || year_str.len() != 4 || !year_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i16 = year_str.parse().ok()?;
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(month_name))?;
    let month = i8::try_from(month + 1).ok()?;
    let mut t = time.split(':');
    let mut field = || -> Option<i8> {
        let v = t.next()?;
        (v.len() == 2 && v.bytes().all(|b| b.is_ascii_digit())).then_some(())?;
        v.parse().ok()
    };
    let (hour, min, sec) = (field()?, field()?, field()?);
    if t.next().is_some() {
        return None;
    }
    let zone = zone.as_bytes();
    if zone.len() != 5
        || !matches!(zone[0], b'+' | b'-')
        || !zone[1..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let digits = std::str::from_utf8(&zone[1..]).ok()?;
    let hh: i64 = digits[..2].parse().ok()?;
    let mm: i64 = digits[2..].parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    let offset = (hh * 60 + mm) * 60 * if zone[0] == b'-' { -1 } else { 1 };
    let local = civil::DateTime::new(year, month, day, hour, min, sec, 0).ok()?;
    crate::timeutil::utc(local)?
        .checked_sub(jiff::SignedDuration::from_secs(offset))
        .ok()
}

struct AstringParser<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> AstringParser<'a> {
    fn eof(&self) -> bool {
        self.i >= self.s.len()
    }
    fn skip_spaces(&mut self) {
        while self.i < self.s.len() && self.s.as_bytes()[self.i] == b' ' {
            self.i += 1;
        }
    }
    fn require_space(&mut self) -> Option<()> {
        let start = self.i;
        self.skip_spaces();
        (self.i > start).then_some(())
    }
    fn consume(&mut self, c: char) -> bool {
        self.skip_spaces();
        if self.s[self.i..].starts_with(c) {
            self.i += c.len_utf8();
            true
        } else {
            false
        }
    }
    /// Non-consuming lookahead: does the next non-space char equal `c`?
    fn peek(&mut self, c: char) -> bool {
        self.skip_spaces();
        self.s[self.i..].starts_with(c)
    }
    fn next_astring(&mut self) -> Option<String> {
        self.read_astring(false)
    }
    // LIST patterns and other mailbox operands use a more permissive
    // atom parser. LOGIN requires ordinary astring syntax.
    fn read_astring(&mut self, login: bool) -> Option<String> {
        self.skip_spaces();
        if self.eof() {
            return None;
        }
        let bytes = self.s.as_bytes();
        if bytes[self.i] == b'{' {
            let (value, next) = take_literal(self.s, self.i)?;
            self.i = next;
            if login && value.contains('\0') {
                return None;
            }
            return Some(value.to_string());
        }
        if bytes[self.i] == b'"' {
            self.i += 1;
            let mut start = self.i;
            let mut value = String::new();
            while let Some(&byte) = bytes.get(self.i) {
                match byte {
                    b'"' => {
                        value.push_str(&self.s[start..self.i]);
                        self.i += 1;
                        return Some(value);
                    }
                    b'\\' if matches!(bytes.get(self.i + 1), Some(b'\\' | b'"')) => {
                        value.push_str(&self.s[start..self.i]);
                        value.push(char::from(bytes[self.i + 1]));
                        self.i += 2;
                        start = self.i;
                    }
                    b'\\' | b'\0' | b'\r' | b'\n' if login => return None,
                    _ => self.i += 1,
                }
            }
            None
        } else {
            let atom = self.next_atom()?;
            if login
                && !atom
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && !b"(){%*\"\\".contains(&b))
            {
                return None;
            }
            Some(atom)
        }
    }
    fn next_atom(&mut self) -> Option<String> {
        self.skip_spaces();
        if self.eof() {
            return None;
        }
        let bytes = self.s.as_bytes();
        let start = self.i;
        while self.i < bytes.len() {
            let b = bytes[self.i];
            if b == b' ' || b == b'(' || b == b')' || b == b'"' {
                break;
            }
            self.i += 1;
        }
        if start == self.i {
            None
        } else {
            Some(self.s[start..self.i].to_string())
        }
    }
}

/// Which date a date search key compares: INTERNALDATE (`BEFORE` /
/// `ON` / `SINCE`, the fixture `received_at` taken as a UTC date) or
/// the message's own `Date:` header (`SENTBEFORE` / `SENTON` /
/// `SENTSINCE`, the date as written, its zone ignored per RFC 3501).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateSource {
    Internal,
    Sent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateCmp {
    Before,
    On,
    Since,
}

/// One RFC 3501 section 6.4.4 search key. A `UID SEARCH` is a list of
/// them, AND-ed; `NOT`, `OR` and a parenthesised list nest. Every
/// content key reads the same assembled RFC 822 bytes `UID FETCH
/// BODY[]` serves (raw-bytes fixtures included), so what a search
/// matches is what a fetch shows: header keys (`FROM` / `TO` / `CC` /
/// `BCC` / `SUBJECT` / `HEADER`) match a case-insensitive substring of
/// the unfolded field value (an empty string matches any message
/// carrying the field), `BODY` the body, `TEXT` the whole message,
/// `LARGER` / `SMALLER` its `RFC822.SIZE`. No MIME decoding is
/// applied: a base64 body part is searched as its encoded text.
#[derive(Debug)]
enum SearchKey {
    All,
    /// A system flag (fixture keyword form, `$seen`) or a custom
    /// `KEYWORD`; `present = false` is the `UN*` form.
    Keyword {
        keyword: String,
        present: bool,
    },
    /// `RECENT` / `NEW`: the mock reports no message `\Recent`, so
    /// these match nothing (and `OLD` is `ALL`).
    Recent,
    Header {
        field: String,
        needle: String,
    },
    Body(String),
    Text(String),
    Date(DateSource, DateCmp, civil::Date),
    Larger(usize),
    Smaller(usize),
    /// `UID <set>`: names UIDs; `*` is the last live UID, per the one
    /// [`UidSet::resolve_in`] rule.
    Uid(UidSet),
    /// A bare `<sequence-set>`: names message SEQUENCE numbers even
    /// under `UID SEARCH`; `*` is the last sequence number.
    Seq(UidSet),
    Not(Box<SearchKey>),
    Or(Box<SearchKey>, Box<SearchKey>),
    And(Vec<SearchKey>),
}

/// A [`SearchKey`] with every `*` substituted, ready to match.
enum ResolvedKey<'k> {
    Plain(&'k SearchKey),
    Uid(ResolvedUidSet),
    Seq(ResolvedUidSet),
    Not(Box<ResolvedKey<'k>>),
    Or(Box<ResolvedKey<'k>>, Box<ResolvedKey<'k>>),
    And(Vec<ResolvedKey<'k>>),
}

/// One candidate message, its RFC 822 rendering built only when a
/// content key first asks for it.
struct SearchMsg<'e> {
    seq: u32,
    uid: u32,
    email: &'e Email,
    rendered: Option<RenderedRfc822<'e>>,
}

impl<'e> SearchMsg<'e> {
    fn rendered(&mut self) -> &RenderedRfc822<'e> {
        self.rendered
            .get_or_insert_with(|| RenderedRfc822::for_email(self.email))
    }
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    needle.is_empty() || haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// The calendar date the `Date:` header names, in its own offset; None
/// when the message has no parseable `Date:`.
fn sent_date(headers: &str) -> Option<civil::Date> {
    let (_, raw) = crate::jmap_headers::unfolded_fields(headers)
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Date"))?;
    let field = format!("{raw}\r\n");
    match mail_parser::HeaderForm::Date
        .parse(field.as_bytes())
        .value()
    {
        mail_parser::HeaderValue::DateTime(d) => civil::Date::new(
            i16::try_from(d.year).ok()?,
            i8::try_from(d.month).ok()?,
            i8::try_from(d.day).ok()?,
        )
        .ok(),
        _ => None,
    }
}

impl ResolvedKey<'_> {
    fn matches(&self, m: &mut SearchMsg<'_>) -> bool {
        match self {
            ResolvedKey::Uid(set) => set.matches(m.uid),
            ResolvedKey::Seq(set) => set.matches(m.seq),
            ResolvedKey::Not(k) => !k.matches(m),
            ResolvedKey::Or(a, b) => a.matches(m) || b.matches(m),
            ResolvedKey::And(ks) => ks.iter().all(|k| k.matches(m)),
            ResolvedKey::Plain(key) => match key {
                SearchKey::All => true,
                SearchKey::Recent => false,
                SearchKey::Keyword { keyword, present } => {
                    has_keyword(m.email, keyword) == *present
                }
                SearchKey::Header { field, needle } => {
                    let headers = String::from_utf8_lossy(&m.rendered().headers);
                    crate::jmap_headers::unfolded_fields(&headers)
                        .iter()
                        .any(|(name, value)| {
                            name.eq_ignore_ascii_case(field) && contains_ci(value, needle)
                        })
                }
                SearchKey::Body(needle) => {
                    contains_ci(&String::from_utf8_lossy(&m.rendered().text), needle)
                }
                SearchKey::Text(needle) => {
                    contains_ci(&String::from_utf8_lossy(&m.rendered().full), needle)
                }
                SearchKey::Larger(n) => m.rendered().full.len() > *n,
                SearchKey::Smaller(n) => m.rendered().full.len() < *n,
                SearchKey::Date(source, cmp, want) => {
                    let have = match source {
                        DateSource::Internal => Some(
                            jiff::tz::Offset::UTC
                                .to_datetime(m.email.received_at)
                                .date(),
                        ),
                        DateSource::Sent => {
                            sent_date(&String::from_utf8_lossy(&m.rendered().headers))
                        }
                    };
                    have.is_some_and(|d| match cmp {
                        DateCmp::Before => d < *want,
                        DateCmp::On => d == *want,
                        DateCmp::Since => d >= *want,
                    })
                }
                // Resolved into their own arms by `SearchKey::resolve`.
                SearchKey::Uid(_)
                | SearchKey::Seq(_)
                | SearchKey::Not(_)
                | SearchKey::Or(..)
                | SearchKey::And(_) => unreachable!("structural keys are resolved"),
            },
        }
    }
}

impl SearchKey {
    fn uses_sequence_numbers(&self) -> bool {
        match self {
            Self::Seq(_) => true,
            Self::Not(k) => k.uses_sequence_numbers(),
            Self::Or(a, b) => a.uses_sequence_numbers() || b.uses_sequence_numbers(),
            Self::And(keys) => keys.iter().any(Self::uses_sequence_numbers),
            _ => false,
        }
    }

    fn resolve(&self, last_uid: u32, last_seq: u32) -> ResolvedKey<'_> {
        let sub = |k| Box::new(Self::resolve(k, last_uid, last_seq));
        match self {
            SearchKey::Uid(set) => ResolvedKey::Uid(set.resolve(last_uid)),
            SearchKey::Seq(set) => ResolvedKey::Seq(set.resolve(last_seq)),
            SearchKey::Not(k) => ResolvedKey::Not(sub(k)),
            SearchKey::Or(a, b) => ResolvedKey::Or(sub(a), sub(b)),
            SearchKey::And(ks) => {
                ResolvedKey::And(ks.iter().map(|k| k.resolve(last_uid, last_seq)).collect())
            }
            plain => ResolvedKey::Plain(plain),
        }
    }
}

/// Why a `UID SEARCH` was refused before it ran.
#[derive(Debug, PartialEq, Eq)]
enum SearchRefusal {
    /// Malformed or unsupported criteria: tagged `BAD`.
    Bad,
    /// A well-formed `CHARSET` the mock does not search in: tagged
    /// `NO [BADCHARSET (...)]` (RFC 3501 section 6.4.4).
    BadCharset,
}

/// One lexical item of a search program. A client-sent literal
/// (spliced in by the command reader) lexes as `Quoted`: both are
/// strings, and neither may stand where an atom is required.
#[derive(Debug, PartialEq, Eq)]
enum SearchToken {
    Atom(String),
    Quoted(String),
    Open,
    Close,
}

fn tokenize_search(args: &str) -> Option<Vec<SearchToken>> {
    let mut out = Vec::new();
    let mut i = 0;
    let next_char = |i: usize| args[i..].chars().next();
    while let Some(c) = next_char(i) {
        match c {
            ' ' | '\t' => i += 1,
            '(' => {
                i += 1;
                out.push(SearchToken::Open);
            }
            ')' => {
                i += 1;
                out.push(SearchToken::Close);
            }
            // A literal operand: its payload is taken by octet count, so
            // spaces, quotes, parens and CRLF inside it are data. It is a
            // string like a quoted one.
            '{' => {
                let (value, next) = take_literal(args, i)?;
                out.push(SearchToken::Quoted(value.to_string()));
                i = next;
            }
            '"' => {
                i += 1;
                let mut s = String::new();
                loop {
                    let ch = next_char(i)?;
                    i += ch.len_utf8();
                    match ch {
                        '"' => break,
                        '\\' => {
                            let escaped = next_char(i)?;
                            i += escaped.len_utf8();
                            s.push(escaped);
                        }
                        ch => s.push(ch),
                    }
                }
                out.push(SearchToken::Quoted(s));
            }
            _ => {
                let start = i;
                while let Some(ch) = next_char(i) {
                    if matches!(ch, ' ' | '\t' | '(' | ')' | '"' | '{') {
                        break;
                    }
                    i += ch.len_utf8();
                }
                out.push(SearchToken::Atom(args[start..i].to_string()));
            }
        }
    }
    Some(out)
}

struct SearchParser {
    tokens: std::vec::IntoIter<SearchToken>,
    peeked: Option<SearchToken>,
}

impl SearchParser {
    fn peek(&mut self) -> Option<&SearchToken> {
        if self.peeked.is_none() {
            self.peeked = self.tokens.next();
        }
        self.peeked.as_ref()
    }

    fn next(&mut self) -> Option<SearchToken> {
        self.peeked.take().or_else(|| self.tokens.next())
    }

    /// An `astring` operand: atom or quoted string.
    fn string(&mut self) -> Option<String> {
        match self.next()? {
            SearchToken::Atom(s) | SearchToken::Quoted(s) => Some(s),
            _ => None,
        }
    }

    fn atom(&mut self) -> Option<String> {
        match self.next()? {
            SearchToken::Atom(s) => Some(s),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<usize> {
        let s = self.atom()?;
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }

    fn date(&mut self) -> Option<civil::Date> {
        parse_imap_date(&self.string()?)
    }

    fn key(&mut self) -> Option<SearchKey> {
        let tok = self.next()?;
        let word = match tok {
            SearchToken::Open => {
                let mut keys = Vec::new();
                while self.peek()? != &SearchToken::Close {
                    keys.push(self.key()?);
                }
                self.next();
                return (!keys.is_empty()).then_some(SearchKey::And(keys));
            }
            SearchToken::Atom(w) => w,
            _ => return None,
        };
        let flag = |kw: &str, present: bool| SearchKey::Keyword {
            keyword: kw.to_string(),
            present,
        };
        let header = |field: &str, needle: String| SearchKey::Header {
            field: field.to_string(),
            needle,
        };
        let date = |p: &mut Self, s: DateSource, c: DateCmp| Some(SearchKey::Date(s, c, p.date()?));
        Some(match word.to_ascii_uppercase().as_str() {
            "ALL" | "OLD" => SearchKey::All,
            "NEW" | "RECENT" => SearchKey::Recent,
            "ANSWERED" => flag("$answered", true),
            "UNANSWERED" => flag("$answered", false),
            "DELETED" => flag(IMAP_DELETED_KEYWORD, true),
            "UNDELETED" => flag(IMAP_DELETED_KEYWORD, false),
            "DRAFT" => flag("$draft", true),
            "UNDRAFT" => flag("$draft", false),
            "FLAGGED" => flag("$flagged", true),
            "UNFLAGGED" => flag("$flagged", false),
            "SEEN" => flag("$seen", true),
            "UNSEEN" => flag("$seen", false),
            "KEYWORD" => flag(&self.atom()?, true),
            "UNKEYWORD" => flag(&self.atom()?, false),
            "FROM" => header("From", self.string()?),
            "TO" => header("To", self.string()?),
            "CC" => header("Cc", self.string()?),
            "BCC" => header("Bcc", self.string()?),
            "SUBJECT" => header("Subject", self.string()?),
            "HEADER" => {
                let field = self.string()?;
                SearchKey::Header {
                    field,
                    needle: self.string()?,
                }
            }
            "BODY" => SearchKey::Body(self.string()?),
            "TEXT" => SearchKey::Text(self.string()?),
            "BEFORE" => date(self, DateSource::Internal, DateCmp::Before)?,
            "ON" => date(self, DateSource::Internal, DateCmp::On)?,
            "SINCE" => date(self, DateSource::Internal, DateCmp::Since)?,
            "SENTBEFORE" => date(self, DateSource::Sent, DateCmp::Before)?,
            "SENTON" => date(self, DateSource::Sent, DateCmp::On)?,
            "SENTSINCE" => date(self, DateSource::Sent, DateCmp::Since)?,
            "LARGER" => SearchKey::Larger(self.number()?),
            "SMALLER" => SearchKey::Smaller(self.number()?),
            "UID" => SearchKey::Uid(parse_uid_set(&self.atom()?)?),
            "NOT" => SearchKey::Not(Box::new(self.key()?)),
            "OR" => {
                let a = self.key()?;
                SearchKey::Or(Box::new(a), Box::new(self.key()?))
            }
            _ => SearchKey::Seq(parse_uid_set(&word)?),
        })
    }
}

/// Parse `UID SEARCH` arguments: `[CHARSET <astring>] <search-key>+`.
/// `US-ASCII` and `UTF-8` are the charsets searched in (string matching
/// is over the message text as served, either way).
fn parse_uid_search(args: &str) -> Result<Vec<SearchKey>, SearchRefusal> {
    let tokens = tokenize_search(args).ok_or(SearchRefusal::Bad)?;
    let mut p = SearchParser {
        tokens: tokens.into_iter(),
        peeked: None,
    };
    if matches!(p.peek(), Some(SearchToken::Atom(w)) if w.eq_ignore_ascii_case("CHARSET")) {
        p.next();
        let cs = p.string().ok_or(SearchRefusal::Bad)?;
        if !(cs.eq_ignore_ascii_case("US-ASCII") || cs.eq_ignore_ascii_case("UTF-8")) {
            return Err(SearchRefusal::BadCharset);
        }
    }
    let mut keys = Vec::new();
    while p.peek().is_some() {
        keys.push(p.key().ok_or(SearchRefusal::Bad)?);
    }
    // RFC 3501 requires at least one key.
    if keys.is_empty() {
        return Err(SearchRefusal::Bad);
    }
    Ok(keys)
}

/// Parse an IMAP date string `dd-Mmm-yyyy` (RFC 3501 sec 9). The mock
/// accepts both quoted and unquoted forms.
fn parse_imap_date(s: &str) -> Option<civil::Date> {
    let s = s.trim_matches('"');
    civil::Date::strptime("%d-%b-%Y", s).ok()
}

// ── UID FETCH helpers ───────────────────────────────────────────────

/// One endpoint of an RFC 3501 sequence-set entry: a number, or `*`.
#[derive(Debug, Clone, Copy)]
enum Bound {
    Num(u32),
    Star,
}

impl Bound {
    fn value(self, star: u32) -> u32 {
        match self {
            Bound::Num(n) => n,
            Bound::Star => star,
        }
    }
}

/// A parsed UID sequence-set, `*` still unresolved. `*` is not a
/// number the parser can know: RFC 3501 section 9 makes it the UID of
/// the mailbox's last message (UIDNEXT when it is empty), so a set only
/// matches once [`UidSet::resolve`] has been handed that value. Every
/// entry is a `(lo, hi)` pair, a single UID being `n:n`.
#[derive(Debug)]
struct UidSet(Vec<(Bound, Bound)>);

impl UidSet {
    fn has_star(&self) -> bool {
        self.0
            .iter()
            .any(|(a, b)| matches!(a, Bound::Star) || matches!(b, Bound::Star))
    }

    /// Substitute `star` for `*`, THEN order each range's endpoints.
    /// The order matters: `5:*` against a last UID of 3 is `3:5`, so it
    /// names message 3 (RFC 3501 section 9) rather than nothing.
    fn resolve(&self, star: u32) -> ResolvedUidSet {
        ResolvedUidSet(
            self.0
                .iter()
                .map(|(a, b)| {
                    let (a, b) = (a.value(star), b.value(star));
                    (a.min(b), a.max(b))
                })
                .collect(),
        )
    }

    /// Resolve against the selected mailbox. One command resolves once
    /// and uses the result for every match it makes (`UID FETCH
    /// VANISHED` filters retired slots and live messages with the same
    /// set), so the two can never disagree on what `*` meant.
    fn resolve_in(&self, fixture: &Fixture, account_id: &str, mailbox_id: &str) -> ResolvedUidSet {
        let star = mailbox_messages(fixture, account_id, mailbox_id)
            .last()
            .map_or_else(|| fixture.uidnext(mailbox_id), |(uid, _)| *uid);
        self.resolve(star)
    }
}

/// A [`UidSet`] with `*` substituted: inclusive `(lo, hi)` ranges.
#[derive(Debug)]
struct ResolvedUidSet(Vec<(u32, u32)>);

impl ResolvedUidSet {
    fn matches(&self, uid: u32) -> bool {
        self.0.iter().any(|(lo, hi)| (*lo..=*hi).contains(&uid))
    }
}

fn parse_uid_set(s: &str) -> Option<UidSet> {
    let bound = |s: &str| -> Option<Bound> {
        // RFC 3501 section 9: every number in a set is an nz-number
        // (digits only, never 0).
        if s == "*" {
            Some(Bound::Star)
        } else if s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().ok().filter(|&n| n != 0).map(Bound::Num)
        } else {
            None
        }
    };
    let mut items = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        // RFC 3501 section 9 (seq-range): `4:2` is `2:4`, `*` may stand
        // alone or on either side, and `*:*` is legal.
        let item = match part.split_once(':') {
            Some((a, b)) => (bound(a)?, bound(b)?),
            None => {
                let n = bound(part)?;
                (n, n)
            }
        };
        items.push(item);
    }
    if items.is_empty() {
        None
    } else {
        Some(UidSet(items))
    }
}

/// Strip the leading sequence-set token (everything up to the first
/// space) and return `(set, rest)`.
fn split_after_set(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let (set, rest) = s.split_once(' ')?;
    Some((set.trim(), rest.trim_start()))
}

/// Parsed `STORE`/`UID STORE` flag-op argument tail.
#[derive(Debug)]
struct StoreOp {
    kind: StoreKind,
    flags: Vec<String>,
    silent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreKind {
    /// `+FLAGS`: union with existing flags.
    Add,
    /// `-FLAGS`: subtract from existing flags.
    Remove,
    /// `FLAGS`: replace existing flags entirely.
    Replace,
}

impl StoreOp {
    /// Apply the flag operation in-place to the email's `keywords`.
    /// Translates each requested IMAP flag token into its canonical
    /// fixture keyword (`\Seen` -> `$seen`, etc.) before merging so
    /// the persisted state matches what the JMAP / Graph / Gmail
    /// projections expect to see. Returns true when the mutation
    /// changed at least one keyword (caller uses the bit to decide
    /// whether to bump fixture state).
    ///
    /// Only changes `held` covers land: each keyword whose membership
    /// the operation would flip is kept as it was unless `held` carries
    /// its [`flag_right`]. RFC 4314 section 4 has a STORE succeed on the
    /// flags it may change rather than fail whole, and a `FLAGS`
    /// replace therefore keeps the flags it may not remove.
    fn apply_in_place(&self, email: &mut Email, held: &str) -> bool {
        let requested: Vec<String> = self.flags.iter().map(|f| imap_flag_to_keyword(f)).collect();
        let mut before = email.keywords.clone();
        before.sort();
        before.dedup();
        // Compare system keywords in canonical form even when a fixture
        // supplied mixed case. Keep the original spelling of retained
        // keywords, including flags outside the caller's rights.
        let permitted = |k: &str| held.contains(flag_right(k));
        let mut next = before.clone();
        next.retain(|stored| {
            let key = canonical_keyword(stored);
            let named = requested.iter().any(|k| k == key);
            !permitted(key)
                || match self.kind {
                    StoreKind::Add => true,
                    StoreKind::Remove => !named,
                    StoreKind::Replace => named,
                }
        });
        if self.kind != StoreKind::Remove {
            for key in requested {
                if permitted(&key) && !before.iter().any(|k| canonical_keyword(k) == key) {
                    next.push(key);
                }
            }
        }
        next.sort();
        next.dedup();
        let changed = next != before;
        email.keywords = next;
        changed
    }

    /// Refuse the whole STORE only when `held` lets it change nothing at
    /// all, decided before any message is touched: `+FLAGS` / `-FLAGS`
    /// when no named flag's right is held, `FLAGS` when none of the flag
    /// rights (`s`, `t`, `w`) is. Anything else proceeds and
    /// [`Self::apply_in_place`] drops the unpermitted part (RFC 4314
    /// section 4 forbids failing a STORE that can change any flag).
    fn refusal(&self, held: &str) -> Option<String> {
        let rights: String = match self.kind {
            StoreKind::Replace => "stw".to_string(),
            StoreKind::Add | StoreKind::Remove => self
                .flags
                .iter()
                .map(|f| flag_right(&imap_flag_to_keyword(f)))
                .collect(),
        };
        if rights.is_empty() || rights.chars().any(|c| held.contains(c)) {
            return None;
        }
        let mut needed: Vec<char> = rights.chars().collect();
        needed.sort_unstable();
        needed.dedup();
        let needed: String = needed.into_iter().collect();
        Some(format!(
            "NO [NOPERM] UID STORE not permitted on the selected folder (requires one of {needed:?}, holds {held:?})"
        ))
    }
}

/// The RFC 4314 right that governs changing one fixture keyword:
/// `\Seen` needs `s`, `\Deleted` needs `t`, every other flag and keyword
/// needs `w`. Classified by the fixture keyword, i.e. by effect: in the
/// fixture's keyword set `$deleted` IS this server's `\Deleted` (it
/// reads back as `\Deleted` and EXPUNGE acts on it), so storing either
/// spelling needs `t`. The one rights-to-flags table:
/// the STORE filter and [`selection_status`]'s PERMANENTFLAGS both
/// read it.
fn flag_right(keyword: &str) -> char {
    match keyword {
        "$seen" => 's',
        IMAP_DELETED_KEYWORD => 't',
        _ => 'w',
    }
}

/// What `rights` let a selection do, as the wire reports it. An EXAMINE
/// changes nothing. PERMANENTFLAGS lists each system flag whose
/// [`flag_right`] is held, plus `\*` (new keywords) with `w`; access is
/// READ-WRITE when any of insert / write / seen / expunge / delete is
/// held (RFC 4314 section 4's list), so an insert-only `lri` grant is
/// READ-WRITE with no permanent flags. Owner rights print exactly the
/// full list.
fn selection_status(rights: &str, examined: bool) -> SelectionStatus {
    if examined {
        return SelectionStatus {
            permanent_flags: String::new(),
            read_write: false,
        };
    }
    let mut flags: Vec<&str> = SYSTEM_FLAGS
        .iter()
        .filter(|(_, keyword)| rights.contains(flag_right(keyword)))
        .map(|(wire, _)| *wire)
        .collect();
    if rights.contains('w') {
        flags.push("\\*");
    }
    SelectionStatus {
        permanent_flags: flags.join(" "),
        read_write: "iwset".chars().any(|c| rights.contains(c)),
    }
}

/// The IMAP system flags this server stores, wire spelling first, with
/// the fixture keyword each maps to. Order is the FLAGS / PERMANENTFLAGS
/// order.
const SYSTEM_FLAGS: [(&str, &str); 5] = [
    ("\\Seen", "$seen"),
    ("\\Flagged", "$flagged"),
    ("\\Draft", "$draft"),
    ("\\Answered", "$answered"),
    ("\\Deleted", IMAP_DELETED_KEYWORD),
];

fn has_keyword(email: &Email, keyword: &str) -> bool {
    email
        .keywords
        .iter()
        .any(|k| k.eq_ignore_ascii_case(keyword))
}

fn system_flag_for_keyword(key: &str) -> Option<(&'static str, &'static str)> {
    SYSTEM_FLAGS
        .iter()
        .copied()
        .find(|(_, keyword)| keyword.eq_ignore_ascii_case(key))
}

fn canonical_keyword(key: &str) -> &str {
    system_flag_for_keyword(key).map_or(key, |(_, keyword)| keyword)
}

/// Reverse of `flags_for`: translate an IMAP wire flag token into
/// the fixture's canonical keyword. The standard system flags
/// project to their `$`-prefixed JMAP keywords; custom tokens pass
/// through verbatim.
/// System flag names are case-insensitive (RFC 3501 2.3.2); a token is
/// only ever a system flag or a keyword, since `parse_store_op` refuses
/// any other backslash token. The fixture spellings of the system
/// flags (`$seen`, `$deleted`, ...) are matched case-insensitively too
/// and canonicalised, so `$Deleted` is the same flag as `\Deleted` -
/// same stored keyword, same [`flag_right`] - rather than a separate
/// keyword that would slip past the `t` check.
fn imap_flag_to_keyword(token: &str) -> String {
    SYSTEM_FLAGS
        .iter()
        .find(|(wire, keyword)| {
            wire.eq_ignore_ascii_case(token) || keyword.eq_ignore_ascii_case(token)
        })
        .map_or_else(|| token.to_string(), |(_, keyword)| (*keyword).to_string())
}

/// Split an optional RFC 7162 store-modifier list (`(UNCHANGEDSINCE n)`)
/// off the front of a `UID STORE` tail. Returns the modseq (if any) and
/// the remaining flag-operation text. `Err` for a parenthesised list
/// holding anything other than exactly one `UNCHANGEDSINCE <valzer>`.
fn parse_store_modifiers(s: &str) -> Result<(Option<u64>, &str), ()> {
    let s = s.trim_start();
    let Some(rest) = s.strip_prefix('(') else {
        return Ok((None, s));
    };
    let (inner, after) = rest.split_once(')').ok_or(())?;
    let mut parts = inner.split_whitespace();
    let (Some(name), Some(value), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(());
    };
    if !name.eq_ignore_ascii_case("UNCHANGEDSINCE") {
        return Err(());
    }
    let value: u64 = value.parse().map_err(|_| ())?;
    Ok((Some(value), after.trim_start()))
}

fn parse_store_op(s: &str) -> Option<StoreOp> {
    let s = s.trim();
    let (op_token, rest) = s.split_once(' ')?;
    let op_upper = op_token.to_ascii_uppercase();
    let (op_word, silent) = if let Some(stripped) = op_upper.strip_suffix(".SILENT") {
        (stripped.to_string(), true)
    } else {
        (op_upper, false)
    };
    let kind = match op_word.as_str() {
        "+FLAGS" => StoreKind::Add,
        "-FLAGS" => StoreKind::Remove,
        "FLAGS" => StoreKind::Replace,
        _ => return None,
    };
    let flags = parse_flag_list(rest.trim())?;
    if !flags.iter().all(|f| storable_flag(f)) {
        return None;
    }
    Some(StoreOp {
        kind,
        flags,
        silent,
    })
}

/// Whether a client may store `flag` (STORE, APPEND). A backslash token
/// must be one of the stored system flags: `\Recent`, which no client
/// may set, or an unknown extension is not a keyword either, and refusing
/// it keeps it out of the fixture's keyword set. Anything else is a
/// keyword and must be an RFC 3501 atom (no `(){ %*"\]`, no controls),
/// since it is echoed verbatim in every FLAGS response.
fn storable_flag(flag: &str) -> bool {
    if flag.starts_with('\\') {
        return SYSTEM_FLAGS
            .iter()
            .any(|(w, _)| w.eq_ignore_ascii_case(flag));
    }
    !flag.is_empty()
        && flag
            .bytes()
            .all(|b| (0x21..0x7f).contains(&b) && !b"(){ %*\"\\]".contains(&b))
}

/// Parse a flag list in either `(\Seen \Flagged)` or
/// `\Seen \Flagged` shape. Returns the list of flag tokens.
fn parse_flag_list(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    let inner = if let Some(stripped) = s.strip_prefix('(') {
        stripped.strip_suffix(')')?.trim()
    } else {
        s
    };
    if inner.is_empty() {
        return Some(Vec::new());
    }
    Some(inner.split_whitespace().map(str::to_string).collect())
}

/// Split the FETCH attribute list from any trailing modifier list.
/// `(UID FLAGS) (CHANGEDSINCE 0)` -> (`(UID FLAGS)`, `(CHANGEDSINCE 0)`).
/// `(UID FLAGS)` -> (`(UID FLAGS)`, `""`).
/// Parentheses inside a quoted or literal header name do not nest.
fn split_attrs_and_modifiers(s: &str) -> (&str, &str) {
    let s = s.trim();
    if !s.starts_with('(') {
        // Bare attribute name like `UID`.
        return (s, "");
    }
    let mut depth = 0i32;
    let mut end = 0usize;
    let mut p = AstringParser { s, i: 0 };
    while let Some(b) = s.as_bytes().get(p.i) {
        match b {
            b'"' | b'{' => {
                if p.next_astring().is_none() {
                    break;
                }
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    end = p.i + 1;
                    break;
                }
            }
            _ => {}
        }
        p.i += 1;
    }
    if end == 0 {
        return (s, "");
    }
    let attrs = &s[..end];
    let rest = s[end..].trim_start();
    (attrs, rest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchAttr {
    Uid,
    Flags,
    InternalDate,
    Rfc822Size,
    /// `ENVELOPE` - the RFC 3501 7.4.2 structured envelope (date,
    /// subject, from / sender / reply-to / to / cc / bcc,
    /// in-reply-to, message-id). Inventory reads use it to obtain
    /// message metadata in one FETCH.
    Envelope,
    /// `MODSEQ` - RFC 7162 CONDSTORE per-message modseq. A message
    /// starts at a nonzero modseq even on a never-mutated fixture.
    ModSeq,
    /// BODY and BODY.PEEK both read without flag side effects.
    Body {
        section: BodySection,
        partial: Option<PartialRange>,
    },
    /// `BODYSTRUCTURE`. Nested IMAP body structure per RFC 3501 §7.4.2.
    BodyStructure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BodySection {
    Full,
    Header,
    HeaderFields {
        names: Vec<String>,
        exclude: bool,
    },
    Text,
    Rfc822,
    Rfc822Header,
    Rfc822Text,
    /// `BODY[section]` where section is a dotted path of 1-based part
    /// numbers into the MIME tree (`1`, `1.2`). For single-part
    /// messages, only `BODY[1]` is valid (and equivalent to
    /// `BODY[TEXT]`).
    Part(Vec<u32>),
    /// `BODY[section.MIME]` - the MIME headers of that part (the
    /// part-level Content-Type / Content-Transfer-Encoding /
    /// Content-Disposition block) without the part body itself.
    PartMime(Vec<u32>),
}

impl BodySection {
    fn fetch_name(&self) -> String {
        match self {
            Self::Full => "BODY[]".into(),
            Self::Header => "BODY[HEADER]".into(),
            Self::HeaderFields { names, exclude } => {
                let suffix = if *exclude { ".NOT" } else { "" };
                let names: Vec<String> = names
                    .iter()
                    .map(|name| {
                        if is_header_name_atom(name) {
                            name.clone()
                        } else {
                            imap_astring(name)
                        }
                    })
                    .collect();
                format!("BODY[HEADER.FIELDS{suffix} ({})]", names.join(" "))
            }
            Self::Text => "BODY[TEXT]".into(),
            Self::Rfc822 => "RFC822".into(),
            Self::Rfc822Header => "RFC822.HEADER".into(),
            Self::Rfc822Text => "RFC822.TEXT".into(),
            Self::Part(path) => format!("BODY[{}]", section_string(path)),
            Self::PartMime(path) => format!("BODY[{}.MIME]", section_string(path)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PartialRange {
    origin: u32,
    count: u32,
}

impl PartialRange {
    fn parse(suffix: &str) -> Option<Self> {
        let (origin, count) = suffix
            .strip_prefix('<')?
            .strip_suffix('>')?
            .split_once('.')?;
        // RFC 3501 section 9 uses number for origin and nz-number for count.
        if !origin.as_bytes().iter().all(u8::is_ascii_digit)
            || !count.as_bytes().iter().all(u8::is_ascii_digit)
            || count.starts_with('0')
        {
            return None;
        }
        Some(Self {
            origin: origin.parse().ok()?,
            count: count.parse().ok()?,
        })
    }

    fn slice(self, bytes: &[u8]) -> &[u8] {
        let origin = usize::try_from(self.origin).unwrap_or(usize::MAX);
        let count = usize::try_from(self.count).unwrap_or(usize::MAX);
        let remainder = bytes.get(origin..).unwrap_or_default();
        &remainder[..count.min(remainder.len())]
    }
}

fn parse_fetch_attrs(s: &str) -> Option<Vec<FetchAttr>> {
    let s = s.trim();
    let inner = if let Some(stripped) = s.strip_prefix('(') {
        stripped.strip_suffix(')')?
    } else {
        s
    };
    let mut out = Vec::new();
    let mut p = AstringParser { s: inner, i: 0 };
    loop {
        let rest = inner[p.i..].trim_ascii_start();
        if rest.is_empty() {
            break;
        }
        let end = rest
            .find(|c: char| c == '[' || c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        p.i = inner.len() - rest.len() + end;
        let whole = |section| FetchAttr::Body {
            section,
            partial: None,
        };
        let attr = match rest[..end].to_ascii_uppercase().as_str() {
            "BODY" | "BODY.PEEK" => parse_body_attr(&mut p)?,
            // Only BODY takes a bracketed section.
            _ if rest[end..].starts_with('[') => return None,
            "UID" => FetchAttr::Uid,
            "FLAGS" => FetchAttr::Flags,
            "INTERNALDATE" => FetchAttr::InternalDate,
            "RFC822.SIZE" => FetchAttr::Rfc822Size,
            "ENVELOPE" => FetchAttr::Envelope,
            "MODSEQ" => FetchAttr::ModSeq,
            "BODYSTRUCTURE" => FetchAttr::BodyStructure,
            "RFC822" => whole(BodySection::Rfc822),
            "RFC822.HEADER" => whole(BodySection::Rfc822Header),
            "RFC822.TEXT" => whole(BodySection::Rfc822Text),
            _ => return None,
        };
        if !out.contains(&attr) {
            out.push(attr);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Stable string label for a `FetchAttr`. Used by the request-log
/// detail (`detail.attrs`) so harness scripts can match on attribute
/// names without re-parsing the raw command line.
fn fetch_attr_name(attr: &FetchAttr) -> String {
    match attr {
        FetchAttr::Uid => "UID".into(),
        FetchAttr::Flags => "FLAGS".into(),
        FetchAttr::InternalDate => "INTERNALDATE".into(),
        FetchAttr::Rfc822Size => "RFC822.SIZE".into(),
        FetchAttr::Envelope => "ENVELOPE".into(),
        FetchAttr::ModSeq => "MODSEQ".into(),
        FetchAttr::Body { section, partial } => {
            let name = section.fetch_name();
            match partial {
                Some(range) => format!("{name}<{}.{}>", range.origin, range.count),
                None => name,
            }
        }
        FetchAttr::BodyStructure => "BODYSTRUCTURE".into(),
    }
}

/// Whether a header name can be written as a bare atom. `]` is legal in
/// an astring atom but is excluded: it reads as the end of the section.
fn is_header_name_atom(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"(){%*\"\\]".contains(&b))
}

/// Parse a `HEADER.FIELDS` name list, `(` through `)`. Each name is an
/// astring (RFC 9051 `header-fld-name`), upper-cased here because field
/// names compare case-insensitively.
fn parse_header_names(p: &mut AstringParser<'_>) -> Option<Vec<String>> {
    if !p.consume('(') {
        return None;
    }
    let mut names = Vec::new();
    while !p.consume(')') {
        let is_string = p.peek('"') || p.peek('{');
        let name = p.next_astring()?;
        if !(is_string || is_header_name_atom(&name)) || !p.s[p.i..].starts_with([' ', ')']) {
            return None;
        }
        names.push(name.to_ascii_uppercase());
    }
    if names.is_empty() { None } else { Some(names) }
}

/// Parse the bracketed section after `BODY` / `BODY.PEEK` and its
/// optional partial suffix, leaving `p` just past the item.
fn parse_body_attr(p: &mut AstringParser<'_>) -> Option<FetchAttr> {
    let rest = p.s[p.i..].strip_prefix('[')?;
    let end = rest.find([']', ' '])?;
    let section = rest[..end].to_ascii_uppercase();
    p.i += 1 + end;
    // A section path is one or more non-zero part numbers joined by `.`.
    let path = |s: &str| -> Option<Vec<u32>> {
        s.split('.')
            .map(|n| n.parse::<u32>().ok().filter(|&n| n != 0))
            .collect()
    };
    let section = match section.as_str() {
        "" => BodySection::Full,
        "HEADER" => BodySection::Header,
        "TEXT" => BodySection::Text,
        kind @ ("HEADER.FIELDS" | "HEADER.FIELDS.NOT") => BodySection::HeaderFields {
            names: parse_header_names(p)?,
            exclude: kind == "HEADER.FIELDS.NOT",
        },
        other => match other.strip_suffix(".MIME") {
            Some(num) => BodySection::PartMime(path(num)?),
            None => BodySection::Part(path(other)?),
        },
    };
    let rest = p.s[p.i..].strip_prefix(']')?;
    let end = rest
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let suffix = &rest[..end];
    p.i += 1 + end;
    let partial = if suffix.is_empty() {
        None
    } else {
        Some(PartialRange::parse(suffix)?)
    };
    Some(FetchAttr::Body { section, partial })
}

/// Returns `Ok((Some(modseq), vanished))` if the modifiers contained
/// `CHANGEDSINCE n` (optionally followed by the RFC 7162 3.2.6
/// `VANISHED` modifier), `Ok((None, false))` if no modifiers
/// were present, or `Err(())` on parse failure.
fn parse_changedsince(modifiers: &str) -> Result<(Option<u64>, bool), ()> {
    let m = modifiers.trim();
    if m.is_empty() {
        return Ok((None, false));
    }
    let inner = m
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or(())?;
    let mut it = inner.split_whitespace();
    let key = it.next().ok_or(())?;
    if !key.eq_ignore_ascii_case("CHANGEDSINCE") {
        return Err(());
    }
    let val: u64 = it.next().ok_or(())?.parse().map_err(|_| ())?;
    let vanished = match it.next() {
        None => false,
        Some(v) if v.eq_ignore_ascii_case("VANISHED") => true,
        Some(_) => return Err(()),
    };
    if it.next().is_some() {
        return Err(());
    }
    Ok((Some(val), vanished))
}

/// Parsed `SELECT`/`EXAMINE` arguments: the mailbox name plus the
/// optional RFC 7162 select-parameter list. Both commands accept
/// `(CONDSTORE)` or `(QRESYNC (<uidvalidity> <modseq> [<known-uids>]))`.
#[derive(Debug)]
struct SelectArgs {
    name: String,
    /// `(CONDSTORE)` select-parameter present.
    condstore: bool,
    /// QRESYNC parameter when present. Carries the client's last-known
    /// view so the SELECT response can emit `VANISHED (EARLIER)`.
    qresync: Option<QResync>,
}

/// The RFC 7162 QRESYNC select-parameter contents the mock acts on.
#[derive(Debug)]
struct QResync {
    /// 1st element: the cached UIDVALIDITY. If it differs from the current
    /// UIDVALIDITY, ignore the rest of the parameter and omit VANISHED
    /// (RFC 7162 section 3.2.5.1).
    uidvalidity: u32,
    /// 2nd element: the cached modseq. Report messages above it with
    /// untagged FETCH replies.
    modseq: u64,
    /// 3rd element (optional): the known UID set. When present, restrict
    /// `VANISHED (EARLIER)` to this set. Otherwise report every expunged slot.
    known_uids: Option<ResolvedUidSet>,
}

/// Validate one half of QRESYNC seq-match-data and return how many
/// numbers it names. RFC 7162 section 3.2.5.2 pairs the two sets by
/// their Nth members, requires them ascending and forbids `*`. The mock
/// accepts the canonical subset of that: nz-numbers, each range written
/// `lo:hi` with `lo <= hi`, ranges strictly ascending and disjoint (the
/// shape a client building the sets from a sorted cache produces), so
/// the member count is the sum of range widths and the two halves
/// pair iff their counts agree.
fn parse_seq_match_set(s: &str) -> Option<u64> {
    let set = parse_uid_set(s)?;
    let mut prev: u32 = 0;
    let mut count: u64 = 0;
    for (a, b) in set.0 {
        let (Bound::Num(lo), Bound::Num(hi)) = (a, b) else {
            return None;
        };
        if lo == 0 || lo > hi || lo <= prev {
            return None;
        }
        prev = hi;
        count += u64::from(hi - lo) + 1;
    }
    Some(count)
}

/// Parse `SELECT`/`EXAMINE` arguments: a mailbox astring optionally
/// followed by a `(select-param ...)` group. Recognised params are
/// `CONDSTORE` and `QRESYNC (<uidvalidity> <modseq> [<known-uids>
/// [<seq-match-data>]])`. The `uidvalidity` gates the whole parameter,
/// the `modseq` selects the changed messages SELECT reports, and the
/// optional known-UID set bounds both those and VANISHED. Seq-match data
/// is validated but not acted on: the mock resolves VANISHED straight
/// from UID history.
/// Returns `None` on any syntax error so the caller replies `BAD`.
fn parse_select_args(args: &str) -> Option<SelectArgs> {
    let mut p = AstringParser { s: args, i: 0 };
    let name = utf7::decode(&p.next_astring()?)?;
    p.skip_spaces();
    let mut out = SelectArgs {
        name,
        condstore: false,
        qresync: None,
    };
    if p.eof() {
        return Some(out);
    }
    if !p.consume('(') {
        return None;
    }
    while !p.consume(')') {
        let key = p.next_atom()?;
        if key.eq_ignore_ascii_case("CONDSTORE") {
            // HIGHESTMODSEQ is always reported; the flag only latches
            // the connection's CONDSTORE-enabled state.
            out.condstore = true;
        } else if key.eq_ignore_ascii_case("QRESYNC") {
            if !p.consume('(') {
                return None;
            }
            // uidvalidity (nz-number) + modseq (mod-sequence-value,
            // 1..=2^63-1, RFC 7162 section 7): both required.
            let uidvalidity: u32 = p.next_atom()?.parse().ok()?;
            let modseq: u64 = p.next_atom()?.parse().ok()?;
            if uidvalidity == 0 || modseq == 0 || modseq > i64::MAX as u64 {
                return None;
            }
            // Optional known-UID set (3rd element). Absent when the next
            // token closes the QRESYNC group or opens the seq-match
            // parens.
            // RFC 7162 section 7 forbids `*` in known-uids: the client
            // names UIDs it holds, never "the last one", so a starred set
            // is a syntax error rather than a set to resolve.
            let known_uids = if p.peek(')') || p.peek('(') {
                None
            } else {
                let set = parse_uid_set(&p.next_atom()?)?;
                if set.has_star() {
                    return None;
                }
                Some(set.resolve(0))
            };
            // Optional 4th element: seq-match-data `(known-seqs
            // known-uids)`. Validated, then dropped: the mock derives
            // VANISHED from its own UID history, so the client's
            // seq<->uid map is moot.
            if p.peek('(') {
                p.consume('(');
                let seqs = parse_seq_match_set(&p.next_atom()?)?;
                let uids = parse_seq_match_set(&p.next_atom()?)?;
                if seqs != uids || !p.consume(')') {
                    return None;
                }
            }
            if !p.consume(')') {
                return None;
            }
            out.qresync = Some(QResync {
                uidvalidity,
                modseq,
                known_uids,
            });
        } else {
            // Unknown select-param: reject rather than silently mislead.
            return None;
        }
        p.skip_spaces();
        if p.eof() {
            return None;
        }
    }
    p.skip_spaces();
    if !p.eof() {
        return None;
    }
    Some(out)
}

/// UIDs expunged from `mailbox_id` (slots retired to `None` in the UID
/// history), in ascending order and restricted to `known` when supplied.
/// Drives `VANISHED (EARLIER)`.
fn expunged_uids(fixture: &Fixture, mailbox_id: &str, known: Option<&ResolvedUidSet>) -> Vec<u32> {
    fixture
        .uid_history(mailbox_id)
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| {
            if slot.is_some() {
                return None;
            }
            let uid = u32::try_from(i + 1).expect("uid fits in u32");
            if known.is_none_or(|k| k.matches(uid)) {
                Some(uid)
            } else {
                None
            }
        })
        .collect()
}

/// Compress an ascending UID list into an IMAP sequence-set string,
/// collapsing runs into `lo:hi` and joining with commas
/// (`[1,2,3,7] -> "1:3,7"`). Input must be sorted ascending and
/// non-empty.
fn format_uid_ranges(uids: &[u32]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < uids.len() {
        let lo = uids[i];
        let mut hi = lo;
        while i + 1 < uids.len() && uids[i + 1] == hi + 1 {
            hi = uids[i + 1];
            i += 1;
        }
        if lo == hi {
            parts.push(lo.to_string());
        } else {
            parts.push(format!("{lo}:{hi}"));
        }
        i += 1;
    }
    parts.join(",")
}

/// Render a single `* <seq> FETCH (...)` response line. The returned
/// Pre-computed RFC 822 projection of an email, lazily populated.
/// Pre-fix `RFC822.SIZE` + `BODY[]` + `BODY[HEADER]` + `BODY[TEXT]`
/// on one fetch line called `render_rfc822*` four times; `split_raw`
/// re-scanned the raw block per attr. With this cache each fetch
/// renders once even for raw-bytes emails (one `split_raw`) and
/// even for huge multipart bodies.
struct RenderedRfc822<'a> {
    headers: std::borrow::Cow<'a, [u8]>,
    text: std::borrow::Cow<'a, [u8]>,
    full: std::borrow::Cow<'a, [u8]>,
}

impl<'a> RenderedRfc822<'a> {
    fn for_email(email: &'a Email) -> Self {
        if let Some(raw) = &email.raw_bytes {
            let (h, t) = split_raw(raw);
            return Self {
                headers: h.into(),
                text: t.into(),
                full: raw.as_slice().into(),
            };
        }
        let root = crate::mime::tree(email);
        let headers = canonical_headers(email, &root);
        let text = root.body().to_vec();
        let mut full = Vec::with_capacity(headers.len() + 2 + text.len());
        full.extend_from_slice(headers.as_bytes());
        full.extend_from_slice(b"\r\n");
        full.extend_from_slice(&text);
        Self {
            headers: headers.into_bytes().into(),
            text: text.into(),
            full: full.into(),
        }
    }

    /// The header block with its blank separator line, which RFC 9051
    /// section 6.4.5 includes in every header fetch. A message without
    /// the separator has none to include.
    fn header_section(&self) -> &[u8] {
        &self.full[..self.full.len() - self.text.len()]
    }
}

/// The full assembled RFC 822 message for `email` - headers + body,
/// multipart/mixed when it carries attachments, or the verbatim
/// `raw_bytes` when the fixture set them. Mirrors what `UID FETCH
/// BODY[]` emits, and is shared with the Graph `$value` body-fetch
/// path so the two surfaces agree byte-for-byte.
pub(crate) fn assembled_rfc822(email: &Email) -> Vec<u8> {
    RenderedRfc822::for_email(email).full.into_owned()
}

/// The header block of [`assembled_rfc822`]: what `BODY[HEADER]` emits
/// minus the blank separator line, each field CRLF-terminated. JMAP
/// `header:*` properties read their values from it.
pub(crate) fn assembled_rfc822_headers(email: &Email) -> String {
    render_rfc822_headers(email)
}

/// byte buffer already terminates with `\r\n` and may contain CRLFs inside
/// an IMAP literal block.
fn fetch_response_line(
    seq: u32,
    uid: u32,
    modseq: u64,
    email: &Email,
    attrs: &[FetchAttr],
    omit_header_separator: bool,
) -> Vec<u8> {
    use std::io::Write;

    let mut out = format!("* {seq} FETCH (").into_bytes();
    let mut first = true;
    // Lazy: render only if a body-shaped attr asks for it.
    let mut rendered: Option<RenderedRfc822> = None;
    for attr in attrs {
        if !first {
            out.push(b' ');
        }
        first = false;
        match attr {
            FetchAttr::Uid => {
                write!(out, "UID {uid}").expect("writing to Vec succeeds");
            }
            FetchAttr::Flags => {
                write!(out, "FLAGS ({})", flags_for(email)).expect("writing to Vec succeeds");
            }
            FetchAttr::InternalDate => {
                write!(
                    out,
                    "INTERNALDATE \"{}\"",
                    email.received_at.strftime("%d-%b-%Y %H:%M:%S %z")
                )
                .expect("writing to Vec succeeds");
            }
            FetchAttr::Rfc822Size => {
                let r = rendered.get_or_insert_with(|| RenderedRfc822::for_email(email));
                write!(out, "RFC822.SIZE {}", r.full.len()).expect("writing to Vec succeeds");
            }
            FetchAttr::Envelope => {
                write!(out, "ENVELOPE {}", render_envelope(email))
                    .expect("writing to Vec succeeds");
            }
            FetchAttr::ModSeq => {
                // CONDSTORE per-message modseq: the change counter of
                // this email's last create/update, plus one (see
                // `Fixture::email_modseq`). A baseline message reports
                // `MODSEQ (1)`. Updated messages report their higher modseq.
                write!(out, "MODSEQ ({modseq})").expect("writing to Vec succeeds");
            }
            FetchAttr::BodyStructure => {
                write!(out, "BODYSTRUCTURE {}", render_bodystructure(email))
                    .expect("writing to Vec succeeds");
            }
            FetchAttr::Body { section, partial } => {
                use std::borrow::Cow;
                use std::fmt::Write as _;

                let bytes = match section {
                    BodySection::Full | BodySection::Rfc822 => {
                        let r = rendered.get_or_insert_with(|| RenderedRfc822::for_email(email));
                        Some(Cow::Borrowed(r.full.as_ref()))
                    }
                    BodySection::Header | BodySection::Rfc822Header => {
                        let r = rendered.get_or_insert_with(|| RenderedRfc822::for_email(email));
                        Some(Cow::Borrowed(r.header_section()))
                    }
                    BodySection::HeaderFields { names, exclude } => {
                        let r = rendered.get_or_insert_with(|| RenderedRfc822::for_email(email));
                        let delimiter = &r.header_section()[r.headers.len()..];
                        Some(Cow::Owned(subset_headers(
                            &r.headers, delimiter, names, *exclude,
                        )))
                    }
                    BodySection::Text | BodySection::Rfc822Text => {
                        let r = rendered.get_or_insert_with(|| RenderedRfc822::for_email(email));
                        Some(Cow::Borrowed(r.text.as_ref()))
                    }
                    BodySection::Part(p) => render_part_n(email, p).map(Cow::Owned),
                    BodySection::PartMime(p) => render_part_n_mime(email, p).map(Cow::Owned),
                };
                let mut name = section.fetch_name();
                if let Some(range) = partial {
                    write!(name, "<{}>", range.origin).expect("writing to String succeeds");
                }
                match bytes {
                    Some(bytes) => {
                        // Strip only the empty line, before applying byte
                        // ranges. Raw parts can use LF or lack a separator.
                        let bytes = if omit_header_separator
                            && matches!(
                                section,
                                BodySection::Header
                                    | BodySection::Rfc822Header
                                    | BodySection::HeaderFields { .. }
                                    | BodySection::PartMime(_)
                            ) {
                            split_raw(&bytes).0
                        } else {
                            bytes.as_ref()
                        };
                        let bytes = partial.map_or(bytes, |range| range.slice(bytes));
                        push_fetch_literal(&mut out, &name, bytes);
                    }
                    None => write!(out, "{name} NIL").expect("writing to Vec succeeds"),
                }
            }
        }
    }
    out.extend_from_slice(b")\r\n");
    out
}

fn subset_headers(headers: &[u8], delimiter: &[u8], names: &[String], exclude: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut keep = false;
    for line in headers.split_inclusive(|&b| b == b'\n') {
        if !line.starts_with(b" ") && !line.starts_with(b"\t") {
            keep = line.iter().position(|&b| b == b':').is_some_and(|colon| {
                names
                    .iter()
                    .any(|name| line[..colon].eq_ignore_ascii_case(name.as_bytes()))
                    != exclude
            });
        }
        if keep {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(delimiter);
    out
}

fn push_fetch_literal(out: &mut Vec<u8>, item: &str, bytes: &[u8]) {
    use std::io::Write;

    write!(out, "{item} {{{}}}\r\n", bytes.len()).expect("writing to Vec succeeds");
    out.extend_from_slice(bytes);
}

/// Map fixture keywords to IMAP flag tokens. `$seen` -> `\Seen`,
/// `$flagged` -> `\Flagged`. Anything else is a custom keyword and
/// passes through verbatim.
fn flags_for(email: &Email) -> String {
    let mut tokens: Vec<&str> = email
        .keywords
        .iter()
        .filter(|k| !k.eq_ignore_ascii_case("\\Recent"))
        .map(|k| system_flag_for_keyword(k).map_or(k.as_str(), |(wire, _)| wire))
        .collect();
    tokens.sort_unstable();
    tokens.dedup();
    tokens.join(" ")
}

// ── ENVELOPE emission (RFC 3501 7.4.2) ──────────────────────────────
//
// `ENVELOPE (date subject from sender reply-to to cc bcc in-reply-to
// message-id)`. Address structures are `(name adl mailbox host)`;
// we always emit NIL for the (source-route) adl field. Per RFC 3501,
// when the message has no Sender / Reply-To the server defaults both
// to the From value.
// v0 fixtures are ASCII, so quoted strings (no RFC 2047 / literals)
// suffice; we escape `"` and `\` for safety.

fn render_envelope(email: &Email) -> String {
    envelope_fields(
        Some(email.sent_at),
        email.subject.as_deref(),
        &email.from,
        &email.reply_to,
        &email.to,
        &email.cc,
        &email.bcc,
        &email.in_reply_to,
        &email.message_id,
    )
}

pub(crate) fn render_raw_envelope(message: mail_parser::MessageRef<'_>) -> String {
    let parsed = crate::fixture::parse_message_headers(message);
    envelope_fields(
        parsed.sent_at,
        parsed.subject.as_deref(),
        &parsed.from,
        &parsed.reply_to,
        &parsed.to,
        &parsed.cc,
        &parsed.bcc,
        &parsed.in_reply_to,
        &parsed.message_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn envelope_fields(
    date: Option<jiff::Timestamp>,
    subject: Option<&str>,
    from: &[Address],
    reply_to: &[Address],
    to: &[Address],
    cc: &[Address],
    bcc: &[Address],
    in_reply_to: &[String],
    message_id: &[String],
) -> String {
    let date = imap_nstring(date.map(crate::timeutil::rfc2822).as_deref());
    let subject = imap_nstring(subject);
    let from = imap_addr_list(from.iter());
    // Sender and absent Reply-To default to From (RFC 3501 7.4.2).
    let sender = &from;
    let reply_to = if reply_to.is_empty() {
        from.clone()
    } else {
        imap_addr_list(reply_to.iter())
    };
    let to = imap_addr_list(to.iter());
    let cc = imap_addr_list(cc.iter());
    let bcc = imap_addr_list(bcc.iter());
    let in_reply_to = imap_nstring_join(in_reply_to);
    let message_id = imap_nstring_join(message_id);
    format!(
        "({date} {subject} {from} {sender} {reply_to} {to} {cc} {bcc} {in_reply_to} {message_id})"
    )
}

/// Frame a projected mailbox path. Modified UTF-7 uses printable ASCII,
/// so the wire mailbox always fits in an ordinary quoted string.
fn quote_mailbox(path: &str) -> String {
    imap_nstring(Some(&utf7::encode(path)))
}

/// Quote an astring, using a literal when quoted syntax cannot carry it.
fn imap_astring(s: &str) -> String {
    if !s.is_ascii() || s.contains(['\r', '\n']) {
        format!("{{{}}}\r\n{s}", s.len())
    } else {
        imap_nstring(Some(s))
    }
}

/// IMAP `nstring`: a quoted string, or the bare atom `NIL` for the
/// absent value. Escapes `"` and `\` per RFC 3501 quoted-string
/// rules.
fn imap_nstring(s: Option<&str>) -> String {
    match s {
        None => "NIL".to_string(),
        Some(s) => {
            let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{escaped}\"")
        }
    }
}

/// Join a multi-value header (`References`-style) into a single
/// nstring, or `NIL` when empty. ENVELOPE carries `in-reply-to` and
/// `message-id` as single strings.
fn imap_nstring_join(parts: &[String]) -> String {
    if parts.is_empty() {
        "NIL".to_string()
    } else {
        imap_nstring(Some(&parts.join(" ")))
    }
}

/// An ENVELOPE address list: `NIL` when empty, else a parenthesised
/// run of address structures with no separators between them.
fn imap_addr_list<'a>(addrs: impl Iterator<Item = &'a Address>) -> String {
    let mut peekable = addrs.peekable();
    if peekable.peek().is_none() {
        return "NIL".to_string();
    }
    let mut out = String::from("(");
    for a in peekable {
        out.push_str(&imap_addr(a));
    }
    out.push(')');
    out
}

/// One ENVELOPE address structure `(name adl mailbox host)`. `adl`
/// (source route) is always NIL. The address splits on the last `@`
/// into mailbox + host; an address with no `@` keeps the whole thing
/// as the mailbox and emits NIL host.
fn imap_addr(a: &Address) -> String {
    let name = imap_nstring(a.name.as_deref());
    let (mailbox, host) = match a.email.rsplit_once('@') {
        Some((m, h)) => (imap_nstring(Some(m)), imap_nstring(Some(h))),
        None => (imap_nstring(Some(&a.email)), "NIL".to_string()),
    };
    format!("({name} NIL {mailbox} {host})")
}

// ── RFC 822 emission ────────────────────────────────────────────────
//
// Hand-rolled to keep the dep surface small. v0
// fixtures are ASCII-only, so we don't need RFC 2047 encoded-words or
// header line folding. When fixtures grow non-ASCII subjects or
// multipart bodies, this is the moment to swap in `mail-builder`.

// `render_rfc822` removed: callers now go through
// `RenderedRfc822::for_email`, which composes headers + text once
// and exposes both pieces alongside the full block. Unit tests
// in this module that needed the legacy entry point were updated
// to call `RenderedRfc822::for_email(email).full` instead.

/// Split a raw message at its blank line. Keep the last header's line
/// ending in the header slice, and treat an unterminated block as
/// headers only.
pub(crate) fn split_raw(raw: &[u8]) -> (&[u8], &[u8]) {
    // Recognize LF and CRLF, including an empty header block.
    let mut offset = 0;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        if matches!(line, b"\r\n" | b"\n") {
            return (&raw[..offset], &raw[offset + line.len()..]);
        }
        offset += line.len();
    }
    (raw, b"")
}

fn render_rfc822_headers(email: &Email) -> String {
    if let Some(raw) = &email.raw_bytes {
        return String::from_utf8_lossy(split_raw(raw).0).into_owned();
    }
    canonical_headers(email, &crate::mime::tree(email))
}

/// The header block of a structured email whose MIME tree is `root`.
fn canonical_headers(email: &Email, root: &crate::mime::Entity) -> String {
    let mut out = String::new();
    let mut push = |name: &str, value: &str| {
        if !email
            .extra_headers
            .iter()
            .any(|(raw, _)| raw.eq_ignore_ascii_case(name))
        {
            push_header(&mut out, name, value);
        }
    };
    if !email.from.is_empty() {
        push("From", &format_address_list(&email.from));
    }
    if !email.to.is_empty() {
        push("To", &format_address_list(&email.to));
    }
    if !email.cc.is_empty() {
        push("Cc", &format_address_list(&email.cc));
    }
    if !email.bcc.is_empty() {
        push("Bcc", &format_address_list(&email.bcc));
    }
    if !email.reply_to.is_empty() {
        push("Reply-To", &format_address_list(&email.reply_to));
    }
    push("Date", &crate::timeutil::rfc2822(email.sent_at));
    if let Some(subject) = &email.subject {
        push("Subject", subject);
    }
    if !email.message_id.is_empty() {
        push("Message-ID", &email.message_id.join(" "));
    }
    if !email.in_reply_to.is_empty() {
        push("In-Reply-To", &email.in_reply_to.join(" "));
    }
    if !email.references.is_empty() {
        push("References", &email.references.join(" "));
    }
    // Raw values carry their own leading whitespace and folds (RFC 8621
    // section 4.1.2.1), so they follow the colon with nothing added.
    for (name, raw) in &email.extra_headers {
        out.push_str(name);
        out.push(':');
        out.push_str(raw);
        out.push_str("\r\n");
    }
    push_header(&mut out, "MIME-Version", "1.0");
    // The root entity's own fields (Content-Type, and the transfer
    // encoding of a single-leaf body) come from the shared MIME tree.
    for (name, value) in &root.headers {
        push_header(&mut out, name, value);
    }
    out
}

/// Render the shared MIME tree. Keep the opaque fault-injection
/// fixture's historical single-leaf description.
fn render_bodystructure(email: &Email) -> String {
    if let Some(raw) = &email.raw_bytes
        && email.raw_mime.is_none()
    {
        return body_structure_text_leaf(raw, "8BIT", &[("CHARSET", "utf-8")]);
    }
    crate::mime::tree(email).bodystructure()
}

fn body_structure_text_leaf(body: &[u8], encoding: &str, params: &[(&str, &str)]) -> String {
    let octets = body.len();
    let lines = body.windows(2).filter(|&pair| pair == b"\r\n").count()
        + usize::from(!body.is_empty() && !body.ends_with(b"\r\n"));
    format!(
        "(\"TEXT\" \"PLAIN\" {} NIL NIL \"{encoding}\" {octets} {lines})",
        format_params(params)
    )
}

fn format_params(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return "NIL".to_string();
    }
    let mut out = String::from("(");
    for (i, (k, v)) in params.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("\"{}\" \"{v}\"", k.to_uppercase()));
    }
    out.push(')');
    out
}

/// Return the wire bytes for `BODY[section]`: the entity body the
/// section path resolves to in the shared MIME tree (a leaf's
/// transfer-encoded payload, or a nested multipart's framed body).
/// Returns `None` for a path the tree does not hold.
fn render_part_n(email: &Email, path: &[u32]) -> Option<Vec<u8>> {
    if let Some(raw) = &email.raw_bytes
        && email.raw_mime.is_none()
    {
        return (path == [1]).then(|| split_raw(raw).1.to_vec());
    }
    crate::mime::tree(email)
        .section(path)
        .map(|e| e.body().to_vec())
}

/// Return the MIME header block for `BODY[section.MIME]` (the
/// entity's own Content-Type / Content-Transfer-Encoding / optional
/// Content-Disposition / -ID fields, terminated by a blank line). For a
/// single-leaf message, section `1` is the message body and its fields
/// are the message-level Content-Type and -Encoding pair.
fn render_part_n_mime(email: &Email, path: &[u32]) -> Option<Vec<u8>> {
    if let Some(raw) = &email.raw_bytes
        && email.raw_mime.is_none()
    {
        return (path == [1]).then(|| raw[..raw.len() - split_raw(raw).1.len()].to_vec());
    }
    crate::mime::tree(email)
        .section(path)
        .map(crate::mime::Entity::mime_header_block)
}

/// The attachment a `BODY[section]` path resolves to, if any, for the
/// per-attachment latency knob.
fn section_attachment<'a>(email: &'a Email, path: &[u32]) -> Option<&'a Attachment> {
    if email.raw_bytes.is_some() && email.raw_mime.is_none() {
        return None;
    }
    let root = crate::mime::tree(email);
    match &root.section(path)?.kind {
        crate::mime::Kind::Leaf(l) => match l.role {
            crate::mime::Role::Attachment(i) => {
                if email.raw_mime.is_some() {
                    let mut leaves = Vec::new();
                    root.leaves(&mut leaves);
                    if !leaves.iter().any(|leaf| std::ptr::eq(*leaf, l.as_ref())) {
                        return None;
                    }
                }
                email.attachments.get(i)
            }
            _ => None,
        },
        crate::mime::Kind::Multipart { .. } => None,
    }
}

/// `1.2.3` spelling of a section path.
fn section_string(path: &[u32]) -> String {
    path.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

fn push_header(out: &mut String, name: &str, value: &str) {
    out.push_str(name);
    out.push_str(": ");
    out.push_str(value);
    out.push_str("\r\n");
}

fn format_address(a: &Address) -> String {
    match &a.name {
        // A display name holding an RFC 5322 special (a comma above all)
        // is a quoted-string, or a parser reads `Doe, Jane <j@x>` as two
        // addresses. A plain phrase stays bare, as fixtures have always
        // rendered.
        Some(name)
            if name.contains([
                '(', ')', '<', '>', '[', ']', ':', ';', '@', '\\', ',', '.', '"',
            ]) =>
        {
            format!(
                "\"{}\" <{}>",
                name.replace('\\', "\\\\").replace('"', "\\\""),
                a.email
            )
        }
        Some(name) => format!("{name} <{}>", a.email),
        None => format!("<{}>", a.email),
    }
}

pub(crate) fn format_address_list(xs: &[Address]) -> String {
    xs.iter().map(format_address).collect::<Vec<_>>().join(", ")
}

fn strip_list_prefix<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = name.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

/// Match the glob against a decoded path. Literal comparisons fold only
/// ASCII, and the hierarchy separator is a single ASCII byte.
fn pattern_matches(pattern: &str, candidate: &str) -> bool {
    let first_wildcard = pattern.find(['*', '%']).unwrap_or(pattern.len());
    let (prefix, pattern) = pattern.split_at(first_wildcard);
    let Some(candidate) = strip_list_prefix(candidate, prefix) else {
        return false;
    };
    match pattern {
        "" => return candidate.is_empty(),
        "*" => return true,
        "%" => return !candidate.contains('/'),
        _ => {}
    }

    // Row i says whether the first i candidate bytes match the tokens
    // seen so far. Wildcards extend this row, literals use the prior row.
    let mut matched = vec![false; candidate.len() + 1];
    matched[0] = true;
    for token in pattern.bytes() {
        match token {
            b'*' | b'%' => {
                for (i, byte) in candidate.bytes().enumerate() {
                    matched[i + 1] |= matched[i] && (token == b'*' || byte != b'/');
                }
            }
            literal => {
                for (i, byte) in candidate.bytes().enumerate().rev() {
                    matched[i + 1] = matched[i] && literal.eq_ignore_ascii_case(&byte);
                }
                matched[0] = false;
            }
        }
    }
    matched[candidate.len()]
}

fn strip_crlf(s: &str) -> &str {
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

#[derive(Debug)]
struct Parsed<'a> {
    tag: &'a str,
    command: &'a str,
    args: &'a str,
}

/// Split a command line into tag / command / rest. Returns `None` if
/// the line is empty or has no command word.
/// The command reader already trimmed the final line's trailing spaces;
/// trimming here would cut into a literal that ends the command.
fn parse_command_line(line: &str) -> Option<Parsed<'_>> {
    if line.is_empty() {
        return None;
    }
    let (tag, rest) = line.split_once(' ')?;
    let rest = rest.trim_start_matches(' ');
    if rest.is_empty() {
        return None;
    }
    let (command, args) = match rest.split_once(' ') {
        Some((c, a)) => (c, a.trim_start_matches(' ')),
        None => (rest, ""),
    };
    Some(Parsed { tag, command, args })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{Account, Fixture};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Test-local stand-in for the old `Utc.with_ymd_and_hms`.
    fn utc_ymd_hms(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Option<jiff::Timestamp> {
        crate::timeutil::ymd_hms(y, mo, d, h, mi, s)
    }

    fn fixture() -> crate::shared::FixtureHandle {
        crate::shared::handle(Fixture {
            name: "t".into(),
            quirks: Default::default(),
            imap: crate::fixture::ImapConfig::default(),
            identity: crate::fixture::FixtureIdentity::default(),
            reset_epoch: 0,
            calendar_delta: Default::default(),
            state_seed: "s1".into(),
            accounts: vec![Account {
                id: "a".into(),
                name: "a@b".into(),
                is_personal: true,
                primary: true,
            }],
            mailboxes: vec![],
            emails: vec![],
            oauth: crate::fixture::OAuthConfig::default(),
            jmap: crate::fixture::JmapConfig::default(),
            caldav: crate::fixture::CalDavConfig::default(),
            smtp: crate::fixture::SmtpConfig::default(),
            announce: vec![],
            discovery: crate::fixture::DiscoveryConfig::default(),
            downloads: Default::default(),
            calendars: vec![],
            events: vec![],
            account_logs: Default::default(),
            change_script: Vec::new(),
            contact_folders: vec![],
            contacts: vec![],
            contact_groups: vec![],
            other_contacts: vec![],
            directory_people: vec![],
            categories: vec![],
            groups: vec![],
            acls: vec![],
            public_folders: vec![],
            public_items: vec![],
            send_as: vec![],
            mailbox_uid_history: HashMap::new(),
            synthetic_event_seq: 0,
            synthetic_email_seq: 0,
            synthetic_category_seq: 0,
            synthetic_contact_seq: 0,
            synthetic_mailbox_seq: 0,
            uploaded_blobs: std::collections::BTreeMap::new(),
            gmail_labels: std::collections::BTreeMap::new(),
            observed: crate::fixture::Observed::default(),
            replaced_email_ids: std::collections::BTreeSet::new(),
        })
    }

    fn fixture_with_folders() -> crate::shared::FixtureHandle {
        use crate::fixture::{Body, Email, Mailbox};
        let ts = utc_ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        let mk_email = |id: &str, mailbox: &str, seen: bool| Email {
            id: id.into(),
            account_id: "a".into(),
            thread_id: format!("t-{id}"),
            mailbox_ids: vec![mailbox.into()],
            keywords: if seen { vec!["$seen".into()] } else { vec![] },
            received_at: ts,
            sent_at: ts,
            from: vec![],
            to: vec![],
            cc: vec![],
            bcc: vec![],
            reply_to: vec![],
            subject: None,
            preview: None,
            message_id: vec![],
            in_reply_to: vec![],
            references: vec![],
            has_attachment: false,
            body: Body::text("x".into()),
            attachments: vec![],
            raw_bytes: None,
            raw_mime: None,
            import_blob_id: None,
            extra_headers: Vec::new(),
            reaction_type: None,
            gmail_category: None,
            graph_importance: Default::default(),
            graph_read_receipt_requested: false,
            graph_last_verb_executed: None,
            graph_extended_properties: Vec::new(),
            graph_id: None,
            reaction_count: None,
        };
        let mut fix = Fixture {
            name: "f".into(),
            quirks: Default::default(),
            imap: crate::fixture::ImapConfig::default(),
            identity: crate::fixture::FixtureIdentity::default(),
            reset_epoch: 0,
            calendar_delta: Default::default(),
            state_seed: "s1".into(),
            accounts: vec![Account {
                id: "a".into(),
                name: "a@b".into(),
                is_personal: true,
                primary: true,
            }],
            mailboxes: vec![
                Mailbox {
                    id: "mb-inbox".into(),
                    account_id: "a".into(),
                    name: "Inbox".into(),
                    role: Some(Role::Inbox),
                    parent_id: None,
                    sort_order: Some(0),
                    is_subscribed: true,
                },
                Mailbox {
                    id: "mb-archive".into(),
                    account_id: "a".into(),
                    name: "Archive".into(),
                    role: Some(Role::Archive),
                    parent_id: None,
                    sort_order: Some(1),
                    is_subscribed: true,
                },
                Mailbox {
                    id: "mb-projects".into(),
                    account_id: "a".into(),
                    name: "Projects".into(),
                    role: None,
                    parent_id: None,
                    sort_order: Some(2),
                    is_subscribed: true,
                },
                Mailbox {
                    id: "mb-rust".into(),
                    account_id: "a".into(),
                    name: "Rust".into(),
                    role: None,
                    parent_id: Some("mb-projects".into()),
                    sort_order: Some(3),
                    is_subscribed: true,
                },
            ],
            emails: vec![
                mk_email("e1", "mb-inbox", true),
                mk_email("e2", "mb-inbox", false),
                mk_email("e3", "mb-archive", true),
            ],
            oauth: crate::fixture::OAuthConfig::default(),
            jmap: crate::fixture::JmapConfig::default(),
            caldav: crate::fixture::CalDavConfig::default(),
            smtp: crate::fixture::SmtpConfig::default(),
            announce: vec![],
            discovery: crate::fixture::DiscoveryConfig::default(),
            downloads: Default::default(),
            calendars: vec![],
            events: vec![],
            account_logs: Default::default(),
            change_script: Vec::new(),
            contact_folders: vec![],
            contacts: vec![],
            contact_groups: vec![],
            other_contacts: vec![],
            directory_people: vec![],
            categories: vec![],
            groups: vec![],
            acls: vec![],
            public_folders: vec![],
            public_items: vec![],
            send_as: vec![],
            mailbox_uid_history: HashMap::new(),
            synthetic_event_seq: 0,
            synthetic_email_seq: 0,
            synthetic_category_seq: 0,
            synthetic_contact_seq: 0,
            synthetic_mailbox_seq: 0,
            uploaded_blobs: std::collections::BTreeMap::new(),
            gmail_labels: std::collections::BTreeMap::new(),
            observed: crate::fixture::Observed::default(),
            replaced_email_ids: std::collections::BTreeSet::new(),
        };
        // Test fixture - rebuild as if loaded.
        fix.rebuild_uid_history();
        fix.observe_all();
        crate::shared::handle(fix)
    }

    #[test]
    fn parses_simple_command() {
        let p = parse_command_line("a1 CAPABILITY").unwrap();
        assert_eq!(p.tag, "a1");
        assert_eq!(p.command, "CAPABILITY");
        assert_eq!(p.args, "");
    }

    #[test]
    fn parses_command_with_args() {
        let p = parse_command_line("tag2 LOGIN \"user\" \"pass\"").unwrap();
        assert_eq!(p.tag, "tag2");
        assert_eq!(p.command, "LOGIN");
        assert_eq!(p.args, "\"user\" \"pass\"");
    }

    #[test]
    fn empty_or_tagless_returns_none() {
        assert!(parse_command_line("").is_none());
        assert!(parse_command_line("   ").is_none());
        assert!(parse_command_line("onlytag").is_none());
    }

    /// Drive a connection over a duplex stream. Returns the bytes the
    /// server emitted in response to `script`, after closing the client
    /// half so the server's read loop terminates.
    async fn run_script(script: &[u8]) -> String {
        run_script_with(script, fixture()).await
    }

    async fn run_script_with(script: &[u8], fix: crate::shared::FixtureHandle) -> String {
        let (server, mut client) = tokio::io::duplex(8192);
        let (_tx, rx) = watch::channel(false);
        let server_task = tokio::spawn(async move {
            let mut rx = rx;
            serve_connection(server, Handles::new(fix), &mut rx).await
        });

        client.write_all(script).await.unwrap();
        client.shutdown().await.unwrap();

        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        server_task.await.unwrap().unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[tokio::test]
    async fn greeting_emitted_immediately() {
        let out = run_script(b"").await;
        assert_eq!(out, GREETING);
    }

    #[tokio::test]
    async fn capability_returns_advertised_set() {
        let out = run_script(b"a1 CAPABILITY\r\n").await;
        assert!(out.contains(GREETING));
        assert!(
            out.contains(
                "* CAPABILITY IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400\r\n"
            ),
            "got: {out:?}"
        );
        assert!(out.contains("a1 OK CAPABILITY completed\r\n"));
        // STARTTLS is banned only because this connection has no TLS
        // acceptor; `tests/imap_tls.rs` covers the advertised case.
        for k in ["STARTTLS", "COMPRESS", "NOTIFY", "APPEND"] {
            assert!(
                !out.split_ascii_whitespace().any(|word| word == k),
                "advertised banned capability {k}: {out:?}"
            );
        }
    }

    #[tokio::test]
    async fn starttls_without_acceptor_is_bad() {
        let out = run_script(b"a STARTTLS\r\nb NOOP\r\n").await;
        assert!(out.contains("a BAD STARTTLS not supported\r\n"), "{out:?}");
        assert!(out.contains("b OK NOOP completed"));
    }

    #[tokio::test]
    async fn noop_acks_with_tag() {
        let out = run_script(b"x NOOP\r\n").await;
        assert!(out.contains("x OK NOOP completed\r\n"));
    }

    #[tokio::test]
    async fn logout_emits_bye_and_closes() {
        let out = run_script(b"q LOGOUT\r\n").await;
        assert!(out.contains("* BYE saehrimnir signing off\r\n"));
        assert!(out.contains("q OK LOGOUT completed\r\n"));
    }

    #[tokio::test]
    async fn logout_truncates_subsequent_commands() {
        let out = run_script(b"q LOGOUT\r\nx2 NOOP\r\n").await;
        assert!(out.contains("q OK LOGOUT completed\r\n"));
        assert!(!out.contains("x2 OK"));
    }

    #[tokio::test]
    async fn unknown_command_is_bad_not_close() {
        let out = run_script(b"a COMPRESS DEFLATE\r\nb NOOP\r\n").await;
        assert!(out.contains("a BAD COMPRESS not implemented"));
        assert!(out.contains("b OK NOOP completed"));
    }

    #[tokio::test]
    async fn case_insensitive_command_matching() {
        let out = run_script(b"a1 capability\r\n").await;
        assert!(out.contains("a1 OK CAPABILITY completed"));
    }

    // ── Auth tests ──────────────────────────────────────────────────

    #[tokio::test]
    async fn login_accepts_any_credential() {
        let out = run_script(b"a LOGIN \"alice\" \"hunter2\"\r\n").await;
        assert!(
            out.contains(
                "a OK [CAPABILITY IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400] LOGIN completed"
            ),
            "got: {out:?}"
        );
    }

    #[tokio::test]
    async fn login_rejected_after_already_authenticated() {
        let out = run_script(b"a LOGIN \"u\" \"p\"\r\nb LOGIN \"u\" \"p\"\r\n").await;
        assert!(out.contains("a OK"));
        assert!(out.contains("b BAD LOGIN only valid pre-auth"));
    }

    #[tokio::test]
    async fn authenticate_plain_with_initial_response() {
        // SASL-IR path: client sends the encoded credential on the
        // same line, so the server should not prompt.
        let out = run_script(b"a AUTHENTICATE PLAIN AGFsaWNlAGh1bnRlcg==\r\n").await;
        assert!(
            out.contains(
                "a OK [CAPABILITY IMAP4REV1 AUTH=PLAIN AUTH=LOGIN AUTH=XOAUTH2 AUTH=OAUTHBEARER SASL-IR IDLE ENABLE CONDSTORE QRESYNC MOVE UIDPLUS NAMESPACE ACL APPENDLIMIT=26214400] PLAIN authentication accepted"
            ),
            "got: {out:?}"
        );
        // No `+` prompt expected.
        assert!(!out.contains("\r\n+\r\n") && !out.starts_with("+\r\n"));
    }

    #[tokio::test]
    async fn authenticate_plain_with_continuation() {
        // Client uses the two-step flow: AUTHENTICATE alone, then sends
        // the base64 in a follow-up line.
        let out = run_script(b"a AUTHENTICATE PLAIN\r\nAGFsaWNlAGh1bnRlcg==\r\n").await;
        assert!(
            out.contains("+\r\n"),
            "expected continuation prompt: {out:?}"
        );
        assert!(out.contains("a OK") && out.contains("PLAIN authentication accepted"));
    }

    #[tokio::test]
    async fn authenticate_can_be_aborted_with_star() {
        let out = run_script(b"a AUTHENTICATE PLAIN\r\n*\r\n").await;
        assert!(out.contains("a BAD AUTHENTICATE aborted"));
    }

    #[tokio::test]
    async fn authenticate_unsupported_mechanism_returns_no() {
        let out = run_script(b"a AUTHENTICATE GSSAPI\r\n").await;
        assert!(out.contains("a NO unsupported SASL mechanism"));
    }

    #[tokio::test]
    async fn authenticate_xoauth2_and_oauthbearer_accepted() {
        let out = run_script(b"a AUTHENTICATE XOAUTH2 dXNlcj1hbGljZQ==\r\n").await;
        assert!(out.contains("a OK") && out.contains("XOAUTH2"));

        let out = run_script(b"a AUTHENTICATE OAUTHBEARER bjpob3N0PWE=\r\n").await;
        assert!(out.contains("a OK") && out.contains("OAUTHBEARER"));
    }

    #[tokio::test]
    async fn enable_qresync_echoes_back() {
        let out = run_script(b"a LOGIN \"u\" \"p\"\r\nb ENABLE QRESYNC\r\n").await;
        assert!(out.contains("* ENABLED QRESYNC\r\n"), "got: {out:?}");
        assert!(out.contains("b OK ENABLE completed"));
    }

    #[tokio::test]
    async fn enable_unknown_extension_silently_dropped_but_command_succeeds() {
        // Per RFC 5161 the server must not list unknown extensions in
        // the * ENABLED response. The OK still completes.
        let out = run_script(b"a LOGIN \"u\" \"p\"\r\nb ENABLE WAFFLE\r\n").await;
        assert!(!out.contains("WAFFLE"));
        assert!(out.contains("b OK ENABLE completed"));
    }

    #[tokio::test]
    async fn enable_pre_auth_is_bad() {
        let out = run_script(b"a ENABLE QRESYNC\r\n").await;
        assert!(out.contains("a BAD ENABLE requires authentication"));
    }

    // ── LIST / STATUS tests ────────────────────────────────────────

    #[tokio::test]
    async fn list_pre_auth_is_bad() {
        let out = run_script(b"a LIST \"\" \"*\"\r\n").await;
        assert!(out.contains("a BAD LIST requires authentication"));
    }

    #[tokio::test]
    async fn list_emits_every_fixture_mailbox_with_attributes() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb LIST \"\" \"*\"\r\nq LOGOUT\r\n",
            fixture_with_folders(),
        )
        .await;
        // Inbox is forced to "INBOX" and tagged \Inbox.
        assert!(
            out.contains("* LIST (\\Inbox) \"/\" \"INBOX\"\r\n"),
            "got: {out:?}"
        );
        assert!(out.contains("* LIST (\\Archive) \"/\" \"Archive\"\r\n"));
        // Plain folders carry no attributes; nested ones use `/`.
        assert!(out.contains("* LIST () \"/\" \"Projects\"\r\n"));
        assert!(out.contains("* LIST () \"/\" \"Projects/Rust\"\r\n"));
        assert!(out.contains("b OK LIST completed"));
    }

    #[tokio::test]
    async fn list_empty_pattern_returns_delimiter_only() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb LIST \"\" \"\"\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* LIST (\\Noselect) \"/\" \"\"\r\n"));
        assert!(out.contains("b OK LIST completed"));
    }

    #[tokio::test]
    async fn list_exact_pattern_matches_one_folder() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb LIST \"\" \"INBOX\"\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* LIST (\\Inbox) \"/\" \"INBOX\"\r\n"));
        assert!(!out.contains("Archive"));
    }

    #[tokio::test]
    async fn status_returns_messages_unseen_uids() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb STATUS \"INBOX\" (MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)\r\n",
            fixture_with_folders(),
        )
        .await;
        // Inbox has two emails (one $seen, one not). UIDNEXT = exists+1.
        assert!(
            out.contains(
                "* STATUS \"INBOX\" (MESSAGES 2 UNSEEN 1 UIDNEXT 3 UIDVALIDITY 1 HIGHESTMODSEQ 1)"
            ),
            "got: {out:?}"
        );
        assert!(out.contains("b OK STATUS completed"));
    }

    #[tokio::test]
    async fn status_unknown_mailbox_returns_no() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb STATUS \"Ghost\" (MESSAGES)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("b NO STATUS unknown mailbox"));
    }

    #[tokio::test]
    async fn status_pre_auth_is_bad() {
        let out = run_script(b"a STATUS \"INBOX\" (MESSAGES)\r\n").await;
        assert!(out.contains("a BAD STATUS requires authentication"));
    }

    #[test]
    fn parse_two_astrings_handles_quoted_and_atom() {
        assert_eq!(
            parse_two_astrings("\"\" \"*\""),
            Some((String::new(), "*".to_string()))
        );
        assert_eq!(
            parse_two_astrings("ref pat"),
            Some(("ref".to_string(), "pat".to_string()))
        );
        assert_eq!(parse_two_astrings("\"unterminated"), None);
    }

    #[test]
    fn parse_status_args_extracts_name_and_items() {
        let p = parse_status_args("\"INBOX\" (MESSAGES UNSEEN)", false).unwrap();
        assert_eq!(p.name, "INBOX");
        assert_eq!(p.items, [StatusItem::Messages, StatusItem::Unseen]);
    }

    #[test]
    fn pattern_matches_handles_star() {
        assert!(pattern_matches("*", "anything"));
        assert!(pattern_matches("INBOX", "INBOX"));
        assert!(pattern_matches("Inbox*", "Inbox/Sub"));
        assert!(pattern_matches("*Sub", "Inbox/Sub"));
        assert!(pattern_matches("INBOX", "Inbox"));
    }

    // ── SELECT / UID SEARCH tests ──────────────────────────────────

    #[tokio::test]
    async fn select_inbox_emits_required_untagged_responses() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nq LOGOUT\r\n",
            fixture_with_folders(),
        )
        .await;
        // Inbox has 2 emails, one $seen.
        assert!(out.contains("* 2 EXISTS\r\n"), "got: {out:?}");
        assert!(out.contains("* 0 RECENT\r\n"));
        assert!(out.contains("* FLAGS (\\Seen \\Flagged \\Draft \\Answered \\Deleted)\r\n"));
        assert!(out.contains("* OK [PERMANENTFLAGS"));
        assert!(out.contains("* OK [UIDVALIDITY 1]"));
        assert!(out.contains("* OK [UIDNEXT 3]"));
        assert!(out.contains("* OK [HIGHESTMODSEQ 1]"));
        // First unseen is the second email (e2; e1 has $seen).
        assert!(out.contains("* OK [UNSEEN 2]"));
        assert!(out.contains("b OK [READ-WRITE] SELECT completed"));
    }

    #[tokio::test]
    async fn examine_returns_read_only() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb EXAMINE \"INBOX\"\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("b OK [READ-ONLY] EXAMINE completed"));
    }

    #[tokio::test]
    async fn select_unknown_mailbox_returns_no_and_drops_to_authenticated() {
        // After NO SELECT, UID SEARCH (which requires Selected) should
        // also reject.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"Ghost\"\r\nc UID SEARCH ALL\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("b NO SELECT unknown mailbox"));
        assert!(out.contains("c BAD UID requires SELECT"));
    }

    #[tokio::test]
    async fn uid_search_all_returns_uids_in_ascending_order() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID SEARCH ALL\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* SEARCH 1 2\r\n"), "got: {out:?}");
        assert!(out.contains("c OK UID SEARCH completed"));
    }

    #[tokio::test]
    async fn uid_search_range_filters_to_lo_hi() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID SEARCH 2:*\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* SEARCH 2\r\n"), "got: {out:?}");
    }

    #[tokio::test]
    async fn uid_search_empty_match_emits_bare_search_line() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID SEARCH UID 98:99\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* SEARCH\r\n"));
        assert!(out.contains("c OK UID SEARCH completed"));
    }

    /// `99:*` past the last message is `2:99` once `*` is the last
    /// sequence number, so it names the last message, not nothing.
    #[tokio::test]
    async fn uid_search_star_past_the_end_names_the_last_message() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID SEARCH 99:*\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* SEARCH 2\r\n"), "{out}");
    }

    #[tokio::test]
    async fn uid_search_since_uses_received_at() {
        // Fixture timestamps are 2026-01-15. Anything later returns
        // empty.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID SEARCH SINCE 16-Jan-2026\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* SEARCH\r\n"));

        // Anything earlier returns both UIDs.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID SEARCH SINCE 1-Jan-2026\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* SEARCH 1 2"));
    }

    #[tokio::test]
    async fn close_returns_to_authenticated() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc CLOSE\r\nd UID SEARCH ALL\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("c OK CLOSE completed"));
        assert!(out.contains("d BAD UID requires SELECT"));
    }

    #[tokio::test]
    async fn select_pre_auth_is_bad() {
        let out = run_script(b"a SELECT \"INBOX\"\r\n").await;
        assert!(out.contains("a BAD SELECT requires authentication"));
    }

    #[test]
    fn parse_uid_search_reads_the_rfc3501_grammar() {
        let ok = |s: &str| parse_uid_search(s).unwrap_or_else(|e| panic!("{s}: {e:?}"));
        assert!(matches!(ok("ALL").as_slice(), [SearchKey::All]));
        assert!(matches!(ok("1:*").as_slice(), [SearchKey::Seq(_)]));
        assert!(matches!(ok("UID 3:7").as_slice(), [SearchKey::Uid(_)]));
        assert!(matches!(
            ok("uid 1:5 since 1-Jan-2026").as_slice(),
            [
                SearchKey::Uid(_),
                SearchKey::Date(DateSource::Internal, DateCmp::Since, _)
            ]
        ));
        // Quoted strings with escapes, left-nested OR
        // over parenthesised groups, NOT, unquoted SENT* dates.
        assert!(matches!(
            ok(r#"OR (OR (FROM "a \"b\"") (FROM "c")) (FROM "d")"#).as_slice(),
            [SearchKey::Or(..)]
        ));
        assert!(matches!(
            ok("NOT (KEYWORD $Important) SENTSINCE 1-Jan-2026 SENTBEFORE 2-Jan-2026").as_slice(),
            [SearchKey::Not(_), SearchKey::Date(..), SearchKey::Date(..)]
        ));
        assert!(matches!(
            ok("CHARSET UTF-8 SUBJECT hello").as_slice(),
            [SearchKey::Header { .. }]
        ));
        assert_eq!(
            parse_uid_search("CHARSET KOI8-R ALL").err(),
            Some(SearchRefusal::BadCharset)
        );
        for bad in [
            "",
            "UID",
            "SINCE",
            "SINCE 32-Jan-2026",
            "FROM",
            "BOGUS",
            "()",
            "(ALL",
            "OR ALL",
            "LARGER x",
            "SUBJECT {5}",
            "FROM \"unterminated",
            "0",
        ] {
            assert_eq!(
                parse_uid_search(bad).err(),
                Some(SearchRefusal::Bad),
                "{bad}"
            );
        }
    }

    /// A bare sequence set names sequence numbers, `UID <set>` names
    /// UIDs; once UID 1 is expunged the two diverge (seq 1 = UID 2).
    #[tokio::test]
    async fn uid_search_tells_sequence_numbers_from_uids() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\n\
              c UID STORE 1 +FLAGS (\\Deleted)\r\nd UID EXPUNGE 1\r\n\
              e UID SEARCH 1\r\nf UID SEARCH UID 1\r\ng UID SEARCH UID 2:*\r\n\
              h UID SEARCH *\r\ni UID SEARCH UID 5:*\r\n",
            fixture_with_folders(),
        )
        .await;
        let line = |tag: &str| -> String {
            let lines: Vec<&str> = out.split("\r\n").collect();
            let i = lines
                .iter()
                .position(|l| l.starts_with(&format!("{tag} OK UID SEARCH")))
                .unwrap_or_else(|| panic!("{tag} missing: {out}"));
            lines[i - 1].to_string()
        };
        assert_eq!(line("e"), "* SEARCH 2", "{out}");
        assert_eq!(line("f"), "* SEARCH", "{out}");
        assert_eq!(line("g"), "* SEARCH 2", "{out}");
        assert_eq!(line("h"), "* SEARCH 2", "{out}");
        // `5:*` with last UID 2 is `2:5` (RFC 3501 section 9).
        assert_eq!(line("i"), "* SEARCH 2", "{out}");
    }

    // ── UID FETCH tests ────────────────────────────────────────────

    #[tokio::test]
    async fn uid_fetch_emits_uid_flags_internaldate_and_body() {
        let fixture = fixture_with_folders();
        fixture.write().expect("fixture lock poisoned").emails[0]
            .keywords
            .push("\\rEcEnT".to_string());
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1:* (UID FLAGS INTERNALDATE BODY.PEEK[])\r\n",
            fixture,
        )
        .await;
        // Each FETCH response starts with "* <seq> FETCH (".
        assert!(out.contains("* 1 FETCH ("), "got: {out:?}");
        assert!(out.contains("* 2 FETCH ("), "got: {out:?}");
        // UID is echoed.
        assert!(out.contains("UID 1"));
        assert!(out.contains("UID 2"));
        // e1 has $seen; e2 doesn't.
        assert!(out.contains("FLAGS (\\Seen)"));
        assert!(out.contains("FLAGS ()"));
        assert!(!out.to_ascii_lowercase().contains("\\recent"));
        // INTERNALDATE quoted in IMAP date-time format.
        assert!(out.contains("INTERNALDATE \"15-Jan-2026 10:00:00 +0000\""));
        // BODY[] payload is wrapped in a literal {N}\r\n<bytes>.
        assert!(out.contains("BODY[] {"));
        // Headers we synthesize.
        assert!(out.contains("MIME-Version: 1.0"));
        assert!(out.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(out.contains("c OK UID FETCH completed"));
    }

    #[tokio::test]
    async fn uid_fetch_range_filters_to_uid_window() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 2:* (UID)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* 2 FETCH (UID 2)"));
        assert!(!out.contains("* 1 FETCH"));
    }

    #[tokio::test]
    async fn uid_fetch_changedsince_zero_returns_all() {
        // With HIGHESTMODSEQ pinned at 1, CHANGEDSINCE 0 returns
        // everything. CHANGEDSINCE 1 returns nothing.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1:* (FLAGS) (CHANGEDSINCE 0)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* 1 FETCH"));
        assert!(out.contains("* 2 FETCH"));
        assert!(out.contains("c OK UID FETCH completed"));

        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1:* (FLAGS) (CHANGEDSINCE 1)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(!out.contains("* 1 FETCH"));
        assert!(!out.contains("* 2 FETCH"));
        assert!(out.contains("c OK UID FETCH completed"));
    }

    #[tokio::test]
    async fn uid_fetch_pre_select_is_bad() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nc UID FETCH 1:* (UID)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("c BAD UID requires SELECT"));
    }

    #[tokio::test]
    async fn uid_fetch_bad_attr_returns_bad() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1:* (NOSUCHATTR)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("c BAD UID FETCH bad attribute list"));
    }

    #[tokio::test]
    async fn uid_fetch_header_fields_filters_and_preserves_wire_headers() {
        let fixture = fixture_with_folders();
        fixture.write().unwrap().emails[0].raw_bytes = Some(
            b"Subject: one\r\n folded\r\nFrom: a@b\r\nReceived: first\r\nReceived: second\r\n\r\nbody"
                .to_vec(),
        );
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\n\
              c UID FETCH 1 (UID RFC822.SIZE FLAGS BODY.PEEK[HEADER.FIELDS (Received Subject)])\r\n\
              d UID FETCH 1 BODY.PEEK[HEADER.FIELDS.NOT (Subject Received)]\r\n\
              e UID FETCH 1 BODY.PEEK[HEADER.FIELDS (Missing)]\r\n\
              f UID FETCH 1 BODY.PEEK[HEADER.FIELDS (From)]<6.3>\r\n",
            fixture,
        )
        .await;
        for (item, value) in [
            (
                "BODY[HEADER.FIELDS (RECEIVED SUBJECT)]",
                "Subject: one\r\n folded\r\nReceived: first\r\nReceived: second\r\n\r\n",
            ),
            (
                "BODY[HEADER.FIELDS.NOT (SUBJECT RECEIVED)]",
                "From: a@b\r\n\r\n",
            ),
            ("BODY[HEADER.FIELDS (MISSING)]", "\r\n"),
            ("BODY[HEADER.FIELDS (FROM)]<6>", "a@b"),
        ] {
            assert!(
                out.contains(&format!("{item} {{{}}}\r\n{value})", value.len())),
                "{out:?}"
            );
        }
    }

    #[tokio::test]
    async fn uid_fetch_header_fields_accepts_quoted_and_literal_names() {
        let fixture = fixture_with_folders();
        fixture.write().unwrap().emails[0].raw_bytes =
            Some(b"From: a@b\r\nX-(]: odd\r\nSubject: one\r\n\r\nbody".to_vec());
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\n\
              c UID FETCH 1 (BODY.PEEK[HEADER.FIELDS (\"From\" \"x-(]\")] FLAGS) (CHANGEDSINCE 0)\r\n\
              d UID FETCH 1 (BODY.PEEK[HEADER.FIELDS ({7}\r\nSubject)])\r\n\
              e UID FETCH 1 BODY.PEEK[HEADER.FIELDS (\"no such\")]\r\n\
              f UID FETCH 1 (BODY.PEEK[HEADER] RFC822.HEADER BODY.PEEK[1.MIME])\r\n",
            fixture,
        )
        .await;
        let head = "From: a@b\r\nX-(]: odd\r\nSubject: one\r\n\r\n";
        for (item, value) in [
            (
                "BODY[HEADER.FIELDS (FROM \"X-(]\")]",
                "From: a@b\r\nX-(]: odd\r\n\r\n",
            ),
            ("BODY[HEADER.FIELDS (SUBJECT)]", "Subject: one\r\n\r\n"),
            ("BODY[HEADER.FIELDS (\"NO SUCH\")]", "\r\n"),
            ("BODY[HEADER]", head),
            ("RFC822.HEADER", head),
            ("BODY[1.MIME]", head),
        ] {
            assert!(
                out.contains(&format!("{item} {{{}}}\r\n{value}", value.len())),
                "{item}: {out:?}"
            );
        }
        assert!(out.contains("c OK UID FETCH completed"), "{out:?}");
    }

    #[test]
    fn parse_fetch_attrs_rejects_malformed_header_fields() {
        for bad in [
            "BODY[HEADER.FIELDS]",
            "BODY[HEADER.FIELDS ()]",
            "BODY[HEADER.FIELDS From]",
            "BODY[HEADER.FIELDS (From]",
            "BODY[HEADER.FIELDS (From)",
            "BODY[HEADER.FIELDS (\"From)]",
            "BODY[HEADER.FIELDS (\"From\"\"To\")]",
            "BODY[HEADER.FIELDS (Fr*m)]",
            "BODY[HEADER.FIELDS ({9}\r\nFrom)]",
            "BODY[HEADER.FIELDS.ONLY (From)]",
            "BODY[HEADER (From)]",
            "FLAGS[HEADER]",
            "BODY",
        ] {
            assert!(parse_fetch_attrs(bad).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn uid_fetch_body_text_returns_just_the_body() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nb SELECT \"INBOX\"\r\nc UID FETCH 1 (BODY.PEEK[TEXT])\r\n",
            fixture_with_folders(),
        )
        .await;
        // Body for our test fixture is just "x".
        assert!(out.contains("BODY[TEXT] {1}\r\nx)"), "got: {out:?}");
    }

    // ── UID STORE tests ────────────────────────────────────────────

    #[tokio::test]
    async fn uid_store_add_seen_emits_fetch_with_combined_flags() {
        // fixture_with_folders: e1 has $seen, e2 has nothing.
        // After +FLAGS (\Seen \Draft) both end up with \Seen and
        // \Draft.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\n\
              b SELECT \"INBOX\"\r\n\
              c UID STORE 1:2 +FLAGS (\\Seen \\Draft)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(
            out.contains("* 1 FETCH (UID 1 FLAGS (\\Draft \\Seen))"),
            "e1 line missing: {out:?}"
        );
        assert!(
            out.contains("* 2 FETCH (UID 2 FLAGS (\\Draft \\Seen))"),
            "e2 line missing: {out:?}"
        );
        assert!(out.contains("c OK UID STORE completed"));
    }

    #[tokio::test]
    async fn uid_store_remove_subtracts_flags() {
        // -FLAGS (\Seen) on e1 (which has only \Seen) leaves an
        // empty flag list.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\n\
              b SELECT \"INBOX\"\r\n\
              c UID STORE 1 -FLAGS (\\Seen)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("* 1 FETCH (UID 1 FLAGS ())"), "got: {out:?}");
    }

    #[tokio::test]
    async fn uid_store_replace_overwrites_flag_set() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\n\
              b SELECT \"INBOX\"\r\n\
              c UID STORE 1 FLAGS (\\Answered)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(
            out.contains("* 1 FETCH (UID 1 FLAGS (\\Answered))"),
            "got: {out:?}"
        );
        // The replace dropped the \Seen e1 had; the FETCH line should
        // show only \Answered. Not asserting on the broader output
        // because SELECT's untagged FLAGS list legitimately mentions
        // \Seen.
    }

    #[tokio::test]
    async fn uid_store_silent_skips_fetch_lines() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\n\
              b SELECT \"INBOX\"\r\n\
              c UID STORE 1:2 +FLAGS.SILENT (\\Seen)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(!out.contains("* 1 FETCH"));
        assert!(!out.contains("* 2 FETCH"));
        assert!(out.contains("c OK UID STORE completed"));
    }

    #[tokio::test]
    async fn uid_store_custom_keyword_passes_through() {
        // Keywords without a backslash prefix are custom, allowed by
        // PERMANENTFLAGS \*. Just round-trips.
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\n\
              b SELECT \"INBOX\"\r\n\
              c UID STORE 2 +FLAGS (label_important)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(
            out.contains("* 2 FETCH (UID 2 FLAGS (label_important))"),
            "got: {out:?}"
        );
    }

    #[tokio::test]
    async fn uid_store_pre_select_is_bad() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\nc UID STORE 1 +FLAGS (\\Seen)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("c BAD UID requires SELECT"));
    }

    #[tokio::test]
    async fn uid_store_bad_op_returns_bad() {
        let out = run_script_with(
            b"a LOGIN \"u\" \"p\"\r\n\
              b SELECT \"INBOX\"\r\n\
              c UID STORE 1 NONSENSE (\\Seen)\r\n",
            fixture_with_folders(),
        )
        .await;
        assert!(out.contains("c BAD UID STORE bad flag list"));
    }

    #[test]
    fn parse_store_op_handles_three_kinds_and_silent() {
        let p = parse_store_op("+FLAGS (\\Seen)").unwrap();
        assert_eq!(p.kind, StoreKind::Add);
        assert!(!p.silent);
        assert_eq!(p.flags, vec!["\\Seen".to_string()]);

        let p = parse_store_op("-FLAGS.SILENT (\\Flagged)").unwrap();
        assert_eq!(p.kind, StoreKind::Remove);
        assert!(p.silent);

        let p = parse_store_op("FLAGS \\Answered").unwrap();
        assert_eq!(p.kind, StoreKind::Replace);
        assert_eq!(p.flags, vec!["\\Answered".to_string()]);
    }

    #[test]
    fn parse_uid_set_handles_single_range_and_combo() {
        let s = parse_uid_set("1").unwrap().resolve(9);
        assert!(s.matches(1) && !s.matches(2));
        let s = parse_uid_set("1:3").unwrap().resolve(9);
        assert!(s.matches(1) && s.matches(3) && !s.matches(4));
        // `*` is the last UID, not "unbounded".
        let s = parse_uid_set("5:*").unwrap().resolve(9);
        assert!(!s.matches(4) && s.matches(5) && s.matches(9) && !s.matches(10));
        let s = parse_uid_set("1,3,5:7").unwrap().resolve(9);
        assert!(s.matches(1) && !s.matches(2) && s.matches(3));
        assert!(s.matches(5) && s.matches(7) && !s.matches(8));
    }

    #[test]
    fn uid_set_star_resolves_before_ranges_order() {
        // Bare `*` names only the last UID.
        let s = parse_uid_set("*").unwrap().resolve(3);
        assert!(s.matches(3) && !s.matches(2) && !s.matches(4));
        // `*:*` is legal and the same thing.
        let s = parse_uid_set("*:*").unwrap().resolve(3);
        assert!(s.matches(3) && !s.matches(2));
        // A low end above the last UID still names the last message
        // (RFC 3501 section 9: `5:*` against last UID 3 is `3:5`).
        let s = parse_uid_set("5:*").unwrap().resolve(3);
        assert!(s.matches(3) && s.matches(5) && !s.matches(2));
        assert!(parse_uid_set("*").unwrap().has_star());
        assert!(!parse_uid_set("1:3,7").unwrap().has_star());
        assert!(parse_uid_set("**").is_none() && parse_uid_set("1:").is_none());
    }

    #[test]
    fn parse_fetch_attrs_recognises_the_v0_set() {
        let a = parse_fetch_attrs("(UID FLAGS INTERNALDATE BODY.PEEK[])").unwrap();
        assert_eq!(
            a,
            vec![
                FetchAttr::Uid,
                FetchAttr::Flags,
                FetchAttr::InternalDate,
                FetchAttr::Body {
                    section: BodySection::Full,
                    partial: None
                }
            ]
        );
        // De-duplicated.
        let a = parse_fetch_attrs("(UID UID FLAGS)").unwrap();
        assert_eq!(a.len(), 2);
        // Bare attribute (no parens) also works.
        let a = parse_fetch_attrs("FLAGS").unwrap();
        assert_eq!(a, vec![FetchAttr::Flags]);
    }

    #[test]
    fn parse_fetch_attrs_validates_partial_ranges() {
        let attrs = parse_fetch_attrs(
            "(BODY.PEEK[]<00.4> body[]<0.4> BODY[HEADER]<2.1> BODY.PEEK[TEXT]<3.1> RFC822)",
        )
        .unwrap();
        let names: Vec<_> = attrs.iter().map(fetch_attr_name).collect();
        assert_eq!(
            names,
            [
                "BODY[]<0.4>",
                "BODY[HEADER]<2.1>",
                "BODY[TEXT]<3.1>",
                "RFC822"
            ]
        );
        for bad in [
            "BODY[]<0.0>",
            "BODY[]<0.01>",
            "BODY[]<0>",
            "BODY[]<.4>",
            "BODY[]<0.>",
            "BODY[]<0.4.5>",
            "BODY[]<-1.4>",
            "BODY[]<+0.4>",
            "BODY[]<0.+4>",
            "BODY[]<0.4>junk",
            "BODY[]<4294967296.1>",
            "BODY[]<0.4294967296>",
            "BODY<0.4>",
            "RFC822<0.4>",
            "RFC822.HEADER<0.4>",
            "RFC822.TEXT<0.4>",
        ] {
            assert!(parse_fetch_attrs(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn split_attrs_and_modifiers_isolates_changedsince() {
        let (a, m) = split_attrs_and_modifiers("(UID FLAGS) (CHANGEDSINCE 5)");
        assert_eq!(a, "(UID FLAGS)");
        assert_eq!(m, "(CHANGEDSINCE 5)");
        let (a, m) = split_attrs_and_modifiers("(UID)");
        assert_eq!(a, "(UID)");
        assert_eq!(m, "");
    }

    #[test]
    fn parse_select_args_plain_and_condstore() {
        // Bare name, no params.
        let s = parse_select_args("\"INBOX\"").unwrap();
        assert_eq!(s.name, "INBOX");
        assert!(s.qresync.is_none());
        // CONDSTORE select-param accepted, no QRESYNC.
        let s = parse_select_args("\"INBOX\" (CONDSTORE)").unwrap();
        assert_eq!(s.name, "INBOX");
        assert!(s.qresync.is_none());
        // Atom (unquoted) name works too.
        assert_eq!(
            parse_select_args("Archive (CONDSTORE)").unwrap().name,
            "Archive"
        );
    }

    #[test]
    fn parse_select_args_qresync_variants() {
        // uidvalidity + modseq only: no known-UID set.
        let s = parse_select_args("\"INBOX\" (QRESYNC (1 42))").unwrap();
        let qr = s.qresync.unwrap();
        assert!(qr.known_uids.is_none());
        // With a known-UID set the matcher is populated.
        let s = parse_select_args("\"INBOX\" (QRESYNC (1 42 1:3,7))").unwrap();
        let known = s.qresync.unwrap().known_uids.unwrap();
        assert!(known.matches(2));
        assert!(known.matches(7));
        assert!(!known.matches(4));
        // Optional 4th seq-match-data element is validated, not acted on.
        let s = parse_select_args("\"INBOX\" (QRESYNC (1 42 1:3 (1,2,3 1:3)))").unwrap();
        assert!(s.qresync.unwrap().known_uids.is_some());
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 42 1:9 (1:2,5 3,7:8)))").is_some());
        // seq-match-data refusals: `*` on either side, unequal member
        // counts, descending or overlapping ranges, zero, a reversed
        // range, a missing half, unbalanced parens.
        for bad in [
            "(1:* 1:3)",
            "(1:3 1:*)",
            "(1:3 1:2)",
            "(3,1 1:2)",
            "(1:3,2 1:4)",
            "(0:2 1:3)",
            "(3:1 1:3)",
            "(1:3)",
            "(1:3 1:3",
        ] {
            let args = format!("\"INBOX\" (QRESYNC (1 42 1:3 {bad}))");
            assert!(parse_select_args(&args).is_none(), "{bad}");
        }
        // uidvalidity and modseq are nz; modseq is at most 2^63-1.
        assert!(parse_select_args("\"INBOX\" (QRESYNC (0 42))").is_none());
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 0))").is_none());
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 9223372036854775808))").is_none());
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 9223372036854775807))").is_some());
        // RFC 7162 section 7: `*` is not allowed in known-uids.
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 42 1:*))").is_none());
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 42 *))").is_none());
    }

    #[test]
    fn parse_select_args_rejects_junk() {
        // Unknown select-param.
        assert!(parse_select_args("\"INBOX\" (BOGUS)").is_none());
        // Unbalanced parens.
        assert!(parse_select_args("\"INBOX\" (CONDSTORE").is_none());
        // Trailing junk after the param group.
        assert!(parse_select_args("\"INBOX\" (CONDSTORE) extra").is_none());
        // Non-numeric QRESYNC modseq.
        assert!(parse_select_args("\"INBOX\" (QRESYNC (1 x))").is_none());
    }

    #[test]
    fn format_uid_ranges_collapses_runs() {
        assert_eq!(format_uid_ranges(&[1]), "1");
        assert_eq!(format_uid_ranges(&[1, 2, 3]), "1:3");
        assert_eq!(format_uid_ranges(&[1, 2, 3, 7]), "1:3,7");
        assert_eq!(format_uid_ranges(&[2, 4, 6]), "2,4,6");
        assert_eq!(format_uid_ranges(&[1, 2, 4, 5, 9]), "1:2,4:5,9");
    }

    #[test]
    fn render_rfc822_includes_load_bearing_headers() {
        use crate::fixture::{Address, Body};
        let ts = utc_ymd_hms(2026, 1, 15, 10, 0, 0).unwrap();
        let e = Email {
            id: "e1".into(),
            account_id: "a".into(),
            thread_id: "t1".into(),
            mailbox_ids: vec!["mb".into()],
            keywords: vec![],
            received_at: ts,
            sent_at: ts,
            from: vec![Address {
                name: Some("Alice".into()),
                email: "alice@example.com".into(),
            }],
            to: vec![Address {
                name: None,
                email: "bob@example.com".into(),
            }],
            cc: vec![],
            bcc: vec![],
            reply_to: vec![],
            subject: Some("Hello".into()),
            preview: None,
            message_id: vec!["<e1@x>".into()],
            in_reply_to: vec![],
            references: vec![],
            has_attachment: false,
            body: Body::text("hi\nthere".into()),
            attachments: vec![],
            raw_bytes: None,
            raw_mime: None,
            import_blob_id: None,
            extra_headers: Vec::new(),
            reaction_type: None,
            gmail_category: None,
            graph_importance: Default::default(),
            graph_read_receipt_requested: false,
            graph_last_verb_executed: None,
            graph_extended_properties: Vec::new(),
            graph_id: None,
            reaction_count: None,
        };
        let r = String::from_utf8(assembled_rfc822(&e)).unwrap();
        assert!(r.contains("From: Alice <alice@example.com>\r\n"));
        assert!(r.contains("To: <bob@example.com>\r\n"));
        assert!(r.contains("Subject: Hello\r\n"));
        assert!(r.contains("Message-ID: <e1@x>\r\n"));
        assert!(r.contains("MIME-Version: 1.0\r\n"));
        assert!(r.contains("Content-Type: text/plain; charset=utf-8\r\n"));
        // Header/body separator.
        assert!(r.contains("8bit\r\n\r\nhi\r\nthere"));
    }

    #[tokio::test]
    async fn shutdown_signal_drops_connection_with_bye() {
        let (server, mut client) = tokio::io::duplex(8192);
        let (tx, rx) = watch::channel(false);
        let fix = fixture();
        let server_task = tokio::spawn(async move {
            let mut rx = rx;
            serve_connection(server, Handles::new(fix), &mut rx).await
        });

        // Read greeting first so the server is parked on the read.
        let mut greeting = vec![0u8; GREETING.len()];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, GREETING.as_bytes());

        tx.send(true).unwrap();
        let mut tail = Vec::new();
        client.read_to_end(&mut tail).await.unwrap();
        let s = String::from_utf8(tail).unwrap();
        assert!(s.contains("* BYE saehrimnir shutting down"));
        server_task.await.unwrap().unwrap();
    }
}
