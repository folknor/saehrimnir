use std::path::PathBuf;

use clap::Parser;

/// Deterministic mock email-protocol server.
///
/// Loads a TOML or Lua fixture and binds the selected listeners on loopback.
/// The readiness file lists announced listeners as `<NAME> <port>`. Read
/// stderr for the dedicated EWS and optional HTTPS file ports. Port 0
/// selects an ephemeral port. See `docs/orchestration.md`.
#[derive(Debug, Parser)]
#[command(version)]
pub struct Args {
    /// Fixture to load: `.lua` runs the Lua loader, anything else is TOML.
    #[arg(long, value_name = "PATH", help_heading = "Required")]
    pub fixture: PathBuf,

    /// Readiness file, written once every listener is bound.
    ///
    /// One `<NAME> <port>` line per announced listener. Its directory is
    /// also the default home of the TLS cert and the request log.
    #[arg(long, value_name = "PATH", help_heading = "Required")]
    pub readiness_file: PathBuf,

    /// JMAP HTTP port; also serves the test / admin control plane, OAuth,
    /// discovery and downloads.
    #[arg(
        long = "jmap-port",
        alias = "port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub jmap_port: u16,

    /// IMAP port (plain, with STARTTLS).
    #[arg(
        long = "imap-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub imap_port: u16,

    /// SMTP submission port (STARTTLS by default, implicit TLS with smtp.implicit_tls).
    #[arg(
        long = "smtp-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub smtp_port: u16,

    /// Microsoft Graph port; also co-mounts EWS.
    #[arg(
        long = "graph-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub graph_port: u16,

    /// Gmail REST port; also co-mounts Google Drive uploads.
    #[arg(
        long = "gmail-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub gmail_port: u16,

    /// Google Calendar v3 port.
    #[arg(
        long = "gcal-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub gcal_port: u16,

    /// Google People API port.
    #[arg(
        long = "people-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub people_port: u16,

    /// CalDAV port.
    #[arg(
        long = "caldav-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub caldav_port: u16,

    /// CardDAV port.
    #[arg(
        long = "carddav-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub carddav_port: u16,

    /// EWS SOAP + Autodiscover port. Not written to the readiness file.
    ///
    /// Read the assigned port on stderr or use the Graph listener,
    /// which also serves EWS.
    #[arg(
        long = "ews-port",
        value_name = "PORT",
        default_value_t = 0,
        help_heading = "Ports"
    )]
    pub ews_port: u16,

    /// Also bind an implicit-TLS IMAP listener (announced as `IMAPS`).
    #[arg(long = "imaps-port", value_name = "PORT", help_heading = "Ports")]
    pub imaps_port: Option<u16>,

    /// Also serve the fixture downloads over HTTPS. Not written to the
    /// readiness file; `0` reports the port on stderr only.
    #[arg(long = "files-tls-port", value_name = "PORT", help_heading = "Ports")]
    pub files_tls_port: Option<u16>,

    /// Bind only these listeners (comma-separated). Default: all.
    ///
    /// JMAP is always bound. An unselected listener is neither bound nor
    /// announced. The EWS co-mount follows `graph`, not `ews`;
    /// `--imaps-port` and `--files-tls-port` stay their own opt-ins.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        value_name = "NAME,...",
        help_heading = "Ports"
    )]
    pub listeners: Option<Vec<Listener>>,

    /// Where to write the per-process TLS certificate (PEM) for clients
    /// to trust. Default: `tls-cert.pem` beside the readiness file.
    #[arg(long, value_name = "PATH", help_heading = "Output")]
    pub tls_cert_out: Option<PathBuf>,

    /// Extra subject alt name on the TLS certificate (repeatable).
    ///
    /// Added to `localhost`, `saehrimnir.test` and `127.0.0.1`, for a
    /// client that pins a real host name and is pointed at the mock by a
    /// resolve override.
    #[arg(long = "tls-san", value_name = "NAME", help_heading = "Output")]
    pub tls_sans: Vec<String>,

    /// Stream the request log here as JSON Lines. Default:
    /// `requests.jsonl` beside the readiness file.
    ///
    /// One line per recorded request plus one per HTTP response status,
    /// written as it happens (see `docs/request-log.md`). Truncated at
    /// startup. Use a separate file from the fixture and other outputs.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "no_request_log",
        help_heading = "Output"
    )]
    pub request_log_file: Option<PathBuf>,

    /// Do not write the request log to disk.
    #[arg(long, help_heading = "Output")]
    pub no_request_log: bool,

    /// Write every logged SMTP submission here as `<n>.eml` + `<n>.json`.
    /// Default: `smtp/` beside the readiness file.
    ///
    /// Spool files left by an earlier run are removed at startup; other
    /// files in the directory are left alone. See
    /// `docs/protocols/smtp.md` § "Submission spool".
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "no_smtp_spool",
        help_heading = "Output"
    )]
    pub smtp_spool_dir: Option<PathBuf>,

    /// Do not write SMTP submissions to disk.
    #[arg(long, help_heading = "Output")]
    pub no_smtp_spool: bool,

    /// Offset every IMAP UIDVALIDITY by N (a number, or `now` for unix
    /// time). Default: none, numbering starts at 1.
    ///
    /// A client caching UIDs across restarts then sees a new incarnation
    /// when the epoch grows; `POST /test/fixture/reset` moves it past
    /// every value the run reported.
    #[arg(long, value_name = "N|now", value_parser = parse_uidvalidity_epoch, help_heading = "Determinism")]
    pub uidvalidity_epoch: Option<u32>,

    /// Instant that relative fixture timestamps (`start-2d3h`) resolve
    /// against: RFC 3339 with offset, or `now`. Default: process start.
    ///
    /// Pass a fixed instant to keep a relative fixture reproducible.
    #[arg(long, value_name = "TIME|now", value_parser = parse_time_anchor, help_heading = "Determinism")]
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

    /// The SMTP spool directory, if any: the explicit
    /// `--smtp-spool-dir`, else `smtp/` in the readiness file's
    /// directory; `None` under `--no-smtp-spool`.
    pub fn smtp_spool_path(&self) -> Option<PathBuf> {
        if self.no_smtp_spool {
            return None;
        }
        Some(
            self.smtp_spool_dir
                .clone()
                .unwrap_or_else(|| self.readiness_dir().join(DEFAULT_SMTP_SPOOL_DIR)),
        )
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

/// Directory name of the default SMTP submission spool, beside the
/// readiness file.
pub const DEFAULT_SMTP_SPOOL_DIR: &str = "smtp";
