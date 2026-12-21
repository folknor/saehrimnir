//! SMTP submission server.
//!
//! Submission-only. Per-connection
//! state machine driven by [`serve_connection`] over any
//! `AsyncRead + AsyncWrite`. Captured submissions land in the shared
//! [`SubmissionLog`] which the test harness reads directly.
//!
//! By default, the listener serves plaintext with STARTTLS when it holds
//! an acceptor. Fixtures can opt into implicit TLS. SMTP accepts
//! any credential. A connection may carry several
//! transactions: the envelope clears after each DATA, `RSET` and `EHLO`.
//! The default EHLO omits CHUNKING, DSN, and PIPELINING. The
//! `MAIL FROM:` / `RCPT TO:` argument grammar is [`crate::smtp_path`].
//! See `docs/protocols/smtp.md` for the wire surface.
//!
//! Supported commands: greeting, EHLO, `AUTH` (PLAIN / LOGIN / XOAUTH2 /
//! OAUTHBEARER, sharing the SASL helpers with IMAP, recording the
//! resolved account on the [`Submission`]), MAIL FROM, RCPT TO, DATA
//! (dot-stuffing reversed, octets kept as sent), RSET, NOOP, QUIT.
//! Path extension parameters (SIZE, BODY, ENVID, NOTIFY, ORCPT, ...)
//! surface as `Submission::from_params` / `rcpt_params`, BTreeMaps keyed
//! upper-case. On `STARTTLS` the connection swaps its boxed stream to
//! TLS and discards prior session knowledge per RFC 3207.
//!
//! # Capture and observability
//!
//! Accepted submissions land in [`SubmissionLog`], which tests read
//! directly and which is also served over HTTP on the JMAP listener:
//! `GET /test/smtp/submissions` (the [`SubmissionJson`] projection:
//! envelope, subject, body counts, attachment metadata with `sha256`;
//! raw bytes are not serialized) and `DELETE` of the same path (204,
//! clears the log). [`Submission::parse_mime`] gives tests a parsed
//! projection without each pulling in `mail-parser`. With a spool
//! configured, every logged submission is also written to disk
//! ([`crate::smtp_spool`]) and each DATA attempt gets one terminal
//! `SUBMISSION` request-log row.
//!
//! # Fault injection
//!
//! Lua hooks `MAIL`, `RCPT`, `DATA`, `DATA_END` and `AUTH` can override
//! the reply with `<code> <message>` (a non-numeric `status` falls back
//! to `550`). `AUTH` fires after the SASL response is read but before
//! the account binds; `req.payload` is the mechanism, and the decoded
//! response is deliberately withheld because it carries credentials.
//! `DATA_END` fires after the payload is read; a reply override there
//! logs the submission iff its code is 2xx. SMTP alone honours
//! `Override::Drop` (no reply, connection closed; at `DATA_END`
//! `record` decides whether the submission counts as received). See
//! `docs/protocols/smtp.md` § "Fault injection".
//!
//! # Filing into Sent
//!
//! Under `[smtp] file_sent = true`, an `AUTH`-ed connection's logged
//! submission (a recorded `DATA_END` drop included) is also filed byte
//! for byte into the account's Sent mailbox as a one-op `email_create`
//! step through `test_admin::commit_step`, the same transaction as
//! `POST /test/email`, so every protocol observes one transition and
//! push fans out. The submission JSON carries `sent_email_id`. See
//! `docs/protocols/smtp.md` § "Filing into Sent (opt-in)".

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;

use crate::smtp_path::{EnvelopeError, PathKind};

/// The per-connection stream bound, shared with IMAP (see
/// [`crate::tls::Stream`]).
pub use crate::tls::Stream as AsyncStream;

/// One captured SMTP submission. Tests read these via
/// [`SubmissionLog::snapshot`].
#[derive(Debug, Clone)]
pub struct Submission {
    /// The mailbox `MAIL FROM:` named, spelled as sent without the angle
    /// brackets (`addr@example.com`), or `""` for the null reverse path
    /// `<>`. Extension parameters (SIZE, BODY, etc.) are surfaced
    /// separately as [`Self::from_params`]. See [`crate::smtp_path`].
    pub from: String,
    /// The mailbox of each `RCPT TO:` in submission order, in the same
    /// bare form as [`Self::from`] (never empty: a forward path names a
    /// mailbox, or the domainless `Postmaster`); per-recipient extension
    /// parameters land in [`Self::rcpt_params`].
    pub recipients: Vec<String>,
    /// Extension parameters that followed the `MAIL FROM:` address.
    /// Keys are upper-cased for case-insensitive lookup
    /// (`SIZE`, `BODY`, `ENVID`, ...). Values are the raw RHS bytes;
    /// a bare flag without `=` is stored with an empty string value.
    pub from_params: BTreeMap<String, String>,
    /// Per-recipient extension parameters (`NOTIFY`, `ORCPT`, ...).
    /// Same length as [`Self::recipients`] - index `i` of one matches
    /// index `i` of the other.
    pub rcpt_params: Vec<BTreeMap<String, String>>,
    /// SASL mechanism used by AUTH, if any.
    pub auth_mechanism: Option<String>,
    /// Account this submission belongs to. Stage 4 of the multi-
    /// account refactor wires AUTH-time account binding: PLAIN /
    /// LOGIN's user, or XOAUTH2 / OAUTHBEARER's bearer-token's
    /// account, picks the declared account when one matches. An
    /// unrecognised credential (or no AUTH at all) leaves the
    /// submission on the fixture's primary account.
    pub account_id: String,
    /// Full RFC 822 message bytes with dot-stuffing reversed (a body
    /// line starting `..` is collapsed to a single leading `.`).
    pub data: Vec<u8>,
    /// Wall-clock time the mock saw the submission complete. Not
    /// byte-stable - the determinism contract covers only the
    /// submission contents (from / recipients / data), not the
    /// timestamp.
    pub received_at: Timestamp,
    /// Id of the email this submission was filed as in the account's
    /// Sent mailbox, when the fixture sets `[smtp] file_sent = true`.
    /// `None` when filing is off, the connection never `AUTH`-ed, or
    /// the account has no `role = "sent"` mailbox.
    pub sent_email_id: Option<String>,
    /// 1-based acceptance order, assigned by [`SubmissionLog::push`]
    /// and never reused within the process (not by
    /// `DELETE /test/smtp/submissions`, not by a fixture reset). The
    /// spool's file stem. 0 until logged.
    pub seq: u64,
}

