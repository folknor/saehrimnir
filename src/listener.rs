//! What every HTTP listener shares: how it is served, how it enforces
//! bearer tokens, and how it records and announces requests.
//!
//! Each protocol module keeps its own router, `AppState` and body
//! envelopes (axum types state per router, and the envelopes are
//! protocol contracts). What used to be copied into every module - the
//! bearer middleware, the logging / announce middleware, the serve loop,
//! the Google-family error envelope - lives here once, parameterised by
//! the protocol tag and the protocol's deny body.
//!
//! Layer order is part of the contract. [`with_bearer`] wraps
//! [`with_request_tap`], so a bearer-denied request never reaches the
//! request-log ring or an announce trigger; the router fallback sits
//! inside both, so an authorised 404 is still logged. The response-status
//! sink (`request_log::with_response_sink`) wraps the whole listener in
//! `main.rs` and so does see denials.

use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::oauth::{BearerDecision, BearerFailure};
use crate::shared::SharedHandles;

/// Serve one HTTP listener with per-connection ids (`ConnInfo`) until
/// the shutdown watch flips to `true`.
pub async fn serve_http(
    listener: tokio::net::TcpListener,
    app: Router,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<crate::connection_id::ConnInfo>(),
    )
    .with_graceful_shutdown(async move {
        while shutdown_rx.changed().await.is_ok() {
            if *shutdown_rx.borrow() {
                return;
            }
        }
    })
    .await
}

