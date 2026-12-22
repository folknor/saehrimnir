#![allow(clippy::unwrap_used)]

//! Fixture-declared file downloads (`[[download]]`, `src/downloads.rs`)
//! against `fixtures/downloads.toml`: file-backed and synthesized bytes,
//! the cosmetic name segment, ranges, a staged status, a staged delay, a
//! truncated body over real TCP, the request log, and the Lua twin.

use std::path::Path;

use http::{HeaderMap, Request, StatusCode, header};
use saehrimnir::web::Body;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    let bytes = resp.into_body().bytes().await.unwrap().to_vec();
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
    assert_eq!(
        hv(&h, header::CONTENT_RANGE),
        "bytes 3145723-3145727/3145728"
    );
    assert_eq!(body.len(), 5);

    let (status, h, body) = get_with(&s, "/files/clip", Some("bytes=3145728-")).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes */3145728");
    assert!(body.is_empty());
}

#[tokio::test]
async fn empty_file_has_no_satisfiable_suffix() {
    let fix = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "empty" })
        account({ id = "a", name = "a@example.test" })
        download({ id = "empty", size = 0 })
        "#,
        "@empty",
    )
    .unwrap();
    let s = SharedHandles::for_test(fix);
    let (status, h, body) = get_with(&s, "/files/empty", Some("bytes=-1")).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes */0");
    assert!(body.is_empty());
    let (status, _, body) = get_with(&s, "/files/empty", None).await;
    assert_eq!(status, StatusCode::OK);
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
        .oneshot(
            Request::builder()
                .uri("/files/cut")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hv(resp.headers(), header::CONTENT_LENGTH), "100");
    let Body::Reader(mut body, Some(100)) = resp.into_body() else {
        panic!("expected a stream")
    };
    let mut got = Vec::new();
    assert_eq!(
        body.read_to_end(&mut got).await.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionAborted
    );
    assert_eq!(
        got,
        PATTERN
            .iter()
            .cycle()
            .take(40)
            .copied()
            .collect::<Vec<u8>>()
    );
}