/// Server-side MIME projection of a captured submission. Returned by
/// [`Submission::parse_mime`] so tests can assert on `Subject`, body
/// parts, and attachments without each pulling in `mail-parser`.
#[derive(Debug, Clone, Default)]
pub struct ParsedSubmission {
    pub subject: Option<String>,
    pub text_bodies: Vec<String>,
    pub html_bodies: Vec<String>,
    pub attachments: Vec<ParsedAttachment>,
    /// Every top-level RFC 822 header on the root message part, in
    /// document order, as `(name, value)` pairs. Lets harness gates
    /// assert arbitrary outgoing headers - e.g. the MDN
    /// `Disposition-Notification-To` the client's raw-MDN send emits -
    /// without the projection having to enumerate a fixed allowlist.
    /// Names keep their on-the-wire spelling; values are the raw
    /// bytes after the colon, trimmed but NOT RFC 2047-decoded or
    /// unfolded. Duplicate header names appear once per occurrence.
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct ParsedAttachment {
    pub filename: Option<String>,
    pub content_type: String,
    pub data: Vec<u8>,
    /// The attachment part's `Content-ID` header (angle brackets
    /// stripped), when present. Inline images carry a `Content-ID`
    /// that the HTML body references via `cid:`; a gate asserting an
    /// inline-attachment round-trip checks this is populated.
    pub content_id: Option<String>,
}

impl Submission {
    /// Parse the captured RFC 822 bytes into a flat structure.
    /// Returns `None` if `mail-parser` rejects the bytes outright;
    /// otherwise the parser is lenient enough that anything `lettre`
    /// might emit will round-trip.
    pub fn parse_mime(&self) -> Option<ParsedSubmission> {
        let parser = mail_parser::MessageParser::default();
        let msg = parser.parse(&self.data)?;
        let subject = msg.subject().map(str::to_string);
        // Project every top-level header (name, raw value) in
        // document order so a gate can assert arbitrary outgoing
        // headers (e.g. `Disposition-Notification-To`) without the
        // projection enumerating a fixed allowlist.
        let headers = msg
            .headers()
            .iter()
            .map(|h| {
                (
                    h.raw_name().to_string(),
                    String::from_utf8_lossy(h.raw_value()).trim().to_string(),
                )
            })
            .collect::<Vec<_>>();
        let mut text_bodies = Vec::new();
        for i in 0..msg.text_body().len() {
            if let Some(t) = msg.body_text(i) {
                text_bodies.push(t.into_owned());
            }
        }
        let mut html_bodies = Vec::new();
        for i in 0..msg.html_body().len() {
            if let Some(h) = msg.body_html(i) {
                html_bodies.push(h.into_owned());
            }
        }
        let mut attachments = Vec::new();
        for a in msg.attachments() {
            let content_type = match a.content_type() {
                Some(ct) => format!("{}/{}", ct.ctype(), ct.subtype().unwrap_or("octet-stream")),
                None => "application/octet-stream".to_string(),
            };
            // `Content-ID` round-trips with angle brackets stripped so
            // a gate can match it against the `cid:` reference in the
            // HTML body (which carries the bare token).
            let content_id = a.content_id().map(|cid| {
                cid.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            });
            attachments.push(ParsedAttachment {
                filename: a.attachment_name().map(str::to_string),
                content_type,
                data: a.decoded().into_owned(),
                content_id,
            });
        }
        Some(ParsedSubmission {
            subject,
            text_bodies,
            html_bodies,
            attachments,
            headers,
        })
    }
}

/// JSON view of a captured SMTP submission, served by
/// `GET /test/smtp/submissions` and written as the spool's `<n>.json`
/// (one projection, so the two never disagree). Connection-level
/// fields plus a parsed projection of the RFC 822 body; raw bytes are
/// not serialized (the spool's `.eml` carries them).
#[derive(Debug, serde::Serialize)]
pub struct SubmissionJson {
    pub seq: u64,
    pub from: String,
    pub recipients: Vec<String>,
    pub from_params: BTreeMap<String, String>,
    pub rcpt_params: Vec<BTreeMap<String, String>>,
    pub auth_mechanism: Option<String>,
    pub account_id: String,
    #[serde(serialize_with = "crate::timeutil::serialize_wall_clock")]
    pub received_at: Timestamp,
    pub raw_size: usize,
    /// The Sent copy's email id under `[smtp] file_sent`, else null.
    /// Names the copy as filed; a later fixture reset may have removed
    /// it.
    pub sent_email_id: Option<String>,
    pub parsed: Option<ParsedJson>,
}

#[derive(Debug, serde::Serialize)]
pub struct ParsedJson {
    pub subject: Option<String>,
    pub text_body_count: usize,
    pub html_body_count: usize,
    pub attachments: Vec<AttachmentJson>,
    /// Every top-level RFC 822 header on the submitted message as
    /// `{ name, value }` objects, in document order. Lets a harness
    /// gate assert the outgoing `Disposition-Notification-To` (or any
    /// other header) the client emits without the projection enumerating
    /// a fixed allowlist.
    pub headers: Vec<HeaderJson>,
}

#[derive(Debug, serde::Serialize)]
pub struct HeaderJson {
    pub name: String,
    pub value: String,
}

#[derive(Debug, serde::Serialize)]
pub struct AttachmentJson {
    pub filename: Option<String>,
    pub content_type: String,
    /// Length of the transfer-decoded bytes.
    pub size: usize,
    /// Lowercase hex SHA-256 of the same transfer-decoded bytes `size`
    /// counts (best-effort decoding of a malformed encoding included),
    /// so a test can check content without a MIME parser.
    pub sha256: String,
    /// The attachment part's `Content-ID` (angle brackets stripped),
    /// when present. An inline-attachment gate asserts this is set.
    pub content_id: Option<String>,
}

impl SubmissionJson {
    pub fn from_submission(s: &Submission) -> Self {
        let parsed = s.parse_mime().map(|p| ParsedJson {
            subject: p.subject,
            text_body_count: p.text_bodies.len(),
            html_body_count: p.html_bodies.len(),
            attachments: p
                .attachments
                .into_iter()
                .map(|a| AttachmentJson {
                    filename: a.filename,
                    content_type: a.content_type,
                    size: a.data.len(),
                    sha256: sha256_hex(&a.data),
                    content_id: a.content_id,
                })
                .collect(),
            headers: p
                .headers
                .into_iter()
                .map(|(name, value)| HeaderJson { name, value })
                .collect(),
        });
        SubmissionJson {
            seq: s.seq,
            from: s.from.clone(),
            recipients: s.recipients.clone(),
            from_params: s.from_params.clone(),
            rcpt_params: s.rcpt_params.clone(),
            auth_mechanism: s.auth_mechanism.clone(),
            account_id: s.account_id.clone(),
            received_at: s.received_at,
            raw_size: s.data.len(),
            sent_email_id: s.sent_email_id.clone(),
            parsed,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use graviola::hashing::{Hash, Sha256};
    use std::fmt::Write;
    let digest = <Sha256 as Hash>::hash(bytes);
    digest.as_ref().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Shared submission log: the in-memory list the HTTP route serves,
/// the process-lifetime acceptance and attempt counters, and the
/// optional on-disk spool. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct SubmissionLog {
    inner: Arc<Mutex<LogInner>>,
    spool: Option<Arc<crate::smtp_spool::Spool>>,
}

#[derive(Debug, Default)]
struct LogInner {
    entries: Vec<Submission>,
    /// Last assigned [`Submission::seq`]. Never reset.
    last_seq: u64,
    /// Last assigned DATA attempt number. Never reset.
    last_attempt: u64,
}

impl SubmissionLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// A log that also publishes every pushed submission to `spool`.
    pub fn with_spool(spool: crate::smtp_spool::Spool) -> Self {
        Self {
            inner: Arc::default(),
            spool: Some(Arc::new(spool)),
        }
    }

    pub fn spool(&self) -> Option<&Arc<crate::smtp_spool::Spool>> {
        self.spool.as_ref()
    }

    /// Append `s`, assigning its [`Submission::seq`] under the same lock,
    /// so acceptance order and list order are one order. Returns the seq.
    pub fn push(&self, mut s: Submission) -> u64 {
        let mut g = self.inner.lock().expect("submission log mutex poisoned");
        g.last_seq += 1;
        s.seq = g.last_seq;
        g.entries.push(s);
        g.last_seq
    }

    /// Next DATA attempt number: one per fully received payload,
    /// accepted or not. Joins the `DATA_END` request-log row to its
    /// terminal `SUBMISSION` row.
    pub fn next_attempt(&self) -> u64 {
        let mut g = self.inner.lock().expect("submission log mutex poisoned");
        g.last_attempt += 1;
        g.last_attempt
    }

    /// Return a copy of every submission so far.
    pub fn snapshot(&self) -> Vec<Submission> {
        self.inner
            .lock()
            .expect("submission log mutex poisoned")
            .entries
            .clone()
    }

    /// Drop every captured submission. Used by the test-only HTTP
    /// route so harness scripts can assert on a clean window without
    /// restarting the binary. The counters and the spool are untouched.
    pub fn clear(&self) {
        self.inner
            .lock()
            .expect("submission log mutex poisoned")
            .entries
            .clear();
    }
}

/// Greeting emitted on connect.
pub const GREETING: &str = "220 saehrimnir ESMTP ready\r\n";

/// Run the accept loop until `shutdown` flips. One task per accepted
/// connection. Cancels accept on shutdown. When `tls_acceptor` is
/// `Some`, the default configuration offers STARTTLS. With implicit
/// TLS enabled, the acceptor negotiates TLS before the greeting.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    listener: TcpListener,
    log: SubmissionLog,
    dispatcher: Option<Arc<crate::lua::Dispatcher>>,
    fixture: crate::shared::FixtureHandle,
    token_store: crate::oauth::TokenStore,
    tls_acceptor: Option<Arc<TlsAcceptor>>,
    request_log: crate::request_log::RequestLog,
    latency: crate::latency::LatencyKnob,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    loop {
        tokio::select! {
            biased;
            _ = crate::shutdown::requested(&mut shutdown) => return Ok(()),
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer)) => {
                        let log = log.clone();
                        let disp = dispatcher.clone();
                        let fix = Arc::clone(&fixture);
                        let store = token_store.clone();
                        let tls = tls_acceptor.clone();
                        let req_log = request_log.clone();
                        let lat = latency.clone();
                        let mut sd = shutdown.clone();
                        tokio::spawn(async move {
                            if let Err(e) = serve_connection(stream, log, disp, fix, store, tls, req_log, lat, &mut sd).await {
                                eprintln!("saehrimnir: smtp connection {peer}: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        eprintln!("saehrimnir: smtp accept error: {e}");
                    }
                }
            }
        }
    }
}

/// Drive a single SMTP connection. `dispatcher` is `None` for
/// callback-free scenarios; when present, AUTH / MAIL / RCPT / DATA
/// consult it before applying default behaviour. An
/// `Override::Tagged { status, message, .. }` becomes a wire response
/// `<status> <message>`, where `status` is interpreted as the SMTP
/// numeric code (e.g. `"452"`). The default profile accepts a TLS
/// upgrade when `tls_acceptor` is present. Implicit TLS requires
/// an acceptor and negotiates TLS before sending the greeting.
#[allow(clippy::too_many_arguments)]
pub async fn serve_connection<S>(
    stream: S,
    log: SubmissionLog,
    dispatcher: Option<Arc<crate::lua::Dispatcher>>,
    fixture: crate::shared::FixtureHandle,
    token_store: crate::oauth::TokenStore,
    tls_acceptor: Option<Arc<TlsAcceptor>>,
    request_log: crate::request_log::RequestLog,
    latency: crate::latency::LatencyKnob,
    shutdown: &mut watch::Receiver<bool>,
) -> std::io::Result<()>
where
    S: AsyncStream + 'static,
{
    let config = fixture.read().expect("fixture lock poisoned").smtp.clone();
    let implicit_tls = config.implicit_tls;
    let boxed: Box<dyn AsyncStream> = if implicit_tls {
        let acceptor = tls_acceptor
            .as_ref()
            .ok_or_else(|| std::io::Error::other("Implicit SMTP TLS requires a TLS identity"))?;
        tokio::select! {
            biased;
            _ = crate::shutdown::requested(shutdown) => return Ok(()),
            stream = acceptor.accept(stream) => Box::new(stream?),
        }
    } else {
        Box::new(stream)
    };
    let primary_account_id = fixture
        .read()
        .expect("fixture lock poisoned")
        .primary_account()
        .id
        .clone();
    let mut conn = Conn {
        stream: Some(BufStream::new(boxed)),
        state: SmtpState::default(),
        log,
        dispatcher,
        fixture,
        token_store,
        tls_acceptor,
        tls_active: implicit_tls,
        config,
        request_log,
        latency,
        account_id: primary_account_id,
        connection_id: crate::connection_id::next(),
        dropped: false,
    };
    conn.write_str(GREETING).await?;
    loop {
        let line = match conn.read_command(shutdown).await? {
            ReadOutcome::Line(l) => l,
            ReadOutcome::PeerClosed => return Ok(()),
            ReadOutcome::Shutdown => {
                let _ = conn.write_str("421 saehrimnir shutting down\r\n").await;
                return Ok(());
            }
        };
        conn.latency.sleep_for("smtp").await;
        if conn.dispatch(&line).await? {
            if conn.tls_active {
                conn.stream_mut().shutdown().await?;
            }
            return Ok(());
        }
    }
}

/// Per-connection state. Only one submission per connection, so the
/// envelope-collection fields are owned directly here rather than
/// on a heap object.
#[derive(Debug, Default)]
struct SmtpState {
    ehlo: Option<String>,
    post_auth_ehlo: bool,
    auth: Option<String>,
    /// `None` until a `MAIL FROM:` is accepted; `Some("")` is an
    /// accepted null reverse path.
    from: Option<String>,
    from_params: BTreeMap<String, String>,
    rcpts: Vec<String>,
    rcpt_params: Vec<BTreeMap<String, String>>,
}

struct Conn {
    /// Always `Some` outside the brief STARTTLS upgrade window. Held
    /// in an `Option` so `cmd_starttls` can `take()` the inner
    /// `BufStream`, surrender the underlying boxed stream to the
    /// acceptor, and re-install a fresh `BufStream<TlsStream<...>>`
    /// before any other handler runs.
    stream: Option<BufStream<Box<dyn AsyncStream>>>,
    state: SmtpState,
    log: SubmissionLog,
    dispatcher: Option<Arc<crate::lua::Dispatcher>>,
    fixture: crate::shared::FixtureHandle,
    token_store: crate::oauth::TokenStore,
    tls_acceptor: Option<Arc<TlsAcceptor>>,
    tls_active: bool,
    config: crate::fixture::SmtpConfig,
    request_log: crate::request_log::RequestLog,
    latency: crate::latency::LatencyKnob,
    /// Account this connection's pending submission belongs to.
    /// Initialised to the fixture's primary at connect; `AUTH`
    /// rebinds when a SASL response names (PLAIN / LOGIN) or
    /// authorizes (XOAUTH2 / OAUTHBEARER) a declared account.
    account_id: String,
    /// Per-accepted-TCP-connection id, allocated once per
    /// `serve_connection`. Stamped onto every `request_log` entry
    /// so harness scripts can group `EHLO` / `MAIL FROM` /
    /// `RCPT TO` / `DATA` by session.
    connection_id: u64,
    /// Set when a Lua hook returned `{ action = "drop" }`: the command
    /// wrote nothing, and `dispatch` closes the connection.
    dropped: bool,
}

/// What a Lua hook asked the SMTP layer to do instead of its default.
enum SmtpOverride {
    /// Write `<code> <message>\r\n`.
    Reply(u16, String),
    /// Write nothing and close the connection. `record` is whether a
    /// submission whose payload was read is logged (`DATA_END` only).
    Drop { record: bool },
}

enum ReadOutcome {
    Line(Vec<u8>),
    PeerClosed,
    Shutdown,
}

impl Conn {
    fn stream_mut(&mut self) -> &mut BufStream<Box<dyn AsyncStream>> {
        self.stream
            .as_mut()
            .expect("smtp stream consumed outside upgrade window")
    }

