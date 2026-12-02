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
    /// ephemeral port; the chosen port lands in the readiness file
    /// under `EWS <port>`. Mounts the SOAP Autodiscover endpoint
    /// (`/autodiscover/autodiscover.svc`) and the EWS operation
    /// endpoint (`/EWS/Exchange.asmx`: FindFolder / FindItem / GetItem
    /// over public folders + Subscribe / GetStreamingEvents /
    /// Unsubscribe streaming notifications).
    #[arg(long = "ews-port", default_value_t = 0)]
    pub ews_port: u16,

    /// Path to write the readiness sentinel once every listener is
    /// bound. One line per protocol, e.g.:
    /// `JMAP 12345\nIMAP 23456\nSMTP 34567\nGRAPH 45678\nGMAIL 56789\n`.
    #[arg(long)]
    pub readiness_file: PathBuf,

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
}

impl Args {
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
        let dir = self
            .readiness_file
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
        Some(dir.join(DEFAULT_REQUEST_LOG_FILE))
    }
}

/// File name of the default on-disk request log, beside the readiness
/// file.
pub const DEFAULT_REQUEST_LOG_FILE: &str = "requests.jsonl";
