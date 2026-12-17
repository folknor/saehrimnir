#![allow(clippy::unwrap_used)]

//! The on-disk SMTP submission spool (`src/smtp_spool.rs`): every logged
//! submission published as `<n>.eml` + `<n>.json` before its reply, the
//! DATA payload kept octet for octet, one terminal `SUBMISSION`
//! request-log row per attempt, numbering that survives a clear, and the
//! startup claim of the directory. Contract in
//! `reference/ratatoskr-smtp-surface.md` § "Submission spool".

use std::path::{Path, PathBuf};
use std::sync::Arc;

use saehrimnir::request_log::RequestLog;
use saehrimnir::smtp::{self, SubmissionLog};
use saehrimnir::smtp_spool::Spool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A fresh, claimed spool directory under cargo's per-target temp dir.
fn spool_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("smtp-spool")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn fixture() -> saehrimnir::shared::FixtureHandle {
    saehrimnir::shared::handle(
        saehrimnir::fixture::load(Path::new("fixtures/jmap-small.toml")).unwrap(),
    )
}

/// Drive one connection; returns what the client read.
async fn run(log: &SubmissionLog, req: &RequestLog, lua: Option<&str>, script: &[u8]) -> String {
    let dispatcher = lua.map(|src| {
        Arc::new(
            saehrimnir::lua::load_source_with_dispatcher(src, "@cb")
                .unwrap()
                .1,
        )
    });
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (log, req) = (log.clone(), req.clone());
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        smtp::serve_connection(
            server,
            log,
            dispatcher,
            fixture(),
            saehrimnir::oauth::TokenStore::default(),
            None,
            req,
            saehrimnir::latency::LatencyKnob::default(),
            saehrimnir::push::PushHub::new(),
            &mut rx,
        )
        .await
    });
    client.write_all(script).await.unwrap();
    client.shutdown().await.unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).await.unwrap();
    task.await.unwrap().unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

fn submit(body: &[u8]) -> Vec<u8> {
    let mut s = b"EHLO me\r\nMAIL FROM:<a@b>\r\nRCPT TO:<c@d>\r\nDATA\r\n".to_vec();
    s.extend_from_slice(body);
    s.extend_from_slice(b".\r\nQUIT\r\n");
    s
}

fn rows(req: &RequestLog, command: &str) -> Vec<serde_json::Value> {
    req.snapshot()
        .into_iter()
        .filter(|e| e.protocol == "smtp" && e.command == command)
        .map(|e| e.detail)
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use graviola::hashing::{Hash, Sha256};
    <Sha256 as Hash>::hash(bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Contents of the pair; the before-the-reply ordering is pinned over a
/// still-open connection in `tests/lifecycle.rs`.
#[tokio::test]
async fn accepted_submission_is_published_byte_for_byte() {
    let dir = spool_dir("bytes");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    let req = RequestLog::new();
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
    let b64 = "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciLz4=";
    // A dot-stuffed line, a bare-LF line, a non-UTF-8 octet and an
    // attachment, all of which the old line reader altered or refused.
    let mut body = Vec::new();
    body.extend_from_slice(
        b"From: a@b\r\nTo: c@d\r\nReply-To: r@s\r\nSubject: spool\r\n\
          Message-ID: <spool-1@test>\r\nMIME-Version: 1.0\r\n\
          Content-Type: multipart/mixed; boundary=XX\r\n\r\n\
          --XX\r\nContent-Type: text/plain; charset=latin1\r\n\r\n\
          ..leading dot\r\nbare lf\nlatin1 \xe6\r\n\
          --XX\r\nContent-Type: image/svg+xml\r\n\
          Content-Disposition: attachment; filename=pic.svg\r\n\
          Content-Transfer-Encoding: base64\r\n\r\n",
    );
    body.extend_from_slice(b64.as_bytes());
    body.extend_from_slice(b"\r\n--XX--\r\n");
    let out = run(&log, &req, None, &submit(&body)).await;
    assert!(out.contains("250 OK queued"), "{out}");

    let mut expected = body.clone();
    // Exactly one leading dot is removed; everything else is verbatim.
    let pos = expected.windows(3).position(|w| w == b"..l").unwrap();
    expected.remove(pos);
    let eml = std::fs::read(dir.join("0001.eml")).unwrap();
    assert_eq!(eml, expected);
    assert_eq!(
        log.snapshot()[0].data,
        expected,
        "log and spool share the bytes"
    );

    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("0001.json")).unwrap()).unwrap();
    assert_eq!(json["seq"], 1);
    assert_eq!(json["from"], "a@b", "the bare mailbox, no angle brackets");
    assert_eq!(json["recipients"][0], "c@d");
    assert_eq!(json["raw_size"], expected.len());
    let att = &json["parsed"]["attachments"][0];
    assert_eq!(att["filename"], "pic.svg");
    assert_eq!(att["size"], svg.len());
    assert_eq!(att["sha256"], sha256_hex(svg));
    assert!(
        json["parsed"]["headers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["name"] == "Reply-To" && h["value"] == "r@s")
    );

    let data_end = rows(&req, "DATA_END");
    let terminal = rows(&req, "SUBMISSION");
    assert_eq!(data_end[0]["attempt"], 1);
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0]["attempt"], 1);
    assert_eq!(terminal[0]["outcome"], "accepted");
    assert_eq!(terminal[0]["seq"], 1);
    assert_eq!(terminal[0]["file"], "0001");
}