    /// Consult the Lua dispatcher for `("smtp", command)`. `None` means
    /// the default behaviour runs. A `Reply` code is parsed from the
    /// override's `status` field (the SMTP numeric code as a string,
    /// e.g. `"452"`); a non-numeric status falls back to `550`
    /// (permanent server error) so the client at least gets a
    /// sensible-shaped failure.
    fn maybe_override(&self, command: &str, payload: &str) -> Option<SmtpOverride> {
        let d = self.dispatcher.as_ref()?;
        let payload_owned = payload.to_string();
        let result = d.dispatch("smtp", command, move |s| {
            crate::lua::req_set_str(s, "payload", &payload_owned)
        });
        match result {
            crate::lua::Override::Tagged {
                status, message, ..
            } => {
                let code = status.parse::<u16>().unwrap_or(550);
                Some(SmtpOverride::Reply(code, message))
            }
            crate::lua::Override::Drop { record } => Some(SmtpOverride::Drop { record }),
            crate::lua::Override::Failed => Some(SmtpOverride::Reply(
                451,
                crate::lua::DISPATCH_FAILURE_MESSAGE.to_string(),
            )),
            crate::lua::Override::None => None,
        }
    }

    /// Carry out an override at a hook with no submission in hand:
    /// write the reply, or mark the connection for a silent close.
    async fn apply_override(&mut self, ov: SmtpOverride) -> std::io::Result<()> {
        match ov {
            SmtpOverride::Reply(code, msg) => self.write_str(&format!("{code} {msg}\r\n")).await,
            SmtpOverride::Drop { .. } => {
                self.dropped = true;
                Ok(())
            }
        }
    }

