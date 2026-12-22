#![allow(clippy::unwrap_used)]

//! IMAP UID-space reset through the change-script control plane.
//!
//! `fixtures/imap-uid-reset.toml` stages what a server does after an
//! index rebuild: the mailbox stays (same name, same id) but comes back
//! under a strictly greater UIDVALIDITY with its messages renumbered
//! from UID 1. A client holding UIDs from before must notice the
//! UIDVALIDITY change and discard them; a session that had the mailbox
//! selected across the reset is closed with `* BYE`, because UIDs may
//! not change meaning within a session (RFC 3501 2.3.1.1).

use http::{Request, StatusCode, header};
use saehrimnir::web::Body;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, imap, routes};

const FIXTURE: &str = "fixtures/imap-uid-reset.toml";

struct Harness {
    router: saehrimnir::web::Router,
    handle: saehrimnir::shared::FixtureHandle,
}

/// Admin router plus the fixture handle and push hub an IMAP connection
/// binds to, so a step driven over HTTP is observable on the IMAP wire
/// (including an IDLE wake).
fn harness() -> Harness {
    harness_with_deferred_reads(false)
}

fn harness_with_deferred_reads(deferred: bool) -> Harness {
    let mut fix = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    fix.quirks.imap.defer_read_updates = deferred;
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let state = routes::AppState::for_test(handles);
    let router = routes::router(state);
    Harness { router, handle }
}

async fn step(router: &saehrimnir::web::Router, expect: &str) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/fixture/step")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "expect": expect })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().bytes().await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn connect(h: &Harness) -> tokio::io::DuplexStream {
    let (server, client) = tokio::io::duplex(64 * 1024);
    let (_tx, rx) = watch::channel(false);
    let handles = imap::Handles::new(std::sync::Arc::clone(&h.handle));
    tokio::spawn(async move {
        let _tx = _tx;
        let mut rx = rx;
        imap::serve_connection(server, handles, &mut rx).await
    });
    client
}

/// Read until `needle` appears, or the peer closes (returns what was
/// read; the caller asserts on it).
async fn read_until(client: &mut tokio::io::DuplexStream, needle: &str) -> String {
    let mut acc = String::new();
    let mut buf = [0u8; 4096];
    while !acc.contains(needle) {
        let r =
            tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut buf)).await;
        let n = match r {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => panic!("read error: {e}"),
            Err(_) => panic!("timed out waiting for {needle:?}; got so far: {acc:?}"),
        };
        if n == 0 {
            break;
        }
        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    acc
}

async fn exchange(client: &mut tokio::io::DuplexStream, script: &str, needle: &str) -> String {
    client.write_all(script.as_bytes()).await.unwrap();
    read_until(client, needle).await
}

/// Read to EOF: the server closed the connection.
async fn read_to_close(client: &mut tokio::io::DuplexStream) -> String {
    let mut acc = String::new();
    let mut buf = [0u8; 4096];
    loop {
        let r =
            tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut buf)).await;
        match r {
            Ok(Ok(0)) => return acc,
            Ok(Ok(n)) => acc.push_str(&String::from_utf8_lossy(&buf[..n])),
            Ok(Err(e)) => panic!("read error: {e}"),
            Err(_) => panic!("connection was not closed; got: {acc:?}"),
        }
    }
}

