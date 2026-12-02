use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use saehrimnir::lua::MockExit;
use saehrimnir::oauth::TokenStore;
use saehrimnir::request_log::{RequestLog, with_response_sink};
use saehrimnir::sentinel::ProtocolPort;
use saehrimnir::{
    caldav, carddav, cli, gmail, graph, imap, routes, scenario, sentinel, shutdown, smtp, tls,
};
use tokio::sync::watch;

/// Hard budget on graceful drain after SIGTERM. Plan-2 acceptance #6
/// requires a clean shutdown within ~1 second.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(1);

/// Serve one HTTP listener with per-connection ids (`ConnInfo`) until
/// the shutdown watch flips to `true`.
async fn serve_http(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<saehrimnir::connection_id::ConnInfo>(),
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = cli::Args::parse();

    let scenario = scenario::load(&args.fixture).map_err(|e| format!("fixture: {e}"))?;
    {
        let f = scenario.fixture.read().expect("fixture lock poisoned");
        eprintln!(
            "saehrimnir: fixture {:?} loaded ({} mailboxes, {} emails, dispatcher: {})",
            f.name,
            f.mailboxes.len(),
            f.emails.len(),
            if scenario.dispatcher.is_some() {
                "yes"
            } else {
                "no"
            },
        );
    }
    let fixture = Arc::clone(&scenario.fixture);
    let dispatcher = scenario.dispatcher.clone();

    // JMAP listener.
    let jmap_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.jmap_port)).await?;
    let jmap_addr = jmap_listener.local_addr()?;
    eprintln!("saehrimnir: jmap listening on {jmap_addr}");

    // IMAP listener.
    let imap_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.imap_port)).await?;
    let imap_addr = imap_listener.local_addr()?;
    eprintln!("saehrimnir: imap listening on {imap_addr}");

    // SMTP listener.
    let smtp_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.smtp_port)).await?;
    let smtp_addr = smtp_listener.local_addr()?;
    eprintln!("saehrimnir: smtp listening on {smtp_addr}");

    // Microsoft Graph listener.
    let graph_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.graph_port)).await?;
    let graph_addr = graph_listener.local_addr()?;
    eprintln!("saehrimnir: graph listening on {graph_addr}");

    // Gmail listener.
    let gmail_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.gmail_port)).await?;
    let gmail_addr = gmail_listener.local_addr()?;
    eprintln!("saehrimnir: gmail listening on {gmail_addr}");

    // CalDAV listener.
    let caldav_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.caldav_port)).await?;
    let caldav_addr = caldav_listener.local_addr()?;
    eprintln!("saehrimnir: caldav listening on {caldav_addr}");

    // CardDAV listener (sibling to CalDAV; own port because CardDAV
    // uses the non-standard PROPFIND / REPORT verbs and clients
    // identify it by its DAV-namespaced response shape).
    let carddav_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.carddav_port)).await?;
    let carddav_addr = carddav_listener.local_addr()?;
    eprintln!("saehrimnir: carddav listening on {carddav_addr}");

    // Google People API listener (sibling to Gmail; real People API
    // lives on a different host).
    let people_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.people_port)).await?;
    let people_addr = people_listener.local_addr()?;
    eprintln!("saehrimnir: people listening on {people_addr}");

    // Google Calendar listener (sibling to Gmail; real Google
    // Calendar shares the googleapis.com host but is prefixed by
    // /calendar/v3 - separate listener keeps the protocol
    // separation clean).
    let gcal_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.gcal_port)).await?;
    let gcal_addr = gcal_listener.local_addr()?;
    eprintln!("saehrimnir: gcal listening on {gcal_addr}");

    // Exchange Web Services (EWS) SOAP + Autodiscover listener. Own
    // port; the Autodiscover response advertises this socket's
    // ExternalEwsUrl so a client that autodiscovers binds back here.
    let ews_listener =
        tokio::net::TcpListener::bind(format!("127.0.0.1:{}", args.ews_port)).await?;
    let ews_addr = ews_listener.local_addr()?;
    eprintln!("saehrimnir: ews listening on {ews_addr}");

    sentinel::write_ready(
        &args.readiness_file,
        &[
            ProtocolPort {
                name: "JMAP",
                port: jmap_addr.port(),
            },
            ProtocolPort {
                name: "IMAP",
                port: imap_addr.port(),
            },
            ProtocolPort {
                name: "SMTP",
                port: smtp_addr.port(),
            },
            ProtocolPort {
                name: "GRAPH",
                port: graph_addr.port(),
            },
            ProtocolPort {
                name: "GMAIL",
                port: gmail_addr.port(),
            },
            ProtocolPort {
                name: "CALDAV",
                port: caldav_addr.port(),
            },
            ProtocolPort {
                name: "CARDDAV",
                port: carddav_addr.port(),
            },
            ProtocolPort {
                name: "PEOPLE",
                port: people_addr.port(),
            },
            ProtocolPort {
                name: "GCAL",
                port: gcal_addr.port(),
            },
            // Deliberately no EWS line. Brokkr's harness-side sentinel
            // reader maps each line onto a protocol it knows, and EWS is
            // not one of them, so announcing it fails the run before the
            // test process starts. The listener above still binds and
            // serves; a harness run reaches the EWS surface through the
            // co-mount on the Graph listener, which is the whole reason
            // that co-mount exists. Add the line back only together with
            // brokkr learning the name.
        ],
    )
    .await?;
    eprintln!(
        "saehrimnir: readiness sentinel written: {}",
        args.readiness_file.display()
    );

    // SMTP submission log. Shared between the SMTP listener (writer)
    // and the JMAP HTTP router (reader, via the test-only
    // `/test/smtp/submissions` route). Process-scoped: cleared on
    // restart, otherwise grows for the life of the binary.
    let smtp_log = smtp::SubmissionLog::new();

    // Cross-protocol request log. Cloned into every protocol layer
    // so a single `GET /test/requests` snapshot covers everything.
    // Mirrored to a JSON Lines file (default: beside the readiness
    // file, i.e. inside the consumer's per-run artefact dir) so a
    // failed run's artefacts show what was asked and what 404d, even
    // when the mock is killed. A file that cannot be created is
    // reported and skipped, never fatal.
    let request_log = match args.request_log_path() {
        Some(path) => match saehrimnir::request_log::FileSink::create(&path) {
            Ok(sink) => {
                eprintln!("saehrimnir: request log streaming to {}", path.display());
                RequestLog::with_sink(Arc::new(sink))
            }
            Err(e) => {
                eprintln!(
                    "saehrimnir: request log file {} not written: {e}",
                    path.display()
                );
                RequestLog::new()
            }
        },
        None => RequestLog::new(),
    };

    // OAuth token store. Cloned into every HTTP-based listener so
    // bearer enforcement (when the fixture asks for it) sees the
    // same active set as `/oauth/token` minted into.
    let token_store = TokenStore::new();

    // Base URL advertised in the JMAP session resource. Derived
    // from the actually-bound JMAP socket so the apiUrl /
    // downloadUrl / etc. point at this process; we do not trust
    // the inbound Host header. main.rs binds 127.0.0.1, so the
    // string ends up shaped like "http://127.0.0.1:NNNN".
    let base_url = format!("http://{jmap_addr}");
    // Post-load baseline used by `POST /test/fixture/reset` to
    // rewind the fixture image. Cloned once before any handler
    // can mutate. The Arc keeps SharedHandles cheap to clone.
    let baseline = Arc::new(fixture.read().expect("fixture lock poisoned").clone());
    let shared = saehrimnir::shared::SharedHandles {
        fixture: Arc::clone(&fixture),
        baseline,
        change_cursor: Arc::new(std::sync::Mutex::new(0)),
        dispatcher: dispatcher.clone(),
        request_log: request_log.clone(),
        token_store: token_store.clone(),
        latency: saehrimnir::latency::LatencyKnob::new(),
        push: saehrimnir::push::PushHub::new(),
        open_fault: saehrimnir::open_fault::OpenFault::new(),
        announce_counts: saehrimnir::announce::AnnounceCounters::default(),
    };
    let app = with_response_sink(
        routes::router(routes::AppState {
            shared: shared.clone(),
            submission_log: smtp_log.clone(),
            base_url,
        }),
        request_log.clone(),
        "jmap",
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // JMAP server via axum + watch-driven graceful shutdown.
    let jmap_task = tokio::spawn(serve_http(jmap_listener, app, shutdown_rx.clone()));

    // IMAP server. Threads the optional Lua dispatcher so reactive
    // callbacks (currently UID FETCH) can fire.
    let imap_shutdown_rx = shutdown_rx.clone();
    let imap_fixture = Arc::clone(&fixture);
    let imap_dispatcher = dispatcher.clone();
    let imap_request_log = request_log.clone();
    let imap_latency = shared.latency.clone();
    let imap_token_store = shared.token_store.clone();
    let imap_push = shared.push.clone();
    let imap_task = tokio::spawn(async move {
        imap::serve(
            imap_listener,
            imap_fixture,
            imap_dispatcher,
            imap_token_store,
            imap_request_log,
            imap_latency,
            imap_push,
            imap_shutdown_rx,
        )
        .await
    });

    // SMTP server. The submission log is the same handle exposed to
    // the JMAP HTTP router above, so harness scripts can read
    // captured submissions via `GET /test/smtp/submissions`.
    let smtp_shutdown_rx = shutdown_rx.clone();
    let smtp_log_clone = smtp_log.clone();
    let smtp_dispatcher = dispatcher.clone();
    let smtp_tls = match tls::make_acceptor() {
        Ok(a) => Some(Arc::new(a)),
        Err(e) => {
            eprintln!("saehrimnir: STARTTLS disabled - cert generation failed: {e}");
            None
        }
    };
    let smtp_request_log = request_log.clone();
    let smtp_latency = shared.latency.clone();
    let smtp_fixture = Arc::clone(&fixture);
    let smtp_token_store = shared.token_store.clone();
    let smtp_task = tokio::spawn(async move {
        smtp::serve(
            smtp_listener,
            smtp_log_clone,
            smtp_dispatcher,
            smtp_fixture,
            smtp_token_store,
            smtp_tls,
            smtp_request_log,
            smtp_latency,
            smtp_shutdown_rx,
        )
        .await
    });
    // Microsoft Graph server. The EWS / Autodiscover routes are
    // co-mounted here in addition to their own listener below: the
    // harness that drives this mock injects a fixed set of endpoint
    // environment variables into the process under test and has no
    // EWS slot, so without this a harness run cannot reach the EWS
    // surface at all. The two mounts are independent routers over the
    // same `SharedHandles`, each with its own `base_url`, so the
    // Autodiscover URLs a request gets back point at the listener it
    // arrived on. The merge is safe because the EWS router declares no
    // fallback of its own (axum panics when merging two routers that
    // both set one) and its three paths do not collide with any Graph
    // route. The merged routes land OUTSIDE Graph's bearer and
    // request-log layers (those wrap only what `graph::router` built),
    // which is why `ews::router` carries its own bearer layer: under
    // `[oauth] enforce` both mounts refuse a token-less request.
    // The response-status sink is applied to the merged router, so it
    // covers the co-mounted EWS routes too (tagged `graph`: the tag
    // names the listener, the path tells the two surfaces apart).
    let graph_app = graph::router(graph::AppState {
        shared: shared.clone(),
    })
    .merge(saehrimnir::ews::router(saehrimnir::ews::AppState {
        shared: shared.clone(),
        base_url: format!("http://{graph_addr}"),
    }));
    let graph_task = tokio::spawn(serve_http(
        graph_listener,
        with_response_sink(graph_app, request_log.clone(), "graph"),
        shutdown_rx.clone(),
    ));

    // Every remaining HTTP listener is served the same way: the
    // module's router, wrapped in the response-status sink, under the
    // shared graceful-shutdown watch. They all reuse the same
    // `SharedHandles`, so the request log, latency knob, and fixture
    // image are the ones the other listeners see.
    let gmail_task = tokio::spawn(serve_http(
        gmail_listener,
        with_response_sink(
            gmail::router(gmail::AppState {
                shared: shared.clone(),
            }),
            request_log.clone(),
            "gmail",
        ),
        shutdown_rx.clone(),
    ));
    let caldav_task = tokio::spawn(serve_http(
        caldav_listener,
        with_response_sink(
            caldav::router(caldav::AppState {
                shared: shared.clone(),
            }),
            request_log.clone(),
            "caldav",
        ),
        shutdown_rx.clone(),
    ));
    let carddav_task = tokio::spawn(serve_http(
        carddav_listener,
        with_response_sink(
            carddav::router(carddav::AppState {
                shared: shared.clone(),
            }),
            request_log.clone(),
            "carddav",
        ),
        shutdown_rx.clone(),
    ));
    let people_task = tokio::spawn(serve_http(
        people_listener,
        with_response_sink(
            saehrimnir::people::router(saehrimnir::people::AppState {
                shared: shared.clone(),
            }),
            request_log.clone(),
            "people",
        ),
        shutdown_rx.clone(),
    ));
    let gcal_task = tokio::spawn(serve_http(
        gcal_listener,
        with_response_sink(
            saehrimnir::gcal::router(saehrimnir::gcal::AppState {
                shared: shared.clone(),
            }),
            request_log.clone(),
            "gcal",
        ),
        shutdown_rx.clone(),
    ));
    // Exchange Web Services (EWS) server. The Autodiscover response
    // advertises this listener's own base URL as the ExternalEwsUrl.
    let ews_task = tokio::spawn(serve_http(
        ews_listener,
        with_response_sink(
            saehrimnir::ews::router(saehrimnir::ews::AppState {
                shared,
                base_url: format!("http://{ews_addr}"),
            }),
            request_log.clone(),
            "ews",
        ),
        shutdown_rx.clone(),
    ));

    // Race the OS signal handler against any mock_done()/mock_fail()
    // signal raised by a Lua scenario. If the dispatcher is absent
    // (TOML fixture or no mock_* call) the mock-exit branch resolves
    // never, so we fall through to the signal path normally.
    let mock_exit_dispatcher = dispatcher.clone();
    let mock_exit_fut = async move {
        match mock_exit_dispatcher {
            Some(d) => d.wait_for_exit().await,
            None => std::future::pending::<MockExit>().await,
        }
    };
    tokio::pin!(mock_exit_fut);

    let mock_exit: Option<MockExit> = tokio::select! {
        _ = shutdown::wait_for_signal() => {
            eprintln!("saehrimnir: shutdown signal received, draining (budget {SHUTDOWN_BUDGET:?})");
            None
        }
        exit = &mut mock_exit_fut => {
            match &exit {
                MockExit::Done => {
                    eprintln!("saehrimnir: mock_done() raised, draining (budget {SHUTDOWN_BUDGET:?})");
                }
                MockExit::Fail(reason) => {
                    eprintln!("saehrimnir: mock_fail({reason:?}) raised, draining (budget {SHUTDOWN_BUDGET:?})");
                }
            }
            Some(exit)
        }
    };
    let _ = shutdown_tx.send(true);

    let drain = async move {
        let _ = jmap_task.await;
        let _ = imap_task.await;
        let _ = smtp_task.await;
        let _ = graph_task.await;
        let _ = gmail_task.await;
        let _ = caldav_task.await;
        let _ = carddav_task.await;
        let _ = people_task.await;
        let _ = gcal_task.await;
        let _ = ews_task.await;
    };
    match tokio::time::timeout(SHUTDOWN_BUDGET, drain).await {
        Ok(()) => eprintln!("saehrimnir: clean shutdown"),
        Err(_) => eprintln!("saehrimnir: shutdown budget exceeded, exiting"),
    }
    match mock_exit {
        Some(MockExit::Fail(reason)) => Err(format!("scenario mock_fail: {reason}").into()),
        _ => Ok(()),
    }
}