    async fn write_str(&mut self, s: &str) -> std::io::Result<()> {
        self.stream_mut().write_all(s.as_bytes()).await?;
        self.stream_mut().flush().await
    }

    async fn write_line(&mut self, code: u16, text: &str) -> std::io::Result<()> {
        self.stream_mut()
            .write_all(format!("{code} {text}\r\n").as_bytes())
            .await?;
        self.stream_mut().flush().await
    }

    async fn read_command(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> std::io::Result<ReadOutcome> {
        let mut buf = Vec::new();
        tokio::select! {
            biased;
            _ = crate::shutdown::requested(shutdown) => Ok(ReadOutcome::Shutdown),
            r = self.stream_mut().read_until(b'\n', &mut buf) => {
                let n = r?;
                Ok(if n == 0 {
                    ReadOutcome::PeerClosed
                } else {
                    ReadOutcome::Line(buf)
                })
            }
        }
    }

    /// Returns `true` if the connection should close.
    async fn dispatch(&mut self, line: &[u8]) -> std::io::Result<bool> {
        let Ok(line) = std::str::from_utf8(line) else {
            // The undecodable line could contain an AUTH initial response.
            self.request_log.record_with_conn(
                "smtp",
                "INVALID_COMMAND",
                serde_json::json!({ "reason": "invalid_utf8" }),
                Some(self.connection_id),
            );
            self.write_line(501, "command line is not valid UTF-8")
                .await?;
            return Ok(false);
        };
        let (verb, rest) = split_verb(strip_crlf(line));
        let upper = verb.to_ascii_uppercase();
        // Empty input still produces a "" verb that maps to a
        // 500 below; record it as well so the log captures
        // ratatoskr's literal command stream including stray
        // empty lines.
        //
        // For `AUTH <mech> [initial-response]` we record only the
        // mechanism token, never the credential payload -
        // /test/requests is exposed unauthenticated and the SASL
        // initial-response carries decoded user/pass for PLAIN /
        // LOGIN / XOAUTH2 / OAUTHBEARER. The 334 continuation
        // line is read directly inside `cmd_auth` and never
        // reaches `dispatch`, so we don't need to redact it here.
        let logged_args = if upper == "AUTH" {
            rest.split_whitespace().next().unwrap_or("")
        } else {
            rest
        };
        self.request_log.record_with_conn(
            "smtp",
            upper.clone(),
            serde_json::json!({ "args": logged_args }),
            Some(self.connection_id),
        );
        if let Some(rule) = &self.config.post_auth_ehlo
            && rule.commands.contains(&upper)
        {
            let (reply, disconnect) = if self.state.post_auth_ehlo {
                (Some(rule.replies.join("\r\n")), rule.disconnect)
            } else {
                (rule.before.clone(), false)
            };
            if let Some(reply) = reply {
                if upper == "RSET" && !disconnect {
                    self.reset_envelope();
                }
                self.write_str(&format!("{reply}\r\n")).await?;
                return Ok(disconnect);
            }
        }
        let quit = match upper.as_str() {
            "EHLO" | "HELO" => self.cmd_ehlo(rest, upper == "EHLO").await.map(|_| false),
            "STARTTLS" => self.cmd_starttls().await.map(|_| false),
            "AUTH" => self.cmd_auth(rest).await.map(|_| false),
            "MAIL" => self.cmd_mail(rest).await.map(|_| false),
            "RCPT" => self.cmd_rcpt(rest).await.map(|_| false),
            "DATA" => self.cmd_data().await.map(|_| false),
            "RSET" => self.cmd_rset().await.map(|_| false),
            "NOOP" => self.write_line(250, "OK").await.map(|_| false),
            "VRFY" | "EXPN" | "HELP" => self
                .write_line(502, "command not implemented")
                .await
                .map(|_| false),
            "QUIT" => self.cmd_quit().await.map(|_| true),
            "" => self.write_line(500, "empty command").await.map(|_| false),
            other => self
                .write_line(500, &format!("unknown command {other}"))
                .await
                .map(|_| false),
        }?;
        // A scripted `drop` ends the connection with no reply.
        Ok(quit || self.dropped)
    }

    // ── Commands ────────────────────────────────────────────────────

    async fn cmd_ehlo(&mut self, rest: &str, extended: bool) -> std::io::Result<()> {
        let host = rest.trim();
        self.state.ehlo = Some(host.to_string());
        self.reset_envelope();
        self.state.post_auth_ehlo |= extended && self.state.auth.is_some();
        let greeting = self
            .config
            .ehlo_greeting
            .as_deref()
            .unwrap_or("saehrimnir greets you");
        if !extended
            && (self.config.ehlo_greeting.is_some() || self.config.ehlo_capabilities.is_some())
        {
            let reply = format!("250 {greeting}\r\n");
            return self.write_str(&reply).await;
        }
        if let Some(capabilities) = &self.config.ehlo_capabilities {
            let reply = if let Some((last, preceding)) = capabilities.split_last() {
                let mut reply = format!("250-{greeting}\r\n");
                for capability in preceding {
                    reply.push_str(&format!("250-{capability}\r\n"));
                }
                reply.push_str(&format!("250 {last}\r\n"));
                reply
            } else {
                format!("250 {greeting}\r\n")
            };
            return self.write_str(&reply).await;
        }
        let greeting = format!("250-{greeting}\r\n");
        let advertise_starttls = self.tls_acceptor.is_some() && !self.tls_active;
        // Multi-line 250 reply per RFC 5321: each line except the
        // last uses `250-`; the last uses `250 ` (space).
        self.stream_mut().write_all(greeting.as_bytes()).await?;
        // Advertise a SIZE limit well above any message a harness gate
        // sends. The SMTP client parses this advertised limit and refuses
        // (client-side, before DATA) any message whose octet length
        // exceeds it - so the old 50MB (52428800) limit fast-failed a
        // ~67MB send with a transport.network error in ~500ms. 256 MiB
        // clears the large-attachment regression while still modelling a
        // real server that bounds message size. The mock buffers and
        // accepts the full DATA regardless; it never enforces this.
        self.stream_mut()
            .write_all(b"250-SIZE 268435456\r\n")
            .await?;
        self.stream_mut().write_all(b"250-8BITMIME\r\n").await?;
        // RFC 4865 requires both limits. Keep the advertised limits fixed
        // so scheduled-send tests do not depend on the server clock.
        self.stream_mut()
            .write_all(b"250-FUTURERELEASE 999999999 9999-12-31T23:59:59Z\r\n")
            .await?;
        if advertise_starttls {
            self.stream_mut().write_all(b"250-STARTTLS\r\n").await?;
        }
        self.stream_mut()
            .write_all(b"250 AUTH PLAIN LOGIN XOAUTH2\r\n")
            .await?;
        self.stream_mut().flush().await
    }

    async fn cmd_starttls(&mut self) -> std::io::Result<()> {
        if self.tls_active {
            return self.write_line(503, "TLS already active").await;
        }
        let Some(acceptor) = self.tls_acceptor.clone() else {
            return self.write_line(502, "STARTTLS not supported").await;
        };
        self.write_line(220, "Ready to start TLS").await?;
        // Surrender the BufStream and pull out the inner boxed
        // stream. RFC 3207 says the server MUST discard any data
        // read after the 220 - the BufStream's internal buffer is
        // dropped along with it, so we don't need to do anything
        // explicit.
        let bufstream = self
            .stream
            .take()
            .expect("smtp stream already taken in cmd_starttls");
        let inner: Box<dyn AsyncStream> = bufstream.into_inner();
        let new_boxed = crate::tls::accept(&acceptor, inner).await?;
        self.stream = Some(BufStream::new(new_boxed));
        self.tls_active = true;
        // Per RFC 3207 §4.2 the server MUST discard any prior knowledge
        // it had about the session. We zero the state so the client's
        // forthcoming EHLO repopulates it.
        self.state = SmtpState::default();
        Ok(())
    }

    async fn cmd_auth(&mut self, rest: &str) -> std::io::Result<()> {
        let mut parts = rest.splitn(2, ' ');
        let mech = parts.next().unwrap_or("").to_ascii_uppercase();
        let initial_response = parts.next().map(|s| s.trim().to_string());
        match mech.as_str() {
            "PLAIN" | "LOGIN" | "XOAUTH2" | "OAUTHBEARER" => {
                let response_b64 = match initial_response {
                    Some(s) => Some(s),
                    None => {
                        // Prompt with a 334 challenge and consume one
                        // continuation line.
                        self.stream_mut().write_all(b"334 \r\n").await?;
                        self.stream_mut().flush().await?;
                        let mut buf = Vec::new();
                        let n = self.stream_mut().read_until(b'\n', &mut buf).await?;
                        if n == 0 {
                            return Ok(());
                        }
                        let Ok(line) = std::str::from_utf8(&buf) else {
                            return self
                                .write_line(501, "AUTH response is not valid UTF-8")
                                .await;
                        };
                        let stripped = strip_crlf(line).to_string();
                        if stripped == "*" {
                            return self.write_line(501, "AUTH cancelled").await;
                        }
                        // For LOGIN the server normally sends a second
                        // 334 prompt for the password. v0 simplifies by
                        // accepting whatever the client sent and
                        // skipping the second round-trip. lettre
                        // tolerates this because we return 235 directly.
                        Some(stripped)
                    }
                };
                // Consult the Lua dispatcher BEFORE binding the
                // connection's account. The override payload is the
                // mechanism name (e.g. "PLAIN"); the SASL response
                // itself is deliberately omitted (it carries
                // decoded credentials and the request log already
                // redacts it - see `dispatch`'s logged_args
                // handling). A fixture that wants to inject
                // AUTH-time failures returns `{ status, message }`
                // where `status` is the SMTP numeric code (e.g.
                // `"535"` for invalid credentials, `"454"` for a
                // temporary problem); the override skips both the
                // account binding and the 235 success line.
                if let Some(ov) = self.maybe_override("AUTH", &mech) {
                    return self.apply_override(ov).await;
                }
                if let Some(b64) = response_b64
                    && let Some(decoded) = crate::imap::sasl_decode_b64(&b64)
                {
                    if let Some(token) = crate::imap::sasl_extract_bearer(&decoded)
                        && let Some(id) = self.account_id_for_bearer(&token)
                    {
                        self.account_id = id;
                    } else if let Some(user) =
                        crate::imap::sasl_extract_username(mech.as_str(), &decoded)
                        && let Some(id) = self.account_id_for_username(&user)
                    {
                        self.account_id = id;
                    }
                }
                self.state.auth = Some(mech.clone());
                self.write_line(235, "authentication accepted").await
            }
            "" => self.write_line(501, "AUTH missing mechanism").await,
            _ => self.write_line(504, "unsupported SASL mechanism").await,
        }
    }

    /// A bearer binds only an account the fixture declares (see
    /// `oauth::declared_account_for_token`); otherwise the `user=`
    /// fallback runs.
    fn account_id_for_bearer(&self, token: &str) -> Option<String> {
        let fixture = self.fixture.read().expect("fixture lock poisoned");
        crate::oauth::declared_account_for_token(&fixture, &self.token_store, token)
    }

    fn account_id_for_username(&self, identity: &str) -> Option<String> {
        let fixture = self.fixture.read().expect("fixture lock poisoned");
        let trimmed = identity.trim();
        fixture
            .accounts
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(trimmed))
            .map(|a| a.id.clone())
    }