#[tokio::test]
async fn reset_renumbers_from_one_under_a_greater_uidvalidity() {
    let h = harness();
    let mut c = connect(&h);
    let out = exchange(&mut c, "a1 LOGIN u p\r\na2 SELECT INBOX\r\n", "a2 OK").await;
    assert!(out.contains("[UIDVALIDITY 1]"), "{out}");
    assert!(out.contains("[UIDNEXT 4]"), "{out}");

    let (status, body) = step(&h.router, "expunge-middle").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Same epoch: the open session keeps working, with the gap.
    let out = exchange(&mut c, "a3 UID SEARCH ALL\r\n", "a3 OK").await;
    assert!(out.contains("* SEARCH 1 3\r\n"), "{out}");

    let (status, body) = step(&h.router, "rebuild-inbox").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The selected session's UIDs are void: any command ends it.
    c.write_all(b"a4 NOOP\r\n").await.unwrap();
    let out = read_to_close(&mut c).await;
    assert!(
        out.contains("* BYE selected mailbox changed incarnation"),
        "{out}"
    );
    assert!(!out.contains("a4 OK"), "{out}");

    // A fresh session sees the rebuilt mailbox.
    let mut c = connect(&h);
    let out = exchange(
        &mut c,
        "b1 LOGIN u p\r\nb2 SELECT INBOX\r\nb3 UID SEARCH ALL\r\nb4 UID FETCH 1:* (UID ENVELOPE)\r\nb5 STATUS Archive (UIDVALIDITY UIDNEXT)\r\n",
        "b5 OK",
    )
    .await;
    assert!(out.contains("[UIDVALIDITY 2]"), "{out}");
    assert!(out.contains("[UIDNEXT 3]"), "{out}");
    assert!(out.contains("* SEARCH 1 2\r\n"), "{out}");
    // UID 2 is now the rebuilt third message, same Message-ID.
    let uid2 = out
        .lines()
        .find(|l| l.contains("FETCH (UID 2 "))
        .unwrap_or_else(|| panic!("no UID 2 FETCH: {out}"));
    assert!(uid2.contains("<003@example.com>"), "{uid2}");
    // Another mailbox in the same account is not reset.
    assert!(out.contains("UIDVALIDITY 1 UIDNEXT 2"), "{out}");
    // ... and its bytes are the rebuilt ones, not the originals.
    let out = exchange(&mut c, "b6 UID FETCH 2 (BODY.PEEK[TEXT])\r\n", "b6 OK").await;
    assert!(out.contains("Third message, rebuilt bytes."), "{out}");
    assert!(!out.contains("original bytes"), "{out}");
}

/// A QRESYNC SELECT naming the pre-reset UIDVALIDITY describes another
/// epoch: no VANISHED may be reported, since the old tombstones are
/// gone and the same UID numbers now name different messages.
#[tokio::test]
async fn qresync_against_the_old_epoch_reports_no_vanished() {
    let h = harness();
    step(&h.router, "expunge-middle").await;
    let mut c = connect(&h);
    let out = exchange(
        &mut c,
        "a1 LOGIN u p\r\na2 ENABLE QRESYNC\r\na3 SELECT INBOX (QRESYNC (1 1 1:3))\r\n",
        "a3 OK",
    )
    .await;
    assert!(out.contains("* VANISHED (EARLIER) 2"), "{out}");
    step(&h.router, "rebuild-inbox").await;
    let mut c = connect(&h);
    let out = exchange(
        &mut c,
        "b1 LOGIN u p\r\nb2 ENABLE QRESYNC\r\nb3 SELECT INBOX (QRESYNC (1 1 1:3))\r\n",
        "b3 OK",
    )
    .await;
    assert!(out.contains("[UIDVALIDITY 2]"), "{out}");
    assert!(!out.contains("VANISHED"), "{out}");
}

/// An idling session is closed on the wake, not left to diff UID
/// numbers that may be identical across the reset.
#[tokio::test]
async fn idle_session_is_closed_by_a_reset() {
    let h = harness();
    let mut c = connect(&h);
    exchange(
        &mut c,
        "a1 LOGIN u p\r\na2 SELECT INBOX\r\na3 IDLE\r\n",
        "+ idling",
    )
    .await;
    step(&h.router, "expunge-middle").await;
    let out = read_until(&mut c, "EXPUNGE").await;
    assert!(out.contains("* 2 EXPUNGE"), "{out}");
    step(&h.router, "rebuild-inbox").await;
    let out = read_to_close(&mut c).await;
    assert!(
        out.contains("* BYE selected mailbox changed incarnation"),
        "{out}"
    );
}

