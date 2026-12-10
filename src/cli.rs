use std::path::PathBuf;

use clap::Parser;

/// Deterministic mock email-protocol server.
///
/// Loads a fixture, binds one TCP port per protocol, writes a readiness
/// sentinel, and serves until SIGTERM. Designed to be spawned by brokkr's
/// `[ratatoskr]` sync commands.
#[derive(Debug, Parser)]
#[command(version, about, long_about = None)]
pub struct Args {
    /// JMAP HTTP port. `0` (default) picks an ephemeral port; the
    /// chosen port lands in the readiness file under `JMAP <port>`.
    #[arg(long = "jmap-port", alias = "port", default_value_t = 0)]
    pub jmap_port: u16,

    /// IMAP TCP port. `0` (default) picks an ephemeral port; the
    /// chosen port lands in the readiness file under `IMAP <port>`.
    #[arg(long = "imap-port", default_value_t = 0)]
    pub imap_port: u16,

    /// SMTP submission port. `0` (default) picks an ephemeral port;
    /// the chosen port lands in the readiness file under `SMTP <port>`.
    #[arg(long = "smtp-port", default_value_t = 0)]
    pub smtp_port: u16,

    /// Microsoft Graph mock port. `0` (default) picks an ephemeral
    /// port; the chosen port lands in the readiness file under
    /// `GRAPH <port>`. Mounts `/v1.0/me/...` mail-sync endpoints.
    #[arg(long = "graph-port", default_value_t = 0)]
    pub graph_port: u16,

    /// Gmail mock port. `0` (default) picks an ephemeral port; the
    /// chosen port lands in the readiness file under `GMAIL <port>`.
    /// Mounts `/gmail/v1/users/me/...` endpoints.
    #[arg(long = "gmail-port", default_value_t = 0)]
    pub gmail_port: u16,

    /// Google Calendar mock port. `0` (default) picks an ephemeral
    /// port; the chosen port lands in the readiness file under
    /// `GCAL <port>`. Mounts `/calendar/v3/users/me/calendarList`
    /// and `/calendar/v3/calendars/{id}/events[/...]`.
    #[arg(long = "gcal-port", default_value_t = 0)]
    pub gcal_port: u16,

    /// Google People API mock port. `0` (default) picks an ephemeral
    /// port; the chosen port lands in the readiness file under
    /// `PEOPLE <port>`. Mounts `/v1/people/me/connections` and
    /// `/v1/otherContacts` for ratatoskr's contacts client (real
    /// Google People API lives on a separate host from Gmail, so we
    /// host it as a sibling listener rather than a path mount).
    #[arg(long = "people-port", default_value_t = 0)]
    pub people_port: u16,

    /// CalDAV mock port. `0` (default) picks an ephemeral port; the
    /// chosen port lands in the readiness file under `CALDAV <port>`.
    /// Mounts the WebDAV/CalDAV verb surface (PROPFIND, REPORT, GET,
    /// PUT, DELETE) under `/`, `/principals/{user}/`, and
    /// `/calendars/{user}/...`.
    #[arg(long = "caldav-port", default_value_t = 0)]
    pub caldav_port: u16,

    /// CardDAV mock port. `0` (default) picks an ephemeral port; the
    /// chosen port lands in the readiness file under `CARDDAV <port>`.
    /// Mounts the WebDAV/CardDAV verb surface (PROPFIND, REPORT, GET,
    /// PUT, DELETE) under `/`, `/principals/{user}/`, and
    /// `/addressbooks/{user}/...`.
    #[arg(long = "carddav-port", default_value_t = 0)]
    pub carddav_port: u16,

    /// Exchange Web Services (EWS) mock port. `0` (default) picks an
    /// ephemeral port. No readiness-file line (the harness-side reader
    /// rejects the name; see `reference/orchestration.md`), so a
    /// harness reaches EWS through the Graph listener's co-mount.
    /// Mounts the SOAP Autodiscover endpoint
    /// (`/autodiscover/autodiscover.svc`) and the EWS operation
    /// endpoint (`/EWS/Exchange.asmx`: FindFolder / FindItem / GetItem
    /// over public folders + Subscribe / GetStreamingEvents /
    /// Unsubscribe streaming notifications).
    #[arg(long = "ews-port", default_value_t = 0)]
    pub ews_port: u16,

    /// Implicit-TLS IMAP port (the `imaps` / 993 shape: TLS handshake
    /// before the greeting). Opt-in: absent means the listener is not
    /// bound and no sentinel line is written. When given (`0` picks an
    /// ephemeral port) the chosen port lands in the readiness file
    /// under `IMAPS <port>`. The plain IMAP port offers STARTTLS either
    /// way.
    #[arg(long = "imaps-port")]
    pub imaps_port: Option<u16>,

    /// HTTPS port serving the fixture downloads (`/files/...`, the same
    /// routes the JMAP listener serves over plain HTTP) with the
    /// process TLS certificate. Opt-in: absent means not bound. Never
    /// written to the readiness file (a sentinel reader that does not
    /// know the name would reject the run), so pass a fixed port and
    /// point the client at it; `0` picks an ephemeral port, reported on
    /// stderr only.
    #[arg(long = "files-tls-port")]
    pub files_tls_port: Option<u16>,

    /// Extra subject alt name on the TLS certificate, on top of
    /// `localhost`, `saehrimnir.test` and `127.0.0.1`. Repeatable. For a
    /// client that pins a real host name (e.g.
    /// `cvws.icloud-content.com`) and is pointed at the mock by a
    /// development resolve override.
    #[arg(long = "tls-san")]
    pub tls_sans: Vec<String>,