/// Over a real socket the server announces the full length, sends the prefix,
/// then closes: the shape a client sees from a dropped transfer. A range
/// resume from the cut point does not span it, so it completes the file.
#[tokio::test]
async fn truncated_body_over_tcp_closes_short() {
    let app = routes::router(routes::AppState::for_test(shared()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(saehrimnir::listener::serve_http(listener, app, rx));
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
    assert_eq!(
        &raw[split + 4..],
        &want[..],
        "the resume from the cut completes"
    );
}

async fn get_hdrs(
    shared: &SharedHandles,
    path: &str,
    hdrs: &[(header::HeaderName, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(path);
    for (k, v) in hdrs {
        req = req.header(k, *v);
    }
    let resp = routes::router(routes::AppState::for_test(shared.clone()))
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().bytes().await.unwrap().to_vec();
    (status, headers, bytes)
}

#[tokio::test]
async fn query_string_is_ignored() {
    let expected = std::fs::read("fixtures/blobs/sample.txt").unwrap();
    let (status, _, body) = get("/files/sample/sample.txt?e=1700000000&k=abc_DEF-1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, expected);
    assert_eq!(get("/files/sample?x=y").await.2, expected);
}

#[tokio::test]
async fn strong_etag_is_content_derived_and_stable() {
    let tag = |h: &HeaderMap| hv(h, header::ETAG).to_string();
    let (_, a, _) = get("/files/clip/clip.mov").await;
    let (_, b, _) = get("/files/clip").await;
    let (_, part, _) = get_with(&shared(), "/files/clip", Some("bytes=0-0")).await;
    let (_, other, _) = get("/files/sample").await;
    let t = tag(&a);
    assert!(
        t.starts_with('"') && t.ends_with('"') && !t.starts_with("W/"),
        "{t}"
    );
    assert_eq!(t, tag(&b));
    assert_eq!(t, tag(&part), "a 206 names the same representation");
    assert_ne!(t, tag(&other));
    // A fresh load of the same fixture gives the same tag.
    let (_, again, _) = get_with(&shared(), "/files/clip", None).await;
    assert_eq!(t, tag(&again));
}

#[tokio::test]
async fn if_range_gates_the_range() {
    let s = shared();
    // A range short of the cut, so the body completes.
    let etag = hv(
        &get_with(&s, "/files/cut", Some("bytes=0-9")).await.1,
        header::ETAG,
    )
    .to_string();
    let want: Vec<u8> = (40..100).map(|i| PATTERN[i % PATTERN.len()]).collect();

    let (status, h, body) = get_hdrs(
        &s,
        "/files/cut",
        &[(header::RANGE, "bytes=40-"), (header::IF_RANGE, &etag)],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes 40-99/100");
    assert_eq!(body, want, "a matching If-Range resumes from the cut");

    // A tag naming another representation, a weak tag and a date all
    // serve the whole file.
    for other in [
        "\"0000\"".to_string(),
        format!("W/{etag}"),
        "Wed, 21 Oct 2015 07:28:00 GMT".to_string(),
    ] {
        let resp = routes::router(routes::AppState::for_test(s.clone()))
            .oneshot(
                Request::builder()
                    .uri("/files/sample")
                    .header(header::RANGE, "bytes=1-2")
                    .header(header::IF_RANGE, other.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{other}");
        assert!(resp.headers().get(header::CONTENT_RANGE).is_none());
    }
}

/// The HTTPS listener (`listener::serve_https`) with an extra SAN: a
/// client that trusts only the published cert and verifies the pinned
/// iCloud host name fetches an iCloud-shaped URL, is cut short, and
/// resumes under If-Range.
#[tokio::test]
async fn https_listener_serves_with_extra_san_and_resumes() {
    let host = "cvws.icloud-content.com";
    let identity = saehrimnir::tls::make_identity_with(&[host.to_string()]).unwrap();
    let app = saehrimnir::downloads::router(routes::AppState::for_test(shared()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(saehrimnir::listener::serve_https(
        listener,
        app,
        std::sync::Arc::clone(&identity.acceptor),
        rx,
    ));
    let fetch = async |req: String| -> Vec<u8> {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut tls = tls_client::connect(&identity.cert_pem, host, tcp).await;
        tls.write_all(req.as_bytes()).await.unwrap();
        // A dropped transfer ends without close_notify, which the client
        // reports as an error: keep what arrived before it.
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = tls.read(&mut buf).await {
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        raw
    };

    let raw = fetch(format!(
        "GET /files/cut/cut.bin?e=1700000000&k=abc HTTP/1.1\r\nHost: {host}\r\n\r\n"
    ))
    .await;
    let text = String::from_utf8_lossy(&raw).to_lowercase();
    let split = text.find("\r\n\r\n").unwrap();
    assert!(text.starts_with("http/1.1 200"), "{text}");
    assert!(text[..split].contains("content-length: 100"), "{text}");
    assert_eq!(raw.len() - split - 4, 40);
    let etag_line = text[..split]
        .lines()
        .find(|l| l.starts_with("etag: "))
        .unwrap();
    let etag = &etag_line["etag: ".len()..];

    let raw = fetch(format!(
        "GET /files/cut/cut.bin?e=1700000000&k=abc HTTP/1.1\r\nHost: {host}\r\n\
         Range: bytes=40-\r\nIf-Range: {etag}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    let text = String::from_utf8_lossy(&raw).to_lowercase();
    assert!(text.starts_with("http/1.1 206"), "{text}");
    let split = text.find("\r\n\r\n").unwrap();
    let want: Vec<u8> = (40..100).map(|i| PATTERN[i % PATTERN.len()]).collect();
    assert_eq!(&raw[split + 4..], &want[..]);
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

#[path = "support/tls.rs"]
mod tls_client;

#[tokio::test]
async fn zero_cut_sends_headers_then_closes_before_the_first_byte() {
    let shared = SharedHandles::for_test(fixture::load(Path::new("fixtures/quirks.toml")).unwrap());
    let app = routes::router(routes::AppState::for_test(shared.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(saehrimnir::listener::serve_http(listener, app, rx));
    for (range, status) in [("", "200"), ("Range: bytes=0-\r\n", "206")] {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!("GET /files/cut HTTP/1.1\r\nHost: x\r\n{range}\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            stream.read_to_string(&mut raw),
        )
        .await
        .unwrap()
        .unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with(&format!("HTTP/1.1 {status}")), "{raw}");
        assert!(
            headers.to_ascii_lowercase().contains("content-length: 100"),
            "{raw}"
        );
        assert!(body.is_empty());
    }
    let (status, _, bytes) = get_with(&shared, "/files/cut", Some("bytes=1-")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes.len(), 99);
}

#[tokio::test]
async fn empty_suffix_quirk_only_affects_positive_suffixes() {
    let fix = saehrimnir::lua::load_source(
        r#"
        fixture({ name = "empty" })
        quirks({ downloads = { empty_suffix_206 = true } })
        account({ id = "a", name = "a@example.test" })
        download({ id = "empty", size = 0 })
        "#,
        "@empty",
    )
    .unwrap();
    let s = SharedHandles::for_test(fix);
    let (status, h, body) = get_with(&s, "/files/empty", Some("bytes=-1")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hv(&h, header::CONTENT_RANGE), "bytes 0-0/0");
    assert!(body.is_empty());
    for range in ["bytes=-0", "bytes=0-"] {
        assert_eq!(
            get_with(&s, "/files/empty", Some(range)).await.0,
            StatusCode::RANGE_NOT_SATISFIABLE
        );
    }
}