/// A step that fails after queuing a reset leaves no trace of it: the
/// reset commits with the step, never ahead of it.
#[tokio::test]
async fn failed_step_rewinds_a_queued_reset() {
    let h = harness();
    step(&h.router, "expunge-middle").await;
    step(&h.router, "rebuild-inbox").await;
    let before = h.handle.read().unwrap().clone();
    let (status, body) = step(&h.router, "reset-twice").await;
    assert!(!status.is_success(), "{status} {body}");
    let after = h.handle.read().unwrap().clone();
    assert_eq!(after.imap_uidvalidity("mbx-inbox"), 2);
    assert_eq!(after.uidnext("mbx-inbox"), 3);
    assert_eq!(after, before);
    // The cursor did not move: the same step fails the same way again.
    let (status, _) = step(&h.router, "reset-twice").await;
    assert!(!status.is_success());
}

async fn fixture_reset(router: &saehrimnir::web::Router) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/test/fixture/reset")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

/// A `POST /test/fixture/reset` that leaves the UIDVALIDITY where it was
/// still voids an open selection: the rewind brings back UID 2, which
/// this session saw expunged, under the very UIDVALIDITY it holds.
#[tokio::test]
async fn fixture_reset_to_the_same_uidvalidity_closes_a_selected_session() {
    let h = harness();
    let mut c = connect(&h);
    exchange(&mut c, "a1 LOGIN u p\r\na2 SELECT INBOX\r\n", "a2 OK").await;
    step(&h.router, "expunge-middle").await;
    let out = exchange(&mut c, "a3 UID SEARCH ALL\r\n", "a3 OK").await;
    assert!(out.contains("* SEARCH 1 3\r\n"), "{out}");

    fixture_reset(&h.router).await;
    assert_eq!(h.handle.read().unwrap().imap_uidvalidity("mbx-inbox"), 1);
    c.write_all(b"a4 UID SEARCH ALL\r\n").await.unwrap();
    let out = read_to_close(&mut c).await;
    assert!(
        out.contains("* BYE selected mailbox changed incarnation"),
        "{out}"
    );
    assert!(!out.contains("* SEARCH"), "{out}");

    // An unselected session is untouched, and a SELECT after the reset
    // pins the new epoch: it works normally.
    let mut c = connect(&h);
    let out = exchange(
        &mut c,
        "b1 LOGIN u p\r\nb2 SELECT INBOX\r\nb3 UID SEARCH ALL\r\n",
        "b3 OK",
    )
    .await;
    assert!(out.contains("* SEARCH 1 2 3\r\n"), "{out}");
}

/// The reset wakes every idler, so an idling session is closed at once
/// rather than on its next command.
#[tokio::test]
async fn fixture_reset_closes_an_idling_session() {
    let h = harness();
    step(&h.router, "expunge-middle").await;
    let mut c = connect(&h);
    exchange(
        &mut c,
        "a1 LOGIN u p\r\na2 SELECT INBOX\r\na3 IDLE\r\n",
        "+ idling",
    )
    .await;
    fixture_reset(&h.router).await;
    let out = read_to_close(&mut c).await;
    assert!(
        out.contains("* BYE selected mailbox changed incarnation"),
        "{out}"
    );
    assert!(!out.contains("EXISTS"), "{out}");
}

/// `POST /test/fixture/reset` rewinds the UIDVALIDITY with the rest of
/// the fixture image.
#[tokio::test]
async fn fixture_reset_rewinds_the_uidvalidity() {
    let h = harness();
    step(&h.router, "expunge-middle").await;
    step(&h.router, "rebuild-inbox").await;
    assert_eq!(h.handle.read().unwrap().imap_uidvalidity("mbx-inbox"), 2);
    fixture_reset(&h.router).await;
    let fix = h.handle.read().unwrap();
    assert_eq!(fix.imap_uidvalidity("mbx-inbox"), 1);
    assert_eq!(fix.uidnext("mbx-inbox"), 4);
}