    async fn cmd_mail(&mut self, rest: &str) -> std::io::Result<()> {
        if self.state.ehlo.is_none() {
            return self.write_line(503, "send EHLO first").await;
        }
        // The hook sees the argument trimmed, as it always has; the
        // parser sees it untrimmed, since the RFC form puts the path
        // right after the colon.
        let Some(argument) = strip_prefix_ci(rest, "FROM:") else {
            return self.write_line(501, "expected MAIL FROM:<addr>").await;
        };
        if let Some(ov) = self.maybe_override("MAIL", argument.trim()) {
            return self.apply_override(ov).await;
        }
        let envelope = match crate::smtp_path::parse(argument, PathKind::Reverse) {
            Ok(e) => e,
            Err(e) => return self.write_envelope_error("MAIL FROM", e).await,
        };
        self.state.from = Some(envelope.mailbox);
        self.state.from_params = envelope.params;
        self.state.rcpts.clear();
        self.state.rcpt_params.clear();
        self.write_line(250, "OK").await
    }

    async fn cmd_rcpt(&mut self, rest: &str) -> std::io::Result<()> {
        if self.state.from.is_none() {
            return self.write_line(503, "send MAIL FROM first").await;
        }
        let Some(argument) = strip_prefix_ci(rest, "TO:") else {
            return self.write_line(501, "expected RCPT TO:<addr>").await;
        };
        if let Some(ov) = self.maybe_override("RCPT", argument.trim()) {
            return self.apply_override(ov).await;
        }
        let envelope = match crate::smtp_path::parse(argument, PathKind::Forward) {
            Ok(e) => e,
            Err(e) => return self.write_envelope_error("RCPT TO", e).await,
        };
        self.state.rcpts.push(envelope.mailbox);
        self.state.rcpt_params.push(envelope.params);
        self.write_line(250, "OK").await
    }

    /// `501` for a refused `MAIL FROM:` / `RCPT TO:` argument, naming
    /// whether the path or a parameter failed and why. Nothing was
    /// committed to the envelope.
    async fn write_envelope_error(
        &mut self,
        command: &str,
        error: EnvelopeError,
    ) -> std::io::Result<()> {
        let text = match error {
            EnvelopeError::Path(why) => format!("malformed {command} path: {why}"),
            EnvelopeError::Param(why) => {
                format!("malformed {command} extension parameter: {why}")
            }
        };
        self.write_line(501, &text).await
    }