    /// Bind only these listeners (comma-separated, e.g.
    /// `--listeners imap,smtp`). Absent (the default) binds every one.
    /// The JMAP listener is always bound whether named or not: it
    /// carries the test / admin control plane, OAuth, discovery and
    /// downloads. An unselected listener is neither bound nor written
    /// to the readiness file. The EWS co-mount on the Graph listener
    /// follows Graph, independent of `ews`. `--imaps-port` stays its
    /// own opt-in.
    #[arg(long, value_enum, value_delimiter = ',')]
    pub listeners: Option<Vec<Listener>>,

    /// Path to write the readiness sentinel once every listener is
    /// bound. One `<NAME> <port>` line per announced protocol, e.g.
    /// `JMAP 12345\nIMAP 23456\n...`; `reference/orchestration.md`
    /// lists which names appear.
    #[arg(long)]
    pub readiness_file: PathBuf,

    /// Where to write the PEM certificate the TLS listeners serve
    /// (an OUTPUT path; the cert is generated fresh per process). A
    /// client trusts it by adding this file as a root. Written before
    /// the readiness sentinel, so readiness implies it exists.
    /// Defaults to `tls-cert.pem` beside the readiness file.
    #[arg(long)]
    pub tls_cert_out: Option<PathBuf>,

    /// Path to the TOML fixture file.
    #[arg(long)]
    pub fixture: PathBuf,

    /// Optional log file path. Logs go to stderr if absent.
    #[arg(long)]
    pub log_file: Option<PathBuf>,

    /// Where to stream the request log as JSON Lines, one line per
    /// recorded request plus one per HTTP response status (see
    /// `reference/request-log.md`). Each line is written as it
    /// happens, so a killed mock still leaves the file. Defaults to
    /// `requests.jsonl` beside the readiness file, which is how a
    /// consumer harness that only passes `--readiness-file <run
    /// dir>/...` gets it into its per-run artefacts unasked.
    #[arg(long, conflicts_with = "no_request_log")]
    pub request_log_file: Option<PathBuf>,

    /// Do not write the request log to disk at all.
    #[arg(long)]
    pub no_request_log: bool,

    /// Opt-in IMAP UIDVALIDITY epoch, added to every mailbox's
    /// UIDVALIDITY: a decimal number, or `now` for the process start in
    /// unix seconds. A client that keeps its UID cache across restarts
    /// then sees every mailbox as a new incarnation when the epoch grows,
    /// and `POST /test/fixture/reset` moves it past every value the run
    /// reported. Absent (the default) keeps the deterministic numbering
    /// starting at 1. See `reference/orchestration.md`.
    #[arg(long, value_parser = parse_uidvalidity_epoch)]
    pub uidvalidity_epoch: Option<u32>,

    /// The instant relative authored timestamps (`start-2d3h`, in
    /// fixtures, Lua builders and change scripts) resolve against: an
    /// RFC 3339 date-time with offset, or `now`. Absent, it is the
    /// process start. Pass a fixed instant to keep a relative fixture's
    /// output reproducible across runs. See `reference/fixture-format.md`.
    #[arg(long, value_parser = parse_time_anchor)]
    pub time_anchor: Option<jiff::Timestamp>,
}

fn parse_time_anchor(s: &str) -> Result<jiff::Timestamp, String> {
    if s == "now" {
        return Ok(jiff::Timestamp::now());
    }
    crate::timeutil::parse_parts(s)?
        .instant()
        .ok_or_else(|| "expected an RFC 3339 date-time with offset, or `now`".to_string())
}

fn parse_uidvalidity_epoch(s: &str) -> Result<u32, String> {
    let n: u64 = if s == "now" {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| format!("system clock before 1970: {e}"))?
            .as_secs()
    } else {
        s.parse()
            .map_err(|_| format!("expected a number or `now`, got {s:?}"))?
    };
    u32::try_from(n)
        .ok()
        .filter(|&n| n <= crate::fixture::MAX_UIDVALIDITY_EPOCH)
        .ok_or_else(|| {
            format!(
                "epoch {n} is above {}",
                crate::fixture::MAX_UIDVALIDITY_EPOCH
            )
        })
}

/// A listener `--listeners` can select.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Listener {
    Jmap,
    Imap,
    Smtp,
    Graph,
    Gmail,
    Caldav,
    Carddav,
    People,
    Gcal,
    Ews,
}

impl Args {
    /// Whether `l` is bound: every listener without `--listeners`, else
    /// the named ones plus JMAP (always bound, see `--listeners`).
    pub fn binds(&self, l: Listener) -> bool {
        l == Listener::Jmap || self.listeners.as_ref().is_none_or(|v| v.contains(&l))
    }

    /// The request-log file to write, if any: the explicit
    /// `--request-log-file`, else `requests.jsonl` in the readiness
    /// file's directory; `None` under `--no-request-log`.
    pub fn request_log_path(&self) -> Option<PathBuf> {
        if self.no_request_log {
            return None;
        }
        if let Some(p) = &self.request_log_file {
            return Some(p.clone());
        }
        Some(self.readiness_dir().join(DEFAULT_REQUEST_LOG_FILE))
    }

    /// The TLS certificate file to write: the explicit
    /// `--tls-cert-out`, else `tls-cert.pem` in the readiness file's
    /// directory.
    pub fn tls_cert_path(&self) -> PathBuf {
        self.tls_cert_out
            .clone()
            .unwrap_or_else(|| self.readiness_dir().join(DEFAULT_TLS_CERT_FILE))
    }

    fn readiness_dir(&self) -> PathBuf {
        self.readiness_file
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
    }
}

/// File name of the default TLS certificate file, beside the readiness
/// file.
pub const DEFAULT_TLS_CERT_FILE: &str = "tls-cert.pem";

/// File name of the default on-disk request log, beside the readiness
/// file.
pub const DEFAULT_REQUEST_LOG_FILE: &str = "requests.jsonl";