/// Harness whose fixture (and so its reset baseline) carries a
/// `--uidvalidity-epoch`, as `main.rs` sets it.
fn harness_with_epoch(epoch: u32) -> Harness {
    let mut fix = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    assert!(fix.set_uidvalidity_epoch(epoch));
    let handles = SharedHandles::for_test(fix);
    let handle = std::sync::Arc::clone(&handles.fixture);
    let state = routes::AppState::for_test(handles);
    Harness {
        router: routes::router(state),
        handle,
    }
}

/// Under an epoch every mailbox reports epoch + its ledger value on
/// every surface, and in-run movers still move strictly upward.
#[tokio::test]
async fn epoch_offsets_every_reported_uidvalidity() {
    let h = harness_with_epoch(1000);
    let mut c = connect(&h);
    let out = exchange(
        &mut c,
        "a1 LOGIN u p\r\na2 STATUS Archive (UIDVALIDITY)\r\na3 SELECT INBOX\r\n",
        "a3 OK",
    )
    .await;
    assert!(out.contains("UIDVALIDITY 1001)"), "{out}");
    assert!(out.contains("[UIDVALIDITY 1001]"), "{out}");
    step(&h.router, "expunge-middle").await;
    step(&h.router, "rebuild-inbox").await;
    assert_eq!(h.handle.read().unwrap().imap_uidvalidity("mbx-inbox"), 1002);
}

/// A reset under an epoch is a new incarnation of every mailbox: each
/// reports strictly above anything the run handed out, so a client's
/// cached UIDs are discarded through normal UIDVALIDITY handling.
#[tokio::test]
async fn reset_under_an_epoch_presents_new_incarnations() {
    let h = harness_with_epoch(1000);
    step(&h.router, "expunge-middle").await;
    step(&h.router, "rebuild-inbox").await;
    assert_eq!(h.handle.read().unwrap().imap_uidvalidity("mbx-inbox"), 1002);
    fixture_reset(&h.router).await;
    {
        let fix = h.handle.read().unwrap();
        assert_eq!(fix.imap_uidvalidity("mbx-inbox"), 1003);
        assert_eq!(fix.imap_uidvalidity("mbx-archive"), 1003);
        assert_eq!(fix.uidnext("mbx-inbox"), 4);
    }
    // A reset with nothing moved in between still moves.
    fixture_reset(&h.router).await;
    assert_eq!(h.handle.read().unwrap().imap_uidvalidity("mbx-inbox"), 1004);
}

/// The epoch is bounded so in-run movers keep their headroom.
#[test]
fn epoch_above_the_cap_is_refused() {
    let mut fix = fixture::load(std::path::Path::new(FIXTURE)).unwrap();
    assert!(!fix.set_uidvalidity_epoch(fixture::MAX_UIDVALIDITY_EPOCH + 1));
    assert_eq!(fix.uidvalidity_epoch(), None);
}

#[tokio::test]
async fn explicit_zero_epoch_advances_uidvalidity_when_rewind_reuses_a_uid() {
    async fn append_and_fetch(h: &Harness, subject: &str, validity: u32) {
        let mut c = connect(h);
        let message = format!("From: sender@example.com\r\nSubject: {subject}\r\n\r\nBody.\r\n");
        let script = format!(
            "a LOGIN u p\r\nb APPEND INBOX {{{}}}\r\n{message}\r\n\
             c SELECT INBOX\r\nd UID FETCH 4 (ENVELOPE)\r\n",
            message.len()
        );
        let out = exchange(&mut c, &script, "d OK").await;
        assert!(
            out.contains(&format!("b OK [APPENDUID {validity} 4]")),
            "{out}"
        );
        assert!(out.contains(&format!("[UIDVALIDITY {validity}]")), "{out}");
        assert!(out.contains(&format!(" \"{subject}\" ")), "{out}");
    }

    for (h, rewound_validity) in [(harness_with_epoch(0), 2), (harness(), 1)] {
        append_and_fetch(&h, "Before reset", 1).await;
        fixture_reset(&h.router).await;
        append_and_fetch(&h, "After reset", rewound_validity).await;
    }
}