    async fn cmd_data(&mut self) -> std::io::Result<()> {
        // Bound here, not defaulted at construction: `Some("")` is an
        // accepted null reverse path, so an absent sender must never
        // turn into one.
        let from = match &self.state.from {
            Some(from) if !self.state.rcpts.is_empty() => from.clone(),
            _ => {
                return self
                    .write_line(503, "DATA requires MAIL FROM + at least one RCPT TO")
                    .await;
            }
        };
        if let Some(ov) = self.maybe_override("DATA", "") {
            return self.apply_override(ov).await;
        }
        self.write_line(354, "send data, terminate with <CRLF>.<CRLF>")
            .await?;

        let Some(data) = self.read_data_body().await? else {
            // Peer closed before the terminator: no payload was handed
            // over, so no attempt, no row, no submission. Close.
            self.dropped = true;
            return Ok(());
        };
        let attempt = self.log.next_attempt();
        let submission = Submission {
            from,
            recipients: std::mem::take(&mut self.state.rcpts),
            from_params: std::mem::take(&mut self.state.from_params),
            rcpt_params: std::mem::take(&mut self.state.rcpt_params),
            auth_mechanism: self.state.auth.clone(),
            account_id: self.account_id.clone(),
            data,
            received_at: Timestamp::now(),
            sent_email_id: None,
            seq: 0,
        };
        // Reset envelope state so a second transaction on this
        // connection starts clean.
        self.state.from = None;
        self.state.rcpts.clear();
        self.state.rcpt_params.clear();

        // `DATA_END` fires with the whole payload read and before the
        // final reply: the one point where a client has handed the
        // message over but cannot yet know whether it was taken. A
        // `drop` closes with no reply (the ambiguous ending), logging
        // the submission or not per `record`; a reply override logs it
        // iff its code is 2xx, so what the client is told and what the
        // log holds never disagree. A `wait(ms)` in the callback stalls
        // the reply past a client deadline either way.
        // `req.payload` is the message's Message-ID (no angle brackets,
        // empty when absent), so a script can pick which message to
        // fault; `req.call_index` tells a first attempt from a resend.
        let headers = mail_parser::MessageParser::default().parse_headers(&submission.data);
        let message_id = headers
            .as_ref()
            .and_then(|m| m.message_id().map(str::to_string))
            .unwrap_or_default();
        let subject = headers
            .as_ref()
            .and_then(|m| m.subject().map(str::to_string));
        // One `DATA_END` row per received payload, before any override
        // judges it: what the client handed over, never the body. The
        // `DATA` row only carries the (empty) command args.
        self.request_log.record_with_conn(
            "smtp",
            "DATA_END".to_string(),
            serde_json::json!({
                "attempt": attempt,
                "message_id": message_id,
                "size": submission.data.len(),
                "subject": subject,
            }),
            Some(self.connection_id),
        );
        match self.maybe_override("DATA_END", &message_id) {
            None => {
                self.accept(submission, attempt).await;
                self.write_line(250, "OK queued").await
            }
            Some(SmtpOverride::Reply(code, msg)) => {
                if (200..300).contains(&code) {
                    self.accept(submission, attempt).await;
                } else {
                    self.record_outcome(serde_json::json!({
                        "attempt": attempt,
                        "outcome": "refused",
                        "code": code,
                    }));
                }
                self.write_str(&format!("{code} {msg}\r\n")).await
            }
            Some(SmtpOverride::Drop { record }) => {
                if record {
                    self.accept(submission, attempt).await;
                } else {
                    self.record_outcome(serde_json::json!({
                        "attempt": attempt,
                        "outcome": "dropped",
                    }));
                }
                self.dropped = true;
                Ok(())
            }
        }
    }

    /// The attempt's one terminal `SUBMISSION` request-log row.
    fn record_outcome(&self, detail: serde_json::Value) {
        self.request_log
            .record_with_conn("smtp", "SUBMISSION", detail, Some(self.connection_id));
    }

    /// Record an accepted submission: file it into the account's Sent
    /// mailbox when the fixture asks (`[smtp] file_sent`), log it, then
    /// publish it to the spool and write the attempt's terminal
    /// `SUBMISSION` row. Every path that logs a submission comes through
    /// here, and every caller awaits it before its reply or recorded-drop
    /// close, so a client told its send succeeded can read the files.
    ///
    /// The spool write and the row share one blocking job, so a
    /// published pair is never left without its row by a cancelled
    /// connection task. A spool failure is reported in the row and on
    /// stderr and does not change the SMTP outcome.
    // `&mut self`: `Conn` is not `Sync`, so a shared borrow held across
    // the await would make the connection future `!Send`.
    async fn accept(&mut self, mut submission: Submission, attempt: u64) {
        submission.sent_email_id = self.file_sent(&submission);
        let spool = self.log.spool().cloned();
        let copy = spool.as_ref().map(|_| submission.clone());
        let seq = self.log.push(submission);
        let request_log = self.request_log.clone();
        let conn = Some(self.connection_id);
        let job = move || {
            let mut detail = serde_json::json!({
                "attempt": attempt,
                "outcome": "accepted",
                "seq": seq,
            });
            match (spool, copy) {
                (Some(spool), Some(mut copy)) => {
                    copy.seq = seq;
                    let published =
                        serde_json::to_vec_pretty(&SubmissionJson::from_submission(&copy))
                            .map_err(std::io::Error::other)
                            .and_then(|json| spool.publish(seq, &json, &copy.data));
                    match published {
                        Ok(stem) => detail["file"] = stem.into(),
                        Err(e) => {
                            eprintln!(
                                "saehrimnir: smtp spool {} submission {seq}: {e}",
                                spool.dir().display()
                            );
                            detail["spool_error"] = e.to_string().into();
                        }
                    }
                }
                _ => detail["spool"] = "off".into(),
            }
            request_log.record_with_conn("smtp", "SUBMISSION", detail, conn);
        };
        if let Err(e) = tokio::task::spawn_blocking(job).await {
            eprintln!("saehrimnir: smtp spool job failed: {e}");
        }
    }

    /// File `submission` byte for byte as a `$seen` email in its
    /// account's `role = "sent"` mailbox, as Gmail and Exchange file a
    /// relayed message. Only for an `AUTH`-ed connection: without AUTH
    /// there is no sender whose Sent the copy belongs in. Lands as a
    /// one-op `email_create` step through `test_admin::commit_step`
    /// (the `POST /test/email` transaction), so it is one transition
    /// every protocol observes, and pushes like one.
    fn file_sent(&self, submission: &Submission) -> Option<String> {
        use crate::fixture::{ChangeOp, ChangeStep, Email, Role};
        submission.auth_mechanism.as_ref()?;
        let mut fix = self.fixture.write().expect("fixture lock poisoned");
        if !fix.smtp.file_sent {
            return None;
        }
        let account_id = submission.account_id.clone();
        let sent = fix
            .mailboxes_for(&account_id)
            .find(|m| m.role == Some(Role::Sent))
            .map(|m| m.id.clone())?;
        let id = fix.mint_email_id();
        let received_at = fix.delivery_anchor();
        let mut email = Email::from_raw_rfc822(
            id.clone(),
            account_id,
            None,
            vec![sent],
            vec!["$seen".to_string()],
            received_at,
            &submission.data,
        );
        if let Some(thread) = fix.reply_thread(&email) {
            email.thread_id = thread;
        }
        let step = ChangeStep {
            id: format!("smtp:{id}"),
            ops: vec![ChangeOp::EmailCreate(Box::new(email))],
        };
        match crate::test_admin::commit_step(&mut fix, &step) {
            Ok(_) => Some(id),
            Err((_, payload)) => {
                eprintln!("saehrimnir: smtp Sent filing refused: {payload}");
                None
            }
        }
    }

