#![allow(clippy::unwrap_used)]

//! Cloud attachment hosting: OneDrive on the Graph listener and Google
//! Drive on the Gmail listener, walked the way bifrost walks them
//! (`crates/graph/src/account/cloud.rs`,
//! `crates/google/src/account/cloud.rs`), with the chunk shapes its
//! resumable drivers send and the replays a lost response causes.

use axum::{
    Extension,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use saehrimnir::cloud::MountBase;

const BASE: &str = "http://127.0.0.1:8181";

fn handles() -> saehrimnir::shared::SharedHandles {
    saehrimnir::shared::SharedHandles::for_test(saehrimnir::shared::handle(
        saehrimnir::fixture::load(std::path::Path::new("fixtures/ews-mixed-moves.toml")).unwrap(),
    ))
}

fn graph(shared: &saehrimnir::shared::SharedHandles) -> axum::Router {
    saehrimnir::graph::router(saehrimnir::graph::AppState {
        shared: shared.clone(),
    })
    .layer(Extension(MountBase(BASE.to_string())))
}

fn gmail(shared: &saehrimnir::shared::SharedHandles) -> axum::Router {
    saehrimnir::gmail::router(saehrimnir::gmail::AppState {
        shared: shared.clone(),
    })
    .layer(Extension(MountBase(BASE.to_string())))
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn path_of(url: &str) -> &str {
    url.strip_prefix(BASE).unwrap()
}

/// A payload just over one 5 MiB bifrost chunk, so the first PUT is
/// past axum's default body limit and the upload takes two windows.
fn payload() -> Vec<u8> {
    (0u32..5 * 1024 * 1024 + 7)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect()
}

#[tokio::test]
async fn onedrive_upload_then_link() {
    let shared = handles();
    let app = graph(&shared);
    let data = payload();
    let total = data.len();
    let split = 5 * 1024 * 1024;

    let r = send(
        &app,
        "POST",
        "/v1.0/me/drive/root:/Attachments/report%20%231.pdf:/createUploadSession",
        &[("content-type", "application/json")],
        json!({"item": {"name": "report #1.pdf"}, "@microsoft.graph.conflictBehavior": "rename"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let upload_url = r.json()["uploadUrl"].as_str().unwrap().to_string();
    assert!(
        upload_url.starts_with(&format!("{BASE}/upload/onedrive/")),
        "{upload_url}"
    );
    let upload = path_of(&upload_url).to_string();

    let first = format!("bytes 0-{}/{total}", split - 1);
    let r = send(
        &app,
        "PUT",
        &upload,
        &[("content-range", &first)],
        data[..split].to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.body);
    assert_eq!(r.json()["nextExpectedRanges"][0], format!("{split}-"));
    // The same window replayed after a lost answer: the same ack.
    let r = send(
        &app,
        "PUT",
        &upload,
        &[("content-range", &first)],
        data[..split].to_vec(),
    )
    .await;
    assert_eq!(r.json()["nextExpectedRanges"][0], format!("{split}-"));

    let last = format!("bytes {split}-{}/{total}", total - 1);
    let r = send(
        &app,
        "PUT",
        &upload,
        &[("content-range", &last)],
        data[split..].to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let item = r.json();
    assert_eq!(item["name"], "report #1.pdf");
    assert_eq!(item["size"], total);
    let item_id = item["id"].as_str().unwrap().to_string();
    let files = shared.cloud.files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].bytes, data);
    // A committed session cannot be cancelled away from its file.
    let r = send(&app, "DELETE", &upload, &[], vec![]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(shared.cloud.files().len(), 1);

    let r = send(
        &app,
        "POST",
        &format!("/v1.0/me/drive/items/{item_id}/createLink"),
        &[("content-type", "application/json")],
        json!({"type": "view", "scope": "anonymous"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert!(
        r.json()["link"]["webUrl"]
            .as_str()
            .unwrap()
            .starts_with(BASE)
    );

    // A second upload of the same name is renamed.
    let r = send(
        &app,
        "POST",
        "/v1.0/me/drive/root:/Attachments/report%20%231.pdf:/createUploadSession",
        &[],
        json!({"@microsoft.graph.conflictBehavior": "rename"})
            .to_string()
            .into_bytes(),
    )
    .await;
    let second = path_of(r.json()["uploadUrl"].as_str().unwrap()).to_string();
    let r = send(
        &app,
        "PUT",
        &second,
        &[("content-range", "bytes 0-1/2")],
        b"ok".to_vec(),
    )
    .await;
    assert_eq!(r.json()["name"], "report #1 1.pdf");
}

#[tokio::test]
async fn onedrive_refuses_gaps_bad_ranges_and_unknown_sessions() {
    let shared = handles();
    let app = graph(&shared);
    let r = send(
        &app,
        "POST",
        "/v1.0/me/drive/root:/Attachments/a.bin:/createUploadSession",
        &[],
        json!({"@microsoft.graph.conflictBehavior": "replace"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = send(
        &app,
        "POST",
        "/v1.0/me/drive/root:/Attachments/a.bin:/createUploadSession",
        &[],
        json!({"@microsoft.graph.conflictBehavior": "rename"})
            .to_string()
            .into_bytes(),
    )
    .await;
    let upload = path_of(r.json()["uploadUrl"].as_str().unwrap()).to_string();
    let r = send(
        &app,
        "PUT",
        &upload,
        &[("content-range", "bytes 2-3/4")],
        b"cd".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let r = send(
        &app,
        "PUT",
        &upload,
        &[("content-range", "bytes 0-2/4")],
        b"ab".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = send(&app, "DELETE", &upload, &[], vec![]).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = send(
        &app,
        "PUT",
        &upload,
        &[("content-range", "bytes 0-1/4")],
        b"ab".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = send(
        &app,
        "POST",
        "/v1.0/me/drive/items/driveitem-99/createLink",
        &[],
        json!({"type": "view", "scope": "organization"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// The upload URL is a pre-authenticated credential: under bearer
/// enforcement the session PUT still needs no token, while session
/// creation does.
#[tokio::test]
async fn upload_sessions_bypass_bearer_enforcement() {
    let shared = handles();
    shared.fixture.write().unwrap().oauth.enforce = true;
    let app = graph(&shared);
    let r = send(
        &app,
        "POST",
        "/v1.0/me/drive/root:/Attachments/a.bin:/createUploadSession",
        &[],
        json!({"@microsoft.graph.conflictBehavior": "rename"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let id = shared.cloud.open_session(&saehrimnir::cloud::NewSession {
        provider: saehrimnir::cloud::Provider::OneDrive,
        account_id: "account-primary",
        name: "Attachments/a.bin",
        mime_type: "application/octet-stream",
        total: None,
    });
    let r = send(
        &app,
        "PUT",
        &format!("/upload/onedrive/{id}"),
        &[("content-range", "bytes 0-1/2")],
        b"ok".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
}

#[tokio::test]
async fn google_drive_resumable_upload_then_share() {
    let shared = handles();
    let app = gmail(&shared);
    let data = payload();
    let total = data.len().to_string();
    let split = 5 * 1024 * 1024;

    let r = send(
        &app,
        "POST",
        "/upload/drive/v3/files?uploadType=resumable",
        &[
            ("content-type", "application/json"),
            ("x-upload-content-type", "application/pdf"),
            ("x-upload-content-length", &total),
        ],
        json!({"name": "report.pdf", "mimeType": "application/pdf"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let location = r.headers[header::LOCATION].to_str().unwrap().to_string();
    // bifrost admits only its drive base's upload subtree.
    assert!(
        location.starts_with(&format!("{BASE}/upload/drive/v3/files/")),
        "{location}"
    );
    let session = path_of(&location).to_string();

    let first = format!("bytes 0-{}/{total}", split - 1);
    let r = send(
        &app,
        "PUT",
        &session,
        &[("content-range", &first)],
        data[..split].to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::PERMANENT_REDIRECT, "{}", r.body);
    assert_eq!(
        r.headers[header::RANGE],
        format!("bytes=0-{}", split - 1).as_str()
    );
    assert!(r.headers.get(header::LOCATION).is_none());
    // A total disagreeing with the declared length is refused.
    let r = send(
        &app,
        "PUT",
        &session,
        &[("content-range", "bytes 0-1/9")],
        b"ab".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    let last = format!("bytes {split}-{}/{total}", data.len() - 1);
    let r = send(
        &app,
        "PUT",
        &session,
        &[("content-range", &last)],
        data[split..].to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let file_id = r.json()["id"].as_str().unwrap().to_string();
    assert_eq!(shared.cloud.files()[0].bytes, data);

    let r = send(
        &app,
        "POST",
        &format!("/drive/v3/files/{file_id}/permissions?fields=id"),
        &[("content-type", "application/json")],
        json!({"role": "reader", "type": "domain", "domain": "example.com"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.json()["id"].is_string());
    let r = send(
        &app,
        "GET",
        &format!("/drive/v3/files/{file_id}?fields=webViewLink"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.json()["webViewLink"].as_str().unwrap().starts_with(BASE));
}

#[tokio::test]
async fn google_drive_cancel_and_reset() {
    let shared = handles();
    let app = gmail(&shared);
    let r = send(
        &app,
        "POST",
        "/upload/drive/v3/files?uploadType=resumable",
        &[("x-upload-content-length", "4")],
        json!({"name": "a.bin"}).to_string().into_bytes(),
    )
    .await;
    let session = path_of(r.headers[header::LOCATION].to_str().unwrap()).to_string();
    let r = send(&app, "DELETE", &session, &[], vec![]).await;
    assert_eq!(r.status.as_u16(), 499);
    let r = send(&app, "DELETE", &session, &[], vec![]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = send(
        &app,
        "POST",
        "/upload/drive/v3/files?uploadType=media",
        &[],
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Reset drops sessions; a URL minted before it never reaches one
    // minted after.
    let r = send(
        &app,
        "POST",
        "/upload/drive/v3/files?uploadType=resumable",
        &[],
        json!({"name": "b.bin"}).to_string().into_bytes(),
    )
    .await;
    let before = path_of(r.headers[header::LOCATION].to_str().unwrap()).to_string();
    shared.cloud.clear();
    let r = send(
        &app,
        "POST",
        "/upload/drive/v3/files?uploadType=resumable",
        &[],
        json!({"name": "c.bin"}).to_string().into_bytes(),
    )
    .await;
    let after = path_of(r.headers[header::LOCATION].to_str().unwrap()).to_string();
    assert_ne!(before, after);
    let r = send(
        &app,
        "PUT",
        &before,
        &[("content-range", "bytes 0-1/2")],
        b"ok".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}