#[tokio::test]
async fn deferred_reads_keep_sequence_slots_until_idle_and_still_detect_resets() {
    for deferred in [false, true] {
        let h = harness_with_deferred_reads(deferred);
        let mut reader = connect(&h);
        let mut writer = connect(&h);
        for client in [&mut reader, &mut writer] {
            let out = exchange(
                client,
                "a LOGIN u p\r\nb SELECT INBOX\r\n",
                "SELECT completed\r\n",
            )
            .await;
            assert!(out.contains("* 3 EXISTS"), "{out}");
        }
        let out = exchange(
            &mut writer,
            "w UID STORE 3 +FLAGS.SILENT (\\Flagged)\r\nx APPEND INBOX {3}\r\nabc\r\n",
            "APPEND completed\r\n",
        )
        .await;
        assert!(out.contains("* 4 EXISTS"), "{out}");
        assert_eq!(step(&h.router, "expunge-middle").await.0, StatusCode::OK);
        // ENABLE also polls. Changes held until IDLE must then use
        // VANISHED and MODSEQ even though they predate ENABLE.
        let out = exchange(
            &mut reader,
            "c NOOP\r\nd STATUS INBOX (MESSAGES UIDNEXT)\r\ne UID SEARCH 3\r\n\
             f UID FETCH 3:4 UID\r\nf2 ENABLE QRESYNC\r\ng IDLE\r\nDONE\r\nh IDLE\r\nDONE\r\n",
            "h OK IDLE terminated\r\n",
        )
        .await;
        let (before, during, seq, hit) = if deferred {
            (
                "",
                "* VANISHED 2\r\n* 3 EXISTS\r\n* 0 RECENT\r\n* 2 FETCH (UID 3 FLAGS (\\Flagged) MODSEQ (2))\r\n",
                3,
                3,
            )
        } else {
            (
                "* 2 EXPUNGE\r\n* 3 EXISTS\r\n* 0 RECENT\r\n* 2 FETCH (UID 3 FLAGS (\\Flagged))\r\n",
                "",
                2,
                4,
            )
        };
        assert_eq!(
            out,
            format!(
                "{before}c OK NOOP completed\r\n* STATUS \"INBOX\" (MESSAGES 3 UIDNEXT 5)\r\n\
                 d OK STATUS completed\r\n* SEARCH {hit}\r\ne OK UID SEARCH completed\r\n\
                 * {seq} FETCH (UID 3)\r\n* {} FETCH (UID 4)\r\nf OK UID FETCH completed\r\n\
                 * ENABLED QRESYNC\r\nf2 OK ENABLE completed\r\n\
                 + idling\r\n{during}g OK IDLE terminated\r\n+ idling\r\nh OK IDLE terminated\r\n",
                seq + 1,
            )
        );

        // The writer still has the old view. Expunge the missing slot
        // before numbering its own STORE, then leave nothing for IDLE.
        let out = exchange(
            &mut writer,
            "y UID STORE 3 +FLAGS (\\Seen)\r\nz IDLE\r\nDONE\r\n",
            "z OK IDLE terminated\r\n",
        )
        .await;
        assert!(
            out.starts_with("* 2 EXPUNGE\r\n* 0 RECENT\r\n* 2 FETCH (UID 3 FLAGS ("),
            "{out}"
        );
        assert!(
            out.ends_with("+ idling\r\nz OK IDLE terminated\r\n"),
            "{out}"
        );

        assert_eq!(step(&h.router, "rebuild-inbox").await.0, StatusCode::OK);
        reader.write_all(b"i NOOP\r\n").await.unwrap();
        assert_eq!(
            read_to_close(&mut reader).await,
            "* BYE selected mailbox changed incarnation\r\n"
        );
    }
}
