#![allow(clippy::unwrap_used)]

//! Fixture-declared file downloads (`[[download]]`, `src/downloads.rs`)
//! against `fixtures/downloads.toml`: file-backed and synthesized bytes,
//! the cosmetic name segment, ranges, a staged status, a staged delay, a
//! truncated body over real TCP, the request log, and the Lua twin.

use std::path::Path;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

use saehrimnir::shared::SharedHandles;
use saehrimnir::{fixture, routes};

const PATTERN: &[u8] = b"saehrimnir download stand-in\n";

fn shared() -> SharedHandles {
    let fix = fixture::load(Path::new("fixtures/downloads.toml")).unwrap();
    SharedHandles::for_test(fix)
}

async fn get_with(
    shared: &SharedHandles,
    path: &str,
    range: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(path);
    if let Some(r) = range {
        req = req.header(header::RANGE, r);
    }
    let resp = routes::router(routes::AppState::for_test(shared.clone()))
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

async fn get(path: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    get_with(&shared(), path, None).await
}

fn hv(h: &HeaderMap, name: header::HeaderName) -> &str {
    h.get(name).unwrap().to_str().unwrap()
}

#[tokio::test]
async fn file_backed_download_serves_the_fixture_bytes() {
    let expected = std::fs::read("fixtures/blobs/sample.txt").unwrap();
    let (status, h, body) = get("/files/sample/sample.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, expected);
    assert_eq!(hv(&h, header::CONTENT_TYPE), "text/plain");
    assert_eq!(
        hv(&h, header::CONTENT_DISPOSITION),
        "attachment; filename*=UTF-8''sample.txt"
    );
    assert_eq!(hv(&h, header::ACCEPT_RANGES), "bytes");
    assert_eq!(hv(&h, header::CONTENT_LENGTH), expected.len().to_string());
    // The name segment is cosmetic, and the bare id answers too.
    assert_eq!(get("/files/sample/whatever.bin").await.2, expected);
    assert_eq!(get("/files/sample").await.2, expected);
}

#[tokio::test]
async fn synthesized_download_is_the_pattern_at_full_size() {
    let (status, h, body) = get("/files/clip/clip.mov").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.len(), 3_145_728);
    assert_eq!(hv(&h, header::CONTENT_TYPE), "video/quicktime");
    for (i, b) in body.iter().enumerate() {
        assert_eq!(*b, PATTERN[i % PATTERN.len()], "offset {i}");
    }
    // Byte-stable across requests.
    assert_eq!(get("/files/clip/clip.mov").await.2, body);
}

#[tokio::test]
async fn ranges_are_honoured() {
    let s = shared();
    let (status, h, body) = get_with(&s, "/files/clip", Some("bytes=100-109")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes 100-109/3145728");
    assert_eq!(hv(&h, header::CONTENT_LENGTH), "10");
    let want: Vec<u8> = (100..110).map(|i| PATTERN[i % PATTERN.len()]).collect();
    assert_eq!(body, want);

    let (status, h, body) = get_with(&s, "/files/clip", Some("bytes=-5")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes 3145723-3145727/3145728");
    assert_eq!(body.len(), 5);

    let (status, h, body) = get_with(&s, "/files/clip", Some("bytes=3145728-")).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes */3145728");
    assert!(body.is_empty());
}

#[tokio::test]
async fn staged_status_and_unknown_id() {
    let (status, _, body) = get("/files/gone/x").await;
    assert_eq!(status, StatusCode::GONE);
    assert!(!body.starts_with(&PATTERN[..4]));
    assert_eq!(get("/files/nope/x").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn staged_latency_delays_the_response() {
    let start = std::time::Instant::now();
    let (status, _, body) = get("/files/slow").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.len(), 10);
    assert!(start.elapsed() >= std::time::Duration::from_millis(50));
}

#[tokio::test]
async fn truncated_body_errors_after_the_prefix() {
    let resp = routes::router(routes::AppState::for_test(shared()))
        .oneshot(Request::builder().uri("/files/cut").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hv(resp.headers(), header::CONTENT_LENGTH), "100");
    let mut body = resp.into_body();
    let mut got = Vec::new();
    let mut errored = false;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(f) => got.extend_from_slice(&f.into_data().unwrap()),
            Err(_) => {
                errored = true;
                break;
            }
        }
    }
    assert!(errored, "a truncated body must end in an error");
    assert_eq!(got, PATTERN.iter().cycle().take(40).copied().collect::<Vec<u8>>());
}

/// Over a real socket hyper announces the full length, sends the prefix,
/// then closes: the shape a client sees from a dropped transfer. A range
/// resume from the cut point does not span it, so it completes the file.
#[tokio::test]
async fn truncated_body_over_tcp_closes_short() {
    let app = routes::router(routes::AppState::for_test(shared()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /files/cut HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).to_lowercase();
    let split = text.find("\r\n\r\n").unwrap();
    assert!(text[..split].contains("content-length: 100"), "{text}");
    assert_eq!(raw.len() - split - 4, 40);

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            b"GET /files/cut HTTP/1.1\r\nHost: x\r\nRange: bytes=40-\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).to_lowercase();
    assert!(text.starts_with("http/1.1 206"), "{text}");
    let split = text.find("\r\n\r\n").unwrap();
    assert!(text[..split].contains("content-range: bytes 40-99/100"));
    let want: Vec<u8> = (40..100).map(|i| PATTERN[i % PATTERN.len()]).collect();
    assert_eq!(&raw[split + 4..], &want[..], "the resume from the cut completes");
}

#[tokio::test]
async fn each_request_is_logged() {
    let s = shared();
    get_with(&s, "/files/gone", None).await;
    get_with(&s, "/files/clip/clip.mov", Some("bytes=0-0")).await;
    let log = s.request_log.snapshot();
    let rows: Vec<_> = log
        .iter()
        .filter(|e| e.protocol == "download")
        .map(|e| (e.command.clone(), e.detail.clone()))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "GET /files/gone");
    assert_eq!(rows[0].1["outcome"], "status 410");
    assert_eq!(rows[1].1["range"], "bytes=0-0");
    assert_eq!(rows[1].1["outcome"], "ok");
}

#[test]
fn lua_twin_matches_toml() {
    let mut a = fixture::load(Path::new("fixtures/downloads.toml")).unwrap();
    let mut b = fixture::load(Path::new("fixtures/downloads.lua")).unwrap();
    a.identity = fixture::FixtureIdentity::default();
    b.identity = fixture::FixtureIdentity::default();
    assert_eq!(a.downloads.len(), 5);
    assert_eq!(a, b);
}