#[tokio::test]
async fn refused_and_unrecorded_attempts_write_nothing_but_their_terminal_row() {
    let dir = spool_dir("refused");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    let req = RequestLog::new();
    let refuse = r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        on("smtp", "DATA_END", function(req) return { status = "554", message = "no" } end)
    "#;
    let drop = r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        on("smtp", "DATA_END", function(req) return { action = "drop", record = false } end)
    "#;
    let recorded = r#"
        fixture({ name = "cb" })
        account({ id = "a", name = "a@b" })
        on("smtp", "DATA_END", function(req) return { action = "drop", record = true } end)
    "#;
    run(
        &log,
        &req,
        Some(refuse),
        &submit(b"Subject: x\r\n\r\nx\r\n"),
    )
    .await;
    run(&log, &req, Some(drop), &submit(b"Subject: x\r\n\r\nx\r\n")).await;
    assert!(
        std::fs::read_dir(&dir).unwrap().next().is_none(),
        "nothing published"
    );
    run(
        &log,
        &req,
        Some(recorded),
        &submit(b"Subject: x\r\n\r\nx\r\n"),
    )
    .await;

    let terminal = rows(&req, "SUBMISSION");
    let outcomes: Vec<_> = terminal
        .iter()
        .map(|r| (r["attempt"].clone(), r["outcome"].clone()))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            (1.into(), "refused".into()),
            (2.into(), "dropped".into()),
            (3.into(), "accepted".into()),
        ]
    );
    assert_eq!(terminal[0]["code"], 554);
    // The recorded drop is the first ACCEPTED submission: seq 1, not 3.
    assert_eq!(terminal[2]["seq"], 1);
    assert!(dir.join("0001.eml").exists());
}

#[tokio::test]
async fn numbering_survives_a_clear() {
    let dir = spool_dir("clear");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    let req = RequestLog::new();
    run(&log, &req, None, &submit(b"Subject: one\r\n\r\n1\r\n")).await;
    log.clear();
    run(&log, &req, None, &submit(b"Subject: two\r\n\r\n2\r\n")).await;
    assert_eq!(log.snapshot()[0].seq, 2);
    assert!(dir.join("0001.eml").exists(), "a clear leaves the files");
    let two = std::fs::read(dir.join("0002.eml")).unwrap();
    assert!(two.starts_with(b"Subject: two"));
}

#[tokio::test]
async fn eof_before_the_terminator_is_no_submission() {
    let dir = spool_dir("eof");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    let req = RequestLog::new();
    let out = run(
        &log,
        &req,
        None,
        b"EHLO me\r\nMAIL FROM:<a@b>\r\nRCPT TO:<c@d>\r\nDATA\r\nSubject: cut\r\n\r\nhalf",
    )
    .await;
    assert!(!out.contains("250 OK queued"), "{out}");
    assert!(log.snapshot().is_empty());
    assert!(rows(&req, "DATA_END").is_empty());
    assert!(rows(&req, "SUBMISSION").is_empty());
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
}

#[tokio::test]
async fn a_spool_write_failure_is_reported_and_does_not_change_the_reply() {
    let dir = spool_dir("gone");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
    let req = RequestLog::new();
    let out = run(&log, &req, None, &submit(b"Subject: x\r\n\r\nx\r\n")).await;
    assert!(out.contains("250 OK queued"), "{out}");
    let terminal = rows(&req, "SUBMISSION");
    assert_eq!(terminal[0]["outcome"], "accepted");
    assert!(terminal[0]["spool_error"].is_string(), "{terminal:?}");
    assert!(terminal[0].get("file").is_none());
}