    /// Read the DATA payload as octets, up to the `.` terminator line.
    /// Every octet is kept as sent (bare CR, bare LF, non-UTF-8, each
    /// line's own ending) except that one leading `.` is removed from a
    /// dot-stuffed line (RFC 5321 4.5.2). The terminator is a line that
    /// is exactly `.CRLF` (or `.LF`, leniently), checked before
    /// unstuffing so `..CRLF` stays a data line holding one dot. `None`
    /// when the peer closes before the terminator: an incomplete
    /// transaction, never a submission.
    async fn read_data_body(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = self.stream_mut().read_until(b'\n', &mut line).await?;
            if n == 0 || line.last() != Some(&b'\n') {
                return Ok(None);
            }
            if line == b".\r\n" || line == b".\n" {
                return Ok(Some(out));
            }
            let body = line.strip_prefix(&b"."[..]).unwrap_or(&line);
            out.extend_from_slice(body);
        }
    }

    fn reset_envelope(&mut self) {
        self.state.from = None;
        self.state.from_params.clear();
        self.state.rcpts.clear();
        self.state.rcpt_params.clear();
    }

    async fn cmd_rset(&mut self) -> std::io::Result<()> {
        self.reset_envelope();
        self.write_line(250, "OK").await
    }

    async fn cmd_quit(&mut self) -> std::io::Result<()> {
        self.write_line(221, "saehrimnir bye").await
    }
}

