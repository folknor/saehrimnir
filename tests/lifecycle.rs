#![allow(clippy::unwrap_used)]

//! End-to-end lifecycle test: spawn the actual binary, wait for the
//! sentinel, exercise a real network request, send SIGTERM, verify
//! a clean exit. Closes the gap that `scripts/smoke.sh` covers
//! manually but nothing in `cargo test` does.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Drop guard that kill -KILLs the child if the test panics before
/// reaching its own SIGTERM. Without this a failing test leaks a
/// listening saehrimnir.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child still owned").id()
    }

    fn into_inner(mut self) -> Child {
        self.child.take().expect("child still owned")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_saehrimnir"))
}

fn scratch_root() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
}

fn unique_scratch_dir(name: &str) -> PathBuf {
    let dir = scratch_root().join(format!("lifecycle-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn fixture_dir() -> PathBuf {
    // Resolve fixtures against the runtime working directory (the crate
    // root under both `cargo test` and `brokkr`) rather than the
    // compile-time CARGO_MANIFEST_DIR. brokkr builds this nested
    // workspace with a manifest dir anchored under its own install path,
    // so the baked CARGO_MANIFEST_DIR points at a path that does not
    // exist and the spawned binary cannot find the fixture.
    std::env::current_dir().expect("cwd").join("fixtures")
}

fn fixture_path() -> PathBuf {
    fixture_dir().join("jmap-small.toml")
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    path.exists()
}

fn parse_jmap_port(sentinel: &str) -> u16 {
    for line in sentinel.lines() {
        if let Some(rest) = line.strip_prefix("JMAP ") {
            return rest.trim().parse().expect("JMAP port parse");
        }
    }
    panic!("no JMAP line in sentinel:\n{sentinel}");
}

fn send_sigterm(pid: u32) {
    // SAFETY: SIGTERM to a pid we own. Returns -1 on error which we
    // tolerate; the Drop guard will clean up if the kill failed.
    let pid = libc::pid_t::try_from(pid).expect("pid fits in pid_t");
    unsafe { libc::kill(pid, libc::SIGTERM) };
}

fn wait_with_timeout(
    mut child: Child,
    timeout: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(status),
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::other("child did not exit within timeout"));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

#[test]
fn binary_boots_writes_sentinel_serves_jmap_and_exits_on_sigterm() {
    let scratch = unique_scratch_dir("happy");
    let ready = scratch.join("ready");

    let child = Command::new(binary())
        .args(["--readiness-file"])
        .arg(&ready)
        .args(["--fixture"])
        .arg(fixture_path())
        .args([
            "--jmap-port",
            "0",
            "--imap-port",
            "0",
            "--smtp-port",
            "0",
            "--graph-port",
            "0",
            "--gmail-port",
            "0",
        ])
        .spawn()
        .expect("spawn saehrimnir");
    let guard = ChildGuard::new(child);

    // Sentinel must appear within a reasonable budget. 5s is generous;
    // typical local boot is under 100ms.
    assert!(
        wait_for_file(&ready, Duration::from_secs(5)),
        "sentinel did not appear",
    );

    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let jmap_port = parse_jmap_port(&body);
    // All five protocol lines should be present, in order.
    let lines: Vec<&str> = body.lines().collect();
    assert!(
        lines[0].starts_with("JMAP "),
        "wrong line 0: {:?}",
        lines[0]
    );
    assert!(
        lines[1].starts_with("IMAP "),
        "wrong line 1: {:?}",
        lines[1]
    );
    assert!(
        lines[2].starts_with("SMTP "),
        "wrong line 2: {:?}",
        lines[2]
    );
    assert!(
        lines[3].starts_with("GRAPH "),
        "wrong line 3: {:?}",
        lines[3]
    );
    assert!(
        lines[4].starts_with("GMAIL "),
        "wrong line 4: {:?}",
        lines[4]
    );

    // Hit a real network endpoint to confirm the JMAP listener is
    // actually accepting connections (sentinel only proves bind, not
    // serve).
    let url = format!("http://127.0.0.1:{jmap_port}/jmap/session");
    let resp = reqwest::blocking::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .expect("GET /jmap/session");
    assert!(resp.status().is_success(), "status: {}", resp.status());
    let json: serde_json::Value = resp.json().expect("decode JSON");
    let caps = json["capabilities"].as_object().expect("capabilities");
    assert!(caps.contains_key("urn:ietf:params:jmap:core"));
    assert!(caps.contains_key("urn:ietf:params:jmap:mail"));

    // SIGTERM and verify a clean exit within saehrimnir's documented
    // 1s shutdown budget plus a small slack for process teardown.
    let pid = guard.pid();
    send_sigterm(pid);
    let child = guard.into_inner();
    let status = wait_with_timeout(child, Duration::from_secs(3)).expect("wait child");
    assert!(status.success(), "non-zero exit: {status:?}");

    // Cleanup: the scratch dir is under target/tmp so we leave it for
    // post-mortem if the test failed - cargo cleans up target/ on
    // `cargo clean`. The next test invocation gets a fresh dir
    // because unique_scratch_dir starts with rm -rf.
    let _ = std::fs::remove_dir_all(&scratch);
}

fn parse_port(sentinel: &str, name: &str) -> u16 {
    let prefix = format!("{name} ");
    sentinel
        .lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("no {name} line in sentinel:\n{sentinel}"))
        .trim()
        .parse()
        .expect("port parse")
}

fn spawn_with(ready: &Path, extra: &[&std::ffi::OsStr]) -> ChildGuard {
    let child = Command::new(binary())
        .arg("--readiness-file")
        .arg(ready)
        .arg("--fixture")
        .arg(fixture_path())
        .args(extra)
        .spawn()
        .expect("spawn saehrimnir");
    let guard = ChildGuard::new(child);
    assert!(
        wait_for_file(ready, Duration::from_secs(5)),
        "sentinel did not appear",
    );
    guard
}

fn jsonl(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line is JSON"))
        .collect()
}

/// The request log streams to `requests.jsonl` beside the readiness
/// file by default - inside a consumer's per-run artefact dir with no
/// consumer change - and survives a SIGKILL, because every line is
/// written as it happens. A Graph catchall 404 shows up as a
/// `response` line carrying protocol, method, path and status.
#[test]
fn request_log_streams_beside_the_sentinel_and_survives_sigkill() {
    let scratch = unique_scratch_dir("reqlog");
    let ready = scratch.join("mock-ready");
    let guard = spawn_with(&ready, &[]);
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let graph_port = parse_port(&body, "GRAPH");

    let client = reqwest::blocking::Client::new();
    let resp = client
        .get(format!(
            "http://127.0.0.1:{graph_port}/v1.0/me/notARealResource?$top=5"
        ))
        .timeout(Duration::from_secs(5))
        .send()
        .expect("GET unknown graph path");
    assert_eq!(resp.status().as_u16(), 404);
    let resp = client
        .get(format!("http://127.0.0.1:{graph_port}/v1.0/me/mailFolders"))
        .timeout(Duration::from_secs(5))
        .send()
        .expect("GET mailFolders");
    assert!(resp.status().is_success());

    // No graceful shutdown: the file must already hold the lines.
    drop(guard);

    let lines = jsonl(&scratch.join("requests.jsonl"));
    let miss = lines
        .iter()
        .find(|l| l["kind"] == "response" && l["path"] == "/v1.0/me/notARealResource")
        .unwrap_or_else(|| panic!("no 404 response line: {lines:?}"));
    assert_eq!(miss["protocol"], "graph");
    assert_eq!(miss["method"], "GET");
    assert_eq!(miss["status"], 404);
    assert_eq!(miss["query"], "$top=5");
    assert!(miss["connection_id"].is_u64(), "{miss}");
    assert!(
        lines.iter().any(|l| l["kind"] == "request"
            && l["protocol"] == "graph"
            && l["command"] == "GET /v1.0/me/notARealResource"),
        "no request line: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l["kind"] == "response"
            && l["path"] == "/v1.0/me/mailFolders"
            && l["status"] == 200),
        "{lines:?}"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The TLS certificate is on disk beside the sentinel by the time the
/// sentinel appears, and the `IMAPS` line is written only when
/// `--imaps-port` asked for the listener (a harness reader that does
/// not know the name must never see it unasked).
#[test]
fn tls_cert_beside_the_sentinel_and_imaps_line_is_opt_in() {
    let scratch = unique_scratch_dir("tls-default");
    let ready = scratch.join("ready");
    let guard = spawn_with(&ready, &[]);
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    assert!(!body.contains("IMAPS"), "{body}");
    let pem = std::fs::read_to_string(scratch.join("tls-cert.pem")).expect("cert file");
    assert!(pem.starts_with("-----BEGIN CERTIFICATE-----"), "{pem}");
    drop(guard);
    let _ = std::fs::remove_dir_all(&scratch);

    let scratch = unique_scratch_dir("tls-imaps");
    let ready = scratch.join("ready");
    let cert = scratch.join("elsewhere.pem");
    let guard = spawn_with(
        &ready,
        &[
            std::ffi::OsStr::new("--imaps-port"),
            std::ffi::OsStr::new("0"),
            std::ffi::OsStr::new("--tls-cert-out"),
            cert.as_os_str(),
        ],
    );
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let imaps = parse_port(&body, "IMAPS");
    assert_ne!(imaps, parse_port(&body, "IMAP"));
    assert!(cert.exists());
    assert!(!scratch.join("tls-cert.pem").exists());
    drop(guard);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Without `--listeners` every announced listener is written, in
/// order; with it only the named ones are, JMAP always first (it is
/// bound whether named or not), and the IMAP / SMTP sockets serve.
#[test]
fn listeners_flag_binds_only_the_named_listeners() {
    let scratch = unique_scratch_dir("listeners-default");
    let ready = scratch.join("ready");
    let guard = spawn_with(&ready, &[]);
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let names: Vec<&str> = body.lines().filter_map(|l| l.split(' ').next()).collect();
    assert_eq!(
        names,
        [
            "JMAP", "IMAP", "SMTP", "GRAPH", "GMAIL", "CALDAV", "CARDDAV", "PEOPLE", "GCAL"
        ],
    );
    drop(guard);
    let _ = std::fs::remove_dir_all(&scratch);

    let scratch = unique_scratch_dir("listeners-some");
    let ready = scratch.join("ready");
    let guard = spawn_with(
        &ready,
        &[
            std::ffi::OsStr::new("--listeners"),
            std::ffi::OsStr::new("smtp,imap"),
        ],
    );
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let names: Vec<&str> = body.lines().filter_map(|l| l.split(' ').next()).collect();
    assert_eq!(names, ["JMAP", "IMAP", "SMTP"]);
    for name in ["IMAP", "SMTP"] {
        let port = parse_port(&body, name);
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 64];
        let n = std::io::Read::read(&mut s, &mut buf).expect("greeting");
        assert!(n > 0, "{name} sent no greeting");
    }
    drop(guard);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The SMTP spool, through the real binary: it claims `smtp/` beside
/// the sentinel before readiness (an earlier run's spool files gone,
/// foreign files kept, the `SPOOL` status line already in the request
/// log), and a submission's pair is on disk once its `250` arrives -
/// checked on the still-open connection, before `QUIT` is sent.
#[test]
fn smtp_spool_is_claimed_before_readiness_and_published_before_the_reply() {
    use std::io::{Read, Write};
    let scratch = unique_scratch_dir("spool");
    let spool = scratch.join("smtp");
    std::fs::create_dir_all(&spool).unwrap();
    std::fs::write(spool.join("0001.eml"), b"stale").unwrap();
    std::fs::write(spool.join("0001.json"), b"stale").unwrap();
    std::fs::write(spool.join("notes.txt"), b"keep").unwrap();
    let ready = scratch.join("ready");
    let guard = spawn_with(&ready, &[]);
    // At readiness: the stale pair is gone and the status is logged.
    assert!(!spool.join("0001.eml").exists());
    assert!(!spool.join("0001.json").exists());
    assert!(spool.join("notes.txt").exists());
    assert!(
        jsonl(&scratch.join("requests.jsonl"))
            .iter()
            .any(|l| l["command"] == "SPOOL" && l["detail"]["dir"].is_string()),
    );

    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let port = parse_port(&body, "SMTP");
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(
        b"EHLO me\r\nMAIL FROM:<a@b>\r\nRCPT TO:<c@d>\r\nDATA\r\n\
          Subject: spooled\r\n\r\nbody\r\n.\r\n",
    )
    .unwrap();
    let mut seen = Vec::new();
    let mut buf = [0u8; 512];
    while !String::from_utf8_lossy(&seen).contains("250 OK queued") {
        let n = s.read(&mut buf).expect("read reply");
        assert!(n > 0, "closed early: {}", String::from_utf8_lossy(&seen));
        seen.extend_from_slice(&buf[..n]);
    }
    // The reply is in; the connection is still open. The pair is there.
    assert_eq!(
        std::fs::read(spool.join("0001.eml")).unwrap(),
        b"Subject: spooled\r\n\r\nbody\r\n"
    );
    assert!(spool.join("0001.json").exists());
    s.write_all(b"QUIT\r\n").unwrap();
    drop(guard);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Every other output that would land on a spool-owned name in the
/// spool directory is refused at startup, before anything is written:
/// the readiness file, the TLS cert, and the request log, including one
/// reached through a symlink whose target does not exist yet.
#[test]
fn outputs_on_spool_names_are_refused_at_startup() {
    let scratch = unique_scratch_dir("spool-collide");
    let spool = scratch.join("out");
    std::fs::create_dir_all(&spool).unwrap();
    std::os::unix::fs::symlink(spool.join("0007.json"), spool.join("requests.jsonl")).unwrap();
    // A spool-named entry that is a link to a foreign name: the entry is
    // what cleanup deletes and an atomic rename replaces.
    std::os::unix::fs::symlink(scratch.join("foreign"), spool.join("0003.eml")).unwrap();
    let cases: [(PathBuf, Vec<std::ffi::OsString>); 4] = [
        (spool.join("0001.eml"), vec![]),
        (spool.join("0003.eml"), vec![]),
        (
            scratch.join("ready"),
            vec!["--tls-cert-out".into(), spool.join("0002.json").into()],
        ),
        (
            scratch.join("ready"),
            vec![
                "--request-log-file".into(),
                spool.join("requests.jsonl").into(),
            ],
        ),
    ];
    for (ready, extra) in cases {
        let child = Command::new(binary())
            .arg("--readiness-file")
            .arg(&ready)
            .arg("--fixture")
            .arg(fixture_path())
            .arg("--smtp-spool-dir")
            .arg(&spool)
            .args(&extra)
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn saehrimnir");
        let status = wait_with_timeout(child, Duration::from_secs(10)).expect("exits");
        assert!(!status.success(), "{ready:?} {extra:?} must be refused");
        assert!(!ready.is_file(), "{ready:?} {extra:?}: no readiness");
    }
    assert!(!spool.join("0002.json").exists(), "no cert written");
    assert!(!spool.join("0007.json").exists(), "no log through the link");

    // A spool dir that does not exist yet, named relatively, against a
    // readiness file spelled absolutely inside it.
    let fresh = scratch.join("fresh");
    let cwd = std::env::current_dir().unwrap();
    if let Ok(rel) = fresh.strip_prefix(&cwd) {
        let ready = fresh.join("0001.eml");
        let child = Command::new(binary())
            .arg("--readiness-file")
            .arg(&ready)
            .arg("--fixture")
            .arg(fixture_path())
            .arg("--smtp-spool-dir")
            .arg(rel)
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn saehrimnir");
        let status = wait_with_timeout(child, Duration::from_secs(10)).expect("exits");
        assert!(
            !status.success(),
            "relative absent spool dir must be refused"
        );
        assert!(!ready.exists());
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn request_log_collisions_fail_before_publication() {
    let scratch = unique_scratch_dir("log-collisions");
    let ready = scratch.join("ready");
    let cert = scratch.join("tls-cert.pem");
    let fixture = scratch.join("source.toml");
    let original = std::fs::read(fixture_path()).unwrap();
    std::fs::write(&fixture, &original).unwrap();
    let alias = scratch.join("alias");
    std::os::unix::fs::symlink("tls-cert.pem", &alias).unwrap();
    let hard = scratch.join("hard");
    std::fs::hard_link(&fixture, &hard).unwrap();

    for log in [
        ready.clone(),
        cert.clone(),
        fixture.clone(),
        alias,
        hard,
        scratch.join(".ready.tmp"),
        scratch.join(".tls-cert.pem.tmp"),
    ] {
        let child = Command::new(binary())
            .args(["--listeners", "jmap", "--fixture"])
            .arg(&fixture)
            .arg("--readiness-file")
            .arg(&ready)
            .arg("--request-log-file")
            .arg(&log)
            .spawn()
            .unwrap();
        let status = wait_with_timeout(child, Duration::from_secs(5)).expect("exits");
        assert!(!status.success(), "{log:?} must be refused");
        assert!(!ready.exists() && !cert.exists());
        assert_eq!(std::fs::read(&fixture).unwrap(), original);
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// `--request-log-file` overrides the default location;
/// `--no-request-log` writes nothing.
#[test]
fn request_log_file_flag_and_opt_out() {
    let scratch = unique_scratch_dir("reqlog-flags");
    let ready = scratch.join("ready");
    let custom = scratch.join("custom.jsonl");
    let guard = spawn_with(
        &ready,
        &[
            std::ffi::OsStr::new("--request-log-file"),
            custom.as_os_str(),
        ],
    );
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let jmap_port = parse_port(&body, "JMAP");
    let resp = reqwest::blocking::Client::new()
        .get(format!("http://127.0.0.1:{jmap_port}/jmap/session"))
        .timeout(Duration::from_secs(5))
        .send()
        .expect("GET /jmap/session");
    assert!(resp.status().is_success());
    drop(guard);
    assert!(
        jsonl(&custom)
            .iter()
            .any(|l| l["protocol"] == "jmap" && l["path"] == "/jmap/session" && l["status"] == 200)
    );
    assert!(!scratch.join("requests.jsonl").exists());

    let _ = std::fs::remove_file(&ready);
    let guard = spawn_with(&ready, &[std::ffi::OsStr::new("--no-request-log")]);
    drop(guard);
    assert!(!scratch.join("requests.jsonl").exists());
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn binary_serves_lua_fixture_identically() {
    // Sanity: the same lifecycle works against the Lua fixture, not
    // just the TOML one. Catches regressions where the Lua loader
    // path breaks the boot sequence.
    let scratch = unique_scratch_dir("lua");
    let ready = scratch.join("ready");
    let lua_fixture = fixture_dir().join("jmap-small.lua");

    let child = Command::new(binary())
        .args(["--readiness-file"])
        .arg(&ready)
        .args(["--fixture"])
        .arg(&lua_fixture)
        .args([
            "--jmap-port",
            "0",
            "--imap-port",
            "0",
            "--smtp-port",
            "0",
            "--graph-port",
            "0",
            "--gmail-port",
            "0",
        ])
        .spawn()
        .expect("spawn saehrimnir");
    let guard = ChildGuard::new(child);

    assert!(
        wait_for_file(&ready, Duration::from_secs(5)),
        "sentinel did not appear",
    );
    let body = std::fs::read_to_string(&ready).expect("read sentinel");
    let jmap_port = parse_jmap_port(&body);

    let url = format!("http://127.0.0.1:{jmap_port}/jmap/session");
    let resp = reqwest::blocking::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .expect("GET /jmap/session");
    assert!(resp.status().is_success());

    let identity: serde_json::Value = reqwest::blocking::Client::new()
        .get(format!(
            "http://127.0.0.1:{jmap_port}/test/fixture/identity"
        ))
        .timeout(Duration::from_secs(5))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(identity["path"], lua_fixture.to_str().unwrap());

    send_sigterm(guard.pid());
    let child = guard.into_inner();
    let status = wait_with_timeout(child, Duration::from_secs(3)).expect("wait child");
    assert!(status.success(), "non-zero exit: {status:?}");

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn startup_protects_fixture_inputs_before_writing_outputs_or_cleaning_the_spool() {
    let scratch = unique_scratch_dir("fixture-inputs");
    let ready = scratch.join("ready");
    let cert = scratch.join("tls-cert.pem");
    let spool = scratch.join("spool");
    std::fs::create_dir(&spool).unwrap();
    let bytes = b"Subject: fixture input\r\n\r\nbody";
    for file in ["body.eml", "attachment", "download", "spool/0001.eml"] {
        std::fs::write(scratch.join(file), bytes).unwrap();
    }
    std::fs::hard_link(scratch.join("attachment"), scratch.join("hard")).unwrap();
    std::os::unix::fs::symlink("download", scratch.join("link")).unwrap();

    let toml = scratch.join("fixture.toml");
    std::fs::write(
        &toml,
        r#"
        name = "files"
        [[account]]
        id = "a"
        name = "a@example.org"
        [[mailbox]]
        id = "mb"
        name = "Inbox"
        [[email]]
        id = "parsed"
        mailbox_ids = ["mb"]
        received_at = "2026-01-15T10:00:00Z"
        body_path = "body.eml"
        [[change]]
        id = "later"
        [[change.email_create]]
        id = "later"
        mailbox_ids = ["mb"]
        received_at = "2026-01-15T10:00:00Z"
        body_text = "text"
        [[change.email_create.attachment]]
        blob_id = "file"
        name = "sample"
        content_type = "text/plain"
        data_path = "attachment"
        [[download]]
        id = "file"
        data_path = "download"
        [[download]]
        id = "same-input"
        data_path = "link"
    "#,
    )
    .unwrap();
    let lua = scratch.join("fixture.lua");
    std::fs::write(
        &lua,
        r#"
        fixture { name = "files" }
        account { id = "a", name = "a@example.org" }
        mailbox { id = "mb", name = "Inbox" }
        change { id = "later", email_create = {{
            id = "parsed", mailbox_ids = {"mb"}, received_at = "2026-01-15T10:00:00Z",
            body_path = "spool/0001.eml"
        }} }
    "#,
    )
    .unwrap();
    for fixture in [&toml, &lua] {
        saehrimnir::fixture::load(fixture).expect("valid fixture");
    }
    for (fixture, log) in [
        (&toml, "body.eml"),
        (&toml, "hard"),
        (&toml, "download"),
        (&lua, "requests.jsonl"),
    ] {
        let child = Command::new(binary())
            .arg("--fixture")
            .arg(fixture)
            .arg("--readiness-file")
            .arg(&ready)
            .arg("--smtp-spool-dir")
            .arg(&spool)
            .arg("--request-log-file")
            .arg(scratch.join(log))
            .spawn()
            .unwrap();
        let status = wait_with_timeout(child, Duration::from_secs(5)).expect("exits");
        assert!(!status.success(), "{fixture:?} {log}");
        assert!(!ready.exists() && !cert.exists());
        assert_eq!(std::fs::read(spool.join("0001.eml")).unwrap(), bytes);
        if fixture == &toml {
            assert_eq!(std::fs::read(scratch.join(log)).unwrap(), bytes);
        }
    }
    // The downloads use two names for the same input.
    let guard = ChildGuard::new(
        Command::new(binary())
            .args(["--listeners", "jmap", "--fixture"])
            .arg(&toml)
            .arg("--readiness-file")
            .arg(&ready)
            .spawn()
            .unwrap(),
    );
    assert!(wait_for_file(&ready, Duration::from_secs(5)));
    drop(guard);
    let _ = std::fs::remove_dir_all(&scratch);
}