/// The reply waits for publication, deterministically: a FIFO sits at
/// the JSON temp name, so the publish blocks until the test reads it.
/// While it is blocked no `250` may reach the client; once drained, the
/// reply arrives and the pair is complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reply_waits_for_publication() {
    use std::time::Duration;
    let dir = spool_dir("gate");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    let fifo = dir.join(".0001.json.tmp");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo on a path we own, with a valid C string.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

    let (server, mut client) = tokio::io::duplex(64 * 1024);
    let (log2, req) = (log.clone(), RequestLog::new());
    let task = tokio::spawn(async move {
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        smtp::serve_connection(
            server,
            log2,
            None,
            fixture(),
            saehrimnir::oauth::TokenStore::default(),
            None,
            req,
            saehrimnir::latency::LatencyKnob::default(),
            saehrimnir::push::PushHub::new(),
            &mut rx,
        )
        .await
    });
    let script = submit(b"Subject: gated\r\n\r\nx\r\n");
    let without_quit = &script[..script.len() - b"QUIT\r\n".len()];
    client.write_all(without_quit).await.unwrap();

    // Read through the complete 354 line, then collect anything that
    // arrives while the publish is blocked on the FIFO: buffered bytes
    // after the 354 line, or a read within 300ms. Asserted only after the
    // gate is released, so a regression fails instead of hanging.
    let prompt = b"354 send data, terminate with <CRLF>.<CRLF>\r\n";
    let mut seen = Vec::new();
    let mut buf = [0u8; 512];
    let prompt_end = loop {
        if let Some(i) = seen.windows(prompt.len()).position(|w| w == prompt) {
            break i + prompt.len();
        }
        let n = client.read(&mut buf).await.unwrap();
        assert!(n > 0, "closed before 354");
        seen.extend_from_slice(&buf[..n]);
    };
    let mut early = seen[prompt_end..].to_vec();
    if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(300), client.read(&mut buf)).await
    {
        early.extend_from_slice(&buf[..n]);
        seen.extend_from_slice(&buf[..n]);
    }

    // Release the gate (bounded, so a writer that never reaches the FIFO
    // fails too): the JSON write completes, the rest follows. The FIFO
    // node is what gets renamed to `0001.json`; this test pins the wait,
    // the others pin the published contents.
    let fifo_path = fifo.clone();
    let reader = tokio::task::spawn_blocking(move || std::fs::read(&fifo).unwrap());
    let drained = match tokio::time::timeout(Duration::from_secs(5), reader).await {
        Ok(joined) => joined.unwrap(),
        Err(_) => {
            // Publication never opened the FIFO, so the blocked reader
            // would outlive the test and hang runtime teardown. Open and
            // drop the write end ourselves: the reader sees EOF and exits.
            use std::os::unix::fs::OpenOptionsExt;
            drop(
                std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo_path),
            );
            panic!("publication never reached the gate");
        }
    };
    assert!(
        early.is_empty(),
        "reply sent while publication was blocked: {:?}",
        String::from_utf8_lossy(&early)
    );
    assert!(drained.starts_with(b"{"));
    while !String::from_utf8_lossy(&seen).contains("250 OK queued") {
        let n = client.read(&mut buf).await.unwrap();
        assert!(n > 0);
        seen.extend_from_slice(&buf[..n]);
    }
    assert!(dir.join("0001.eml").is_file());
    client.write_all(b"QUIT\r\n").await.unwrap();
    client.shutdown().await.unwrap();
    task.await.unwrap().unwrap();
}

/// A failure on the SECOND file, the one whose presence certifies the
/// pair: the JSON is published, the EML is not, so a reader discovering
/// through `.eml` sees no submission, and the row carries the error.
#[tokio::test]
async fn a_failed_eml_leaves_no_eml_and_reports_the_error() {
    let dir = spool_dir("eml-fails");
    let log = SubmissionLog::with_spool(Spool::claim(&dir).unwrap());
    // A directory where `0001.eml` must go: renaming a file onto it fails.
    std::fs::create_dir(dir.join("0001.eml")).unwrap();
    let req = RequestLog::new();
    let out = run(&log, &req, None, &submit(b"Subject: x\r\n\r\nx\r\n")).await;
    assert!(out.contains("250 OK queued"), "{out}");
    assert!(dir.join("0001.json").is_file());
    assert!(!dir.join("0001.eml").is_file());
    let terminal = rows(&req, "SUBMISSION");
    assert!(terminal[0]["spool_error"].is_string(), "{terminal:?}");
}

#[tokio::test]
async fn without_a_spool_the_terminal_row_says_so() {
    let log = SubmissionLog::new();
    let req = RequestLog::new();
    run(&log, &req, None, &submit(b"Subject: x\r\n\r\nx\r\n")).await;
    assert_eq!(rows(&req, "SUBMISSION")[0]["spool"], "off");
}

#[test]
fn claim_removes_only_spool_names() {
    let dir = spool_dir("claim");
    std::fs::create_dir_all(&dir).unwrap();
    for name in [
        "0001.eml",
        "0001.json",
        "10000.eml",
        ".0003.json.tmp",
        "requests.jsonl",
        "notes.txt",
    ] {
        std::fs::write(dir.join(name), b"old").unwrap();
    }
    Spool::claim(&dir).unwrap();
    let mut left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, vec!["notes.txt", "requests.jsonl"]);
}