fn strip_crlf(s: &str) -> &str {
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

fn split_verb(line: &str) -> (&str, &str) {
    match line.split_once(' ') {
        Some((v, r)) => (v, r),
        None => (line, ""),
    }
}

/// `s` without an ASCII `prefix` matched case-insensitively. Boundary
/// safe: a multi-byte character straddling the prefix length is no
/// match, never a panic (`MAIL FROM\u{e9}` gets its `501`).
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Load the canonical small fixture for tests that don't care
    /// about specific resources. Primary account is `account-1`.
    fn test_fixture() -> crate::shared::FixtureHandle {
        let fix = crate::fixture::load(std::path::Path::new("fixtures/jmap-small.toml"))
            .expect("default fixture loads");
        crate::shared::handle(fix)
    }

    async fn run_script(script: &[u8]) -> (String, SubmissionLog) {
        let log = SubmissionLog::new();
        let (server, mut client) = tokio::io::duplex(32 * 1024);
        let (_tx, rx) = watch::channel(false);
        let log_clone = log.clone();
        let task = tokio::spawn(async move {
            let mut rx = rx;
            serve_connection(
                server,
                log_clone,
                None,
                test_fixture(),
                crate::oauth::TokenStore::default(),
                None,
                crate::request_log::RequestLog::default(),
                crate::latency::LatencyKnob::default(),
                &mut rx,
            )
            .await
        });
        client.write_all(script).await.unwrap();
        client.shutdown().await.unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).await.unwrap();
        task.await.unwrap().unwrap();
        (String::from_utf8(buf).unwrap(), log)
    }

    #[tokio::test]
    async fn greeting_emitted_immediately() {
        let (out, _) = run_script(b"").await;
        assert_eq!(out, GREETING);
    }

    #[tokio::test]
    async fn ehlo_emits_capability_list() {
        let (out, _) = run_script(b"EHLO me.local\r\nQUIT\r\n").await;
        assert!(out.contains("250-saehrimnir greets you\r\n"));
        assert!(out.contains("250-SIZE 268435456\r\n"));
        assert!(out.contains("250-8BITMIME\r\n"));
        assert!(out.contains("250-FUTURERELEASE 999999999 9999-12-31T23:59:59Z\r\n"));
        // Last line uses space, not dash, so lettre's parser stops.
        assert!(out.contains("250 AUTH PLAIN LOGIN XOAUTH2\r\n"));
        // Banned advertisements.
        for k in ["STARTTLS", "CHUNKING", "PIPELINING", "DSN"] {
            assert!(!out.contains(k), "advertised banned cap {k}: {out:?}");
        }
        assert!(out.contains("221 saehrimnir bye\r\n"));
    }

    #[tokio::test]
    async fn auth_with_initial_response_is_accepted() {
        let (out, _) = run_script(b"EHLO me\r\nAUTH PLAIN AGFsaWNlAGh1bnRlcg==\r\nQUIT\r\n").await;
        assert!(out.contains("235 authentication accepted\r\n"));
    }

    #[tokio::test]
    async fn auth_with_continuation_is_accepted() {
        let (out, _) =
            run_script(b"EHLO me\r\nAUTH PLAIN\r\nAGFsaWNlAGh1bnRlcg==\r\nQUIT\r\n").await;
        assert!(out.contains("334 \r\n"), "expected challenge: {out:?}");
        assert!(out.contains("235 authentication accepted\r\n"));
    }

    #[tokio::test]
    async fn auth_unsupported_mechanism_is_504() {
        let (out, _) = run_script(b"EHLO me\r\nAUTH GSSAPI\r\nQUIT\r\n").await;
        assert!(out.contains("504 unsupported SASL mechanism"));
    }

    #[tokio::test]
    async fn mail_before_ehlo_is_503() {
        let (out, _) = run_script(b"MAIL FROM:<a@b>\r\nQUIT\r\n").await;
        assert!(out.contains("503 send EHLO first"));
    }

    #[tokio::test]
    async fn rcpt_before_mail_is_503() {
        let (out, _) = run_script(b"EHLO me\r\nRCPT TO:<a@b>\r\nQUIT\r\n").await;
        assert!(out.contains("503 send MAIL FROM first"));
    }

    #[tokio::test]
    async fn data_without_recipients_is_503() {
        let (out, _) = run_script(b"EHLO me\r\nMAIL FROM:<a@b>\r\nDATA\r\nQUIT\r\n").await;
        assert!(out.contains("503 DATA requires MAIL FROM + at least one RCPT TO"));
    }

    #[tokio::test]
    async fn full_submission_is_captured_and_dot_unstuffed() {
        let script = b"\
            EHLO me.local\r\n\
            AUTH PLAIN AGFsaWNlAGh1bnRlcg==\r\n\
            MAIL FROM:<alice@example.com>\r\n\
            RCPT TO:<bob@example.com>\r\n\
            RCPT TO:<carol@example.com>\r\n\
            DATA\r\n\
            From: <alice@example.com>\r\n\
            To: <bob@example.com>\r\n\
            Subject: hi\r\n\
            \r\n\
            ..literally a leading dot\r\n\
            normal line\r\n\
            .\r\n\
            QUIT\r\n";
        let (out, log) = run_script(script).await;
        assert!(out.contains("354 send data"));
        assert!(out.contains("250 OK queued"));

        let snap = log.snapshot();
        assert_eq!(snap.len(), 1);
        let s = &snap[0];
        assert_eq!(s.from, "alice@example.com");
        assert_eq!(
            s.recipients,
            vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(s.auth_mechanism.as_deref(), Some("PLAIN"));

        let body = String::from_utf8(s.data.clone()).unwrap();
        assert!(body.contains("From: <alice@example.com>\r\n"));
        assert!(body.contains("Subject: hi\r\n"));
        // The "..literally" line should have been un-stuffed to one
        // leading dot.
        assert!(body.contains(".literally a leading dot\r\n"));
        assert!(!body.contains("..literally"));
    }

    #[tokio::test]
    async fn rset_clears_envelope_state() {
        let script = b"\
            EHLO me\r\n\
            MAIL FROM:<a@b>\r\n\
            RSET\r\n\
            RCPT TO:<c@d>\r\n\
            QUIT\r\n";
        let (out, _) = run_script(script).await;
        // After RSET, RCPT without MAIL FROM is 503.
        assert!(out.contains("503 send MAIL FROM first"));
    }

    #[tokio::test]
    async fn unknown_command_is_500() {
        let (out, _) = run_script(b"EHLO me\r\nFROBNICATE\r\nQUIT\r\n").await;
        assert!(out.contains("500 unknown command FROBNICATE"));
    }

    #[tokio::test]
    async fn mail_and_rcpt_capture_extension_parameters() {
        let script = b"\
            EHLO me\r\n\
            AUTH PLAIN AGFsaWNlAGh1bnRlcg==\r\n\
            MAIL FROM:<a@b> SIZE=1234 BODY=8BITMIME ENVID=foo holduntil=2030-01-01T00:00:00Z\r\n\
            RCPT TO:<c@d> NOTIFY=SUCCESS,FAILURE ORCPT=rfc822;c@d\r\n\
            RCPT TO:<e@f>\r\n\
            DATA\r\n\
            hi\r\n\
            .\r\n\
            QUIT\r\n";
        let (out, log) = run_script(script).await;
        assert!(out.contains("250 OK queued"));
        let snap = log.snapshot();
        let s = &snap[0];
        assert_eq!(s.from, "a@b");
        assert_eq!(s.from_params.get("SIZE").map(String::as_str), Some("1234"));
        assert_eq!(
            s.from_params.get("BODY").map(String::as_str),
            Some("8BITMIME")
        );
        assert_eq!(s.from_params.get("ENVID").map(String::as_str), Some("foo"));
        assert_eq!(
            s.from_params.get("HOLDUNTIL").map(String::as_str),
            Some("2030-01-01T00:00:00Z")
        );

        assert_eq!(s.recipients, vec!["c@d".to_string(), "e@f".to_string()]);
        assert_eq!(s.rcpt_params.len(), 2);
        assert_eq!(
            s.rcpt_params[0].get("NOTIFY").map(String::as_str),
            Some("SUCCESS,FAILURE")
        );
        assert_eq!(
            s.rcpt_params[0].get("ORCPT").map(String::as_str),
            Some("rfc822;c@d")
        );
        assert!(s.rcpt_params[1].is_empty());
    }

    #[tokio::test]
    async fn large_size_param_is_accepted_and_buffered() {
        // Regression for the SMTP client large-message fast-fail: the
        // mock must accept a `MAIL FROM ... SIZE=NN` for NN well above
        // 67MB and buffer the full DATA. Here we assert the envelope-
        // level acceptance (the EHLO advertises 256 MiB, so the client
        // never refuses client-side) plus a multi-line DATA body that
        // round-trips into the submission log.
        let script = b"\
            EHLO me\r\n\
            AUTH PLAIN AGFsaWNlAGh1bnRlcg==\r\n\
            MAIL FROM:<a@b> SIZE=70254592\r\n\
            RCPT TO:<c@d>\r\n\
            DATA\r\n\
            Subject: big\r\n\
            \r\n\
            payload line one\r\n\
            payload line two\r\n\
            .\r\n\
            QUIT\r\n";
        let (out, log) = run_script(script).await;
        assert!(out.contains("250-SIZE 268435456\r\n"));
        assert!(out.contains("250 OK queued"));
        let snap = log.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap[0].from_params.get("SIZE").map(String::as_str),
            Some("70254592")
        );
        let body = String::from_utf8(snap[0].data.clone()).unwrap();
        assert!(body.contains("payload line one\r\n"));
        assert!(body.contains("payload line two\r\n"));
    }

    #[tokio::test]
    async fn malformed_envelope_param_is_501() {
        let script = b"\
            EHLO me\r\n\
            MAIL FROM:<a@b> =bogus\r\n\
            QUIT\r\n";
        let (out, _) = run_script(script).await;
        assert!(out.contains("501 malformed MAIL FROM extension parameter"));
    }

    /// The captured envelope is the mailbox each path names: brackets
    /// gone, `""` for the null reverse path, a quoted local part kept
    /// whole even with a space and a `>` in it.
    #[tokio::test]
    async fn envelope_captures_bare_mailboxes() {
        let script = b"\
            EHLO me\r\n\
            MAIL FROM:<> BODY=8BITMIME\r\n\
            RCPT TO:<\"john >doe\"@example.com> NOTIFY=NEVER\r\n\
            RCPT TO:<Postmaster>\r\n\
            DATA\r\n\
            hi\r\n\
            .\r\n\
            QUIT\r\n";
        let (out, log) = run_script(script).await;
        assert!(out.contains("250 OK queued"), "{out}");
        let snap = log.snapshot();
        assert_eq!(snap[0].from, "");
        assert_eq!(
            snap[0].from_params.get("BODY").map(String::as_str),
            Some("8BITMIME")
        );
        assert_eq!(
            snap[0].recipients,
            vec![
                "\"john >doe\"@example.com".to_string(),
                "Postmaster".to_string()
            ]
        );
        assert_eq!(
            snap[0].rcpt_params[0].get("NOTIFY").map(String::as_str),
            Some("NEVER")
        );
    }

    /// A refused path is `501` naming the path, and commits nothing: the
    /// envelope stays as it was, so DATA still has no recipient.
    #[tokio::test]
    async fn malformed_paths_are_501_and_commit_nothing() {
        let script = "\
            EHLO me\r\n\
            MAIL FROM:a@b\r\n\
            MAIL FROM: <a@b>\r\n\
            MAIL FROM\u{e9}\r\n\
            MAIL FROM:<a@b>\r\n\
            RCPT TO:<>\r\n\
            RCPT TO:c@d\r\n\
            DATA\r\n\
            QUIT\r\n";
        let (out, log) = run_script(script.as_bytes()).await;
        assert_eq!(
            out.matches("501 malformed MAIL FROM path: ").count(),
            2,
            "{out}"
        );
        // A multi-byte character where the colon belongs is a plain
        // syntax error, not a panic that drops the connection.
        assert!(out.contains("501 expected MAIL FROM:<addr>"), "{out}");
        assert_eq!(
            out.matches("501 malformed RCPT TO path: ").count(),
            2,
            "{out}"
        );
        assert!(out.contains("503 DATA requires"), "{out}");
        assert!(log.snapshot().is_empty());
    }

    #[tokio::test]
    async fn shutdown_signal_drops_connection() {
        let log = SubmissionLog::new();
        let (server, mut client) = tokio::io::duplex(8192);
        let (tx, rx) = watch::channel(false);
        let log_clone = log.clone();
        let task = tokio::spawn(async move {
            let mut rx = rx;
            serve_connection(
                server,
                log_clone,
                None,
                test_fixture(),
                crate::oauth::TokenStore::default(),
                None,
                crate::request_log::RequestLog::default(),
                crate::latency::LatencyKnob::default(),
                &mut rx,
            )
            .await
        });
        let mut greet = vec![0u8; GREETING.len()];
        client.read_exact(&mut greet).await.unwrap();
        tx.send(true).unwrap();
        let mut tail = Vec::new();
        client.read_to_end(&mut tail).await.unwrap();
        let s = String::from_utf8(tail).unwrap();
        assert!(s.contains("421 saehrimnir shutting down"));
        task.await.unwrap().unwrap();
    }
}
