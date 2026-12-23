//! What every HTTP listener shares: how it is served, how it enforces
//! bearer tokens, and how it records and announces requests.
//!
//! Each protocol module keeps its own router, `AppState` and body
//! envelopes. The bearer middleware, the logging / announce
//! middleware, the serve loop and the Google-family error envelope live
//! here once, parameterised by the protocol tag and the protocol's deny
//! body.
//!
//! Layer order is part of the contract. [`with_bearer`] wraps
//! [`with_request_tap`], so a bearer-denied request never reaches the
//! request-log ring or an announce trigger; the router fallback sits
//! inside both, so an authorised 404 is still logged. The response-status
//! sink (`request_log::with_response_sink`) wraps the whole listener in
//! `run.rs` and so does see denials.

use crate::web::{IntoResponse, Json, Next, Request, Response, Router};
use http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::oauth::{BearerDecision, BearerFailure};
use crate::shared::SharedHandles;

use std::sync::Arc;
use straumr_server::web::{self, App, ContextInfo, runtime};
use tokio_util::compat::FuturesAsyncReadCompatExt;

pub async fn serve_http(
    listener: tokio::net::TcpListener,
    app: impl Into<App>,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve(listener, app.into(), None, shutdown).await
}

pub async fn serve_https(
    listener: tokio::net::TcpListener,
    app: impl Into<App>,
    acceptor: Arc<crate::tls::TlsAcceptor>,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve(listener, app.into(), Some(acceptor), shutdown).await
}

// Use straumr's per-connection driver so HTTP shares the process-wide
// socket id allocator with IMAP and SMTP. Server::tcp numbers each
// listener independently. The same handshake serves all TLS ports.
async fn serve(
    listener: tokio::net::TcpListener,
    app: App,
    tls: Option<Arc<crate::tls::TlsAcceptor>>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let app = Arc::new(app);
    // Keep Date stable across runs. Only the monotonic clock drives I/O deadlines.
    let mut config = web::Config::default();
    config.transport.clocks.wall = || std::time::UNIX_EPOCH;
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            () = crate::shutdown::requested(&mut shutdown) => break,
            Some(_) = tasks.join_next() => continue,
            r = listener.accept() => r,
        };
        let Ok((tcp, peer)) = accepted else {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            continue;
        };
        let app = Arc::clone(&app);
        let tls = tls.clone();
        let mut stop = shutdown.clone();
        let info = ContextInfo {
            id: crate::connection_id::next(),
            peer: web::Peer::Tcp(peer),
            shutdown: Some(stop.clone()),
            ..Default::default()
        };
        tasks.spawn(async move {
            let mut stream: Box<dyn crate::tls::Stream> = Box::new(tcp);
            if let Some(config) = tls {
                stream = tokio::select! {
                    () = crate::shutdown::requested(&mut stop) => return Ok(()),
                    result = crate::tls::accept(&config, stream) => result?,
                };
            }
            let events = straumr_server::EventSink::default();
            if let Some(up) =
                runtime::serve_connection(stream, &app, config, info, events).await?
            {
                tokio::select! {
                    () = crate::shutdown::requested(&mut stop) => {},
                    result = crate::routes::jmap_ws_loop(up) => result?,
                }
            }
            Ok::<_, std::io::Error>(())
        });
    }
    let _ = tokio::time::timeout(crate::run::SHUTDOWN_BUDGET, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

impl From<Router> for App {
    fn from(router: Router) -> Self {
        mount(App::default(), router)
    }
}

pub(crate) fn mount(mut app: App, router: Router) -> App {
    // Straumr admits request bodies by exact verb. The protocol router
    // applies each endpoint's own cap inside its middleware, so JMAP can
    // return a limit problem and DAV can dispatch extension verbs.
    for verb in [
        "GET",
        "POST",
        "PUT",
        "PATCH",
        "DELETE",
        "OPTIONS",
        "PROPFIND",
        "REPORT",
        "MKCALENDAR",
        "MOVE",
    ] {
        let router = router.clone();
        app.route(
            verb.parse().expect("HTTP method"),
            "/*path",
            straumr_server::BodyLimit(u64::MAX),
            move |req| dispatch(router.clone(), req),
        );
    }
    // Unknown verbs still go through the protocol's auth and logging.
    app.layer(move |req, next| {
        let router = router.clone();
        async move {
            if req.param("path").is_some()
                || req.head.view().header("content-encoding").is_some()
                || req.head.view().has_unknown_expectation()
            {
                next.run(req).await
            } else {
                dispatch(router, req).await
            }
        }
    });
    app
}

async fn dispatch(router: Router, req: web::Request) -> web::Reply {
    // On a method miss App has disabled the body reader. DAV still
    // needs to issue its protocol-specific 405 with Allow.
    let body = if req.param("path").is_some() {
        crate::web::Body::reader(req.body.compat(), None)
    } else {
        crate::web::Body::empty()
    };
    let head = req.head.view();
    let mut builder = http::Request::builder()
        .method(head.method())
        .uri(head.target());
    for (name, value) in head.headers() {
        builder = builder.header(name, value);
    }
    if let web::Peer::Tcp(peer) = req.info.peer {
        builder = builder.extension(crate::connection_id::ConnInfo {
            peer,
            id: req.info.id,
        });
    }
    if head.path() == "/jmap/ws" {
        builder = builder.extension(req.head);
    }
    let Ok(request) = builder.body(body) else {
        return straumr_server::Response::new(straumr_server::FinalStatus::BAD_REQUEST).into();
    };
    crate::web::reply(router.dispatch(request).await)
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
    let state = BearerGate {
        shared: shared.clone(),
        deny,
    };
    router.wrap(move |req, next| enforce_bearer(state.clone(), req, next))
}

async fn enforce_bearer(gate: BearerGate, req: Request, next: Next) -> Response {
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
    let state = RequestTap {
        shared: shared.clone(),
        protocol,
    };
    router.wrap(move |req, next| tap_request(state.clone(), req, next))
}

async fn tap_request(tap: RequestTap, mut req: Request, next: Next) -> Response {
    let line = format!("{} {}", req.method(), req.uri().path());
    let query = req.uri().query().map(str::to_string);
    let conn_id = req
        .extensions()
        .get::<crate::connection_id::ConnInfo>()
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