/// Serve one HTTP listener over implicit TLS (HTTP/1.1 only; the shared
/// acceptor offers no ALPN, which a client reads as HTTP/1.1) until the shutdown watch flips to `true`. `axum::serve`
/// takes plain TCP alone, so this is its TLS twin: accept, handshake
/// under [`crate::tls::HANDSHAKE_TIMEOUT`], then hand the stream to
/// hyper with the same per-connection `ConnInfo` the plain path inserts.
/// A failed handshake drops that connection only. Connections still open
/// at shutdown are left to the process exit, as the plain listeners'
/// graceful budget would be anyway.
pub async fn serve_https(
    listener: tokio::net::TcpListener,
    app: Router,
    acceptor: std::sync::Arc<tokio_rustls::TlsAcceptor>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    loop {
        let accepted = tokio::select! {
            r = listener.accept() => r,
            () = async {
                while shutdown_rx.changed().await.is_ok() {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            } => return Ok(()),
        };
        // A transient accept error (fd exhaustion, a reset in the
        // backlog) is not fatal to the listener.
        let Ok((tcp, peer)) = accepted else {
            continue;
        };
        let acceptor = std::sync::Arc::clone(&acceptor);
        let app = app.clone();
        tokio::spawn(async move {
            let Ok(Ok(tls)) =
                tokio::time::timeout(crate::tls::HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await
            else {
                return;
            };
            let info = crate::connection_id::ConnInfo {
                peer,
                id: crate::connection_id::next(),
            };
            let svc = hyper_util::service::TowerToHyperService::new(
                app.layer(axum::Extension(axum::extract::ConnectInfo(info))),
            );
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(tls), svc)
                .await;
        });
    }
}

/// Builds a listener's deny response body for a bearer failure. The
/// status and `WWW-Authenticate` challenge are applied on top by
/// [`BearerFailure::apply`], so the body is all a listener decides.
pub type DenyBody = fn(BearerFailure) -> Response;

#[derive(Clone)]
struct BearerGate {
    shared: SharedHandles,
    deny: DenyBody,
}

/// Wrap `router` in bearer enforcement: when the fixture sets
/// `[oauth] enforce = true`, a request without an active access token is
/// refused before anything inside runs. The answer is `deny`'s body with
/// the class status and challenge (see `crate::oauth::BearerFailure`).
pub fn with_bearer(router: Router, shared: &SharedHandles, deny: DenyBody) -> Router {
    router.layer(middleware::from_fn_with_state(
        BearerGate {
            shared: shared.clone(),
            deny,
        },
        enforce_bearer,
    ))
}

async fn enforce_bearer(State(gate): State<BearerGate>, req: Request, next: Next) -> Response {
    // The read guard drops before `next.run` awaits, so it never pins
    // the lock across the inner handler chain.
    let decision = {
        let fixture = gate.shared.fixture.read().expect("fixture lock poisoned");
        crate::oauth::check_bearer(&fixture, &gate.shared.token_store, req.headers())
    };
    match decision {
        BearerDecision::Allow => next.run(req).await,
        BearerDecision::Deny(failure) => failure.apply((gate.deny)(failure)),
    }
}

/// A deny body that is empty: the DAV and EWS listeners answer with the
/// status and challenge alone (EWS deliberately sends no SOAP fault).
pub fn empty_deny(_failure: BearerFailure) -> Response {
    ().into_response()
}

#[derive(Clone)]
struct RequestTap {
    shared: SharedHandles,
    protocol: &'static str,
}

/// Wrap `router` in the per-request tap the REST listeners (Graph,
/// Gmail, gcal, People) share: fire any matching announce trigger, record
/// `"<METHOD> <path>"` with the query in `detail.query`, sleep the
/// protocol's latency, then run the handler.
pub fn with_request_tap(router: Router, shared: &SharedHandles, protocol: &'static str) -> Router {
    router.layer(middleware::from_fn_with_state(
        RequestTap {
            shared: shared.clone(),
            protocol,
        },
        tap_request,
    ))
}

async fn tap_request(State(tap): State<RequestTap>, mut req: Request, next: Next) -> Response {
    let line = format!("{} {}", req.method(), req.uri().path());
    let query = req.uri().query().map(str::to_string);
    let conn_id = req
        .extensions()
        .get::<axum::extract::ConnectInfo<crate::connection_id::ConnInfo>>()
        .map(|c| c.id);
    let epoch = crate::announce::RequestEpoch(
        tap.shared
            .fixture
            .read()
            .expect("fixture lock poisoned")
            .reset_epoch,
    );
    req.extensions_mut().insert(epoch);
    if crate::announce::tap(&tap.shared, tap.protocol, &line, query, conn_id, epoch).await {
        let message = "Fixture reset while request was held";
        return if tap.protocol == "graph" {
            crate::graph::error(StatusCode::CONFLICT, "Conflict", message)
        } else {
            google_error(
                StatusCode::CONFLICT,
                message,
                "conflict",
                tap.protocol == "people",
            )
        };
    }
    tap.shared.latency.sleep_for(tap.protocol).await;
    next.run(req).await
}

/// The Google API error envelope Gmail, Google Calendar and People
/// share (https://developers.google.com/gmail/api/guides/handle-errors).
/// Args are `(http_status, human_message, errors[0].reason)`, the
/// reverse of `graph::error(status, code, message)` because each orders
/// its params by the wire field they fill. `canonical_status` adds
/// Google's `error.status` spelling (People sends it; Gmail and
/// Calendar answers here never have).
pub fn google_error(
    status: StatusCode,
    message: &str,
    reason: &str,
    canonical_status: bool,
) -> Response {
    let mut body = json!({
        "error": {
            "code": status.as_u16(),
            "message": message,
            "errors": [{
                "domain": "global",
                "reason": reason,
                "message": message,
            }],
        }
    });
    if canonical_status {
        // Derived from the HTTP status (and, for a 400, the reason that
        // tells a precondition failure from a malformed request).
        // Statuses with no single canonical spelling carry none.
        let canonical = match (status.as_u16(), reason) {
            (400, "failedPrecondition") => Some("FAILED_PRECONDITION"),
            (400, _) => Some("INVALID_ARGUMENT"),
            (401, _) => Some("UNAUTHENTICATED"),
            (403, _) => Some("PERMISSION_DENIED"),
            (404, _) => Some("NOT_FOUND"),
            _ => None,
        };
        if let Some(c) = canonical {
            body["error"]["status"] = Value::String(c.into());
        }
    }
    (status, Json(body)).into_response()
}

/// The Google-family fallback body: 404 `notFound` naming the
/// unmodelled request.
pub fn google_not_implemented(req: &Request, canonical_status: bool) -> Response {
    google_error(
        StatusCode::NOT_FOUND,
        &format!(
            "v0 mock does not implement {} {}",
            req.method(),
            req.uri().path()
        ),
        "notFound",
        canonical_status,
    )
}

/// A 200 JSON response.
pub fn ok_json(v: Value) -> Response {
    (StatusCode::OK, Json(v)).into_response()
}
