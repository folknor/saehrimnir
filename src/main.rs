use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use saehrimnir::listener::serve_http;
use saehrimnir::lua::MockExit;
use saehrimnir::cli::Listener;
use saehrimnir::oauth::TokenStore;
use saehrimnir::request_log::{RequestLog, with_response_sink};
use saehrimnir::sentinel::ProtocolPort;
use saehrimnir::{
    caldav, carddav, cli, ews, gcal, gmail, graph, imap, people, routes, scenario, sentinel,
    shutdown, smtp, tls,
};
use tokio::sync::watch;

/// Hard budget on graceful drain after SIGTERM. Plan-2 acceptance #6
/// requires a clean shutdown within ~1 second.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(1);

/// One bound listener socket. `sentinel` is the readiness-file name it
/// is announced under, or `None` for a listener that binds and serves
/// but is deliberately not announced (EWS; see the binding table).
struct Bound {
    sentinel: Option<&'static str>,
    listener: tokio::net::TcpListener,
    addr: std::net::SocketAddr,
}

/// Spawn a serving future whose result only matters as "it ended", so
/// every listener's task drains through one list.
fn spawn_unit<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = fut.await;
    })
}

/// Bind `127.0.0.1:{port}` (0 = ephemeral) and report it on stderr.
async fn bind(
    tag: &str,
    port: u16,
    sentinel: Option<&'static str>,
) -> Result<Bound, Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
    let addr = listener.local_addr()?;
    eprintln!("saehrimnir: {tag} listening on {addr}");
    Ok(Bound {
        sentinel,
        listener,
        addr,
    })
}

/// Whether two output paths name the same file, seeing through `..`,
/// `.` and symlinked directories: each path's parent is canonicalized
/// (it must exist for us to write there anyway) and its file name
/// re-attached. Falls back to a literal comparison when a parent
/// cannot be resolved; the write that follows reports that error.
fn same_location(a: &std::path::Path, b: &std::path::Path) -> bool {
    fn resolve(p: &std::path::Path) -> Option<std::path::PathBuf> {
        let parent = p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        Some(std::fs::canonicalize(parent).ok()?.join(p.file_name()?))
    }
    match (resolve(a), resolve(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = cli::Args::parse();
    // Pinned before the fixture loads: relative timestamps resolve once,
    // against this or (absent) the process start.
    let anchor = args.time_anchor.unwrap_or_else(jiff::Timestamp::now);
    saehrimnir::timeutil::set_time_anchor(anchor).map_err(|e| format!("--time-anchor: {e}"))?;

    let scenario = scenario::load(&args.fixture).map_err(|e| format!("fixture: {e}"))?;
    if let Some(epoch) = args.uidvalidity_epoch {
        // Before the reset baseline is cloned, so a rewind keeps it.
        let mut f = scenario.fixture.write().expect("fixture lock poisoned");
        if !f.set_uidvalidity_epoch(epoch) {
            return Err(format!("--uidvalidity-epoch {epoch}: out of range").into());
        }
    }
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

    // Every listener binds here, in readiness-sentinel order (the
    // contract in reference/orchestration.md: JMAP IMAP SMTP GRAPH
    // GMAIL CALDAV CARDDAV PEOPLE GCAL always, then IMAPS when asked
    // for). A new listener is one line in this table plus its serving
    // arm below.
    //
    // CardDAV has its own port (its PROPFIND / REPORT shape is how a
    // client identifies it); People and Google Calendar are separate
    // hosts in real Google, so separate listeners here.
    //
    // EWS binds and serves but is deliberately NOT announced. Brokkr's
    // harness-side sentinel reader maps each line onto a protocol it
    // knows, and EWS is not one of them, so announcing it fails the run
    // before the test process starts. A harness run reaches EWS through
    // the co-mount on the Graph listener, which is the whole reason that
    // co-mount exists. Announce it only together with brokkr learning
    // the name.
    //
    // `--listeners` drops entries from this table: an unselected
    // listener is neither bound nor announced. JMAP is always bound
    // (control plane, OAuth, discovery, downloads live on it).
    let jmap = bind("jmap", args.jmap_port, Some("JMAP")).await?;
    let opt = async |l: Listener, tag: &str, port: u16, sentinel: Option<&'static str>| {
        if args.binds(l) {
            bind(tag, port, sentinel).await.map(Some)
        } else {
            Ok(None)
        }
    };
    let imap = opt(Listener::Imap, "imap", args.imap_port, Some("IMAP")).await?;
    let smtp = opt(Listener::Smtp, "smtp", args.smtp_port, Some("SMTP")).await?;
    let graph = opt(Listener::Graph, "graph", args.graph_port, Some("GRAPH")).await?;
    let gmail = opt(Listener::Gmail, "gmail", args.gmail_port, Some("GMAIL")).await?;
    let caldav = opt(Listener::Caldav, "caldav", args.caldav_port, Some("CALDAV")).await?;
    let carddav = opt(Listener::Carddav, "carddav", args.carddav_port, Some("CARDDAV")).await?;
    let people = opt(Listener::People, "people", args.people_port, Some("PEOPLE")).await?;
    let gcal = opt(Listener::Gcal, "gcal", args.gcal_port, Some("GCAL")).await?;
    let ews = opt(Listener::Ews, "ews", args.ews_port, None).await?;
    // Opt-in implicit-TLS IMAP listener; bound (and announced) only
    // when `--imaps-port` asked for it, so a harness whose reader does
    // not know the name never sees the line.
    let imaps = match args.imaps_port {
        Some(port) => Some(bind("imaps", port, Some("IMAPS")).await?),
        None => None,
    };
    // Opt-in HTTPS downloads listener. Never announced, like EWS: the
    // consumer (a client staging a Mail Drop file host) names the port
    // itself, and a sentinel reader that does not know the name would
    // reject the run.
    let files_tls = match args.files_tls_port {
        Some(port) => Some(bind("files-tls", port, None).await?),
        None => None,
    };

    // The one TLS identity every TLS-capable listener serves (SMTP and
    // IMAP STARTTLS, implicit-TLS IMAP, HTTPS downloads), with any
    // `--tls-san` names added. Generated and its certificate
    // published BEFORE the sentinel, so a harness that waits on
    // readiness can load the cert as a trust root. Failure is fatal: a
    // harness configured for TLS would otherwise fail later with a
    // far less legible handshake error.
    let tls_identity = tls::make_identity_with(&args.tls_sans).map_err(|e| format!("tls: {e}"))?;
    let tls_cert_path = args.tls_cert_path();
    if same_location(&tls_cert_path, &args.readiness_file) {
        // The sentinel would overwrite the cert, and readiness would
        // then claim a certificate that is no longer on disk.
        return Err(format!(
            "tls cert path {} is the readiness file; pass a different --tls-cert-out",
            tls_cert_path.display()
        )
        .into());
    }
    sentinel::write_atomic(&tls_cert_path, tls_identity.cert_pem.as_bytes())
        .await
        .map_err(|e| format!("tls cert {}: {e}", tls_cert_path.display()))?;
    eprintln!(
        "saehrimnir: tls certificate written: {}",
        tls_cert_path.display()
    );

    let ready: Vec<ProtocolPort> = std::iter::once(&jmap)
        .chain(
            [
                &imap, &smtp, &graph, &gmail, &caldav, &carddav, &people, &gcal, &ews, &imaps,
            ]
            .into_iter()
            .flatten(),
        )
    .filter_map(|b| {
        b.sentinel.map(|name| ProtocolPort {
            name,
            port: b.addr.port(),
        })
    })
    .collect();
    sentinel::write_ready(&args.readiness_file, &ready).await?;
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
    let base_url = format!("http://{}", jmap.addr);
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
        announce_barriers: saehrimnir::announce::Barriers::default(),
        cloud: saehrimnir::cloud::CloudStore::default(),
    };
    let jmap_state = routes::AppState {
        shared: shared.clone(),
        submission_log: smtp_log.clone(),
        base_url,
    };
    // The HTTPS downloads listener serves only `/files/...`, over the
    // same handles, so its requests land in the one request log.
    let files_tls_app = files_tls.as_ref().map(|_| {
        with_response_sink(
            saehrimnir::downloads::router(jmap_state.clone()),
            request_log.clone(),
            "files-tls",
        )
    });
    let app = with_response_sink(routes::router(jmap_state), request_log.clone(), "jmap");

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Every serving task, drained together under the one shutdown
    // budget.
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // JMAP server via axum + watch-driven graceful shutdown.
    tasks.push(spawn_unit(serve_http(
        jmap.listener,
        app,
        shutdown_rx.clone(),
    )));
    if let (Some(b), Some(app)) = (files_tls, files_tls_app) {
        tasks.push(spawn_unit(saehrimnir::listener::serve_https(
            b.listener,
            app,
            Arc::clone(&tls_identity.acceptor),
            shutdown_rx.clone(),
        )));
    }

    // IMAP servers: the plain listener (STARTTLS-capable) and, when
    // asked for, the implicit-TLS one. Both thread the optional Lua
    // dispatcher so reactive callbacks can fire.
    let imap_handles = imap::Handles {
        fixture: Arc::clone(&fixture),
        dispatcher: dispatcher.clone(),
        token_store: shared.token_store.clone(),
        request_log: request_log.clone(),
        latency: shared.latency.clone(),
        push: shared.push.clone(),
        tls: Some(Arc::clone(&tls_identity.acceptor)),
    };
    if let Some(b) = imap {
        tasks.push(spawn_unit(imap::serve(
            b.listener,
            imap_handles.clone(),
            imap::Transport::Plain,
            shutdown_rx.clone(),
        )));
    }
    if let Some(b) = imaps {
        tasks.push(spawn_unit(imap::serve(
            b.listener,
            imap_handles,
            imap::Transport::ImplicitTls,
            shutdown_rx.clone(),
        )));
    }

    // SMTP server. The submission log is the same handle exposed to
    // the JMAP HTTP router above, so harness scripts can read
    // captured submissions via `GET /test/smtp/submissions`.
    if let Some(b) = smtp {
        tasks.push(spawn_unit(smtp::serve(
            b.listener,
            smtp_log.clone(),
            dispatcher.clone(),
            Arc::clone(&fixture),
            shared.token_store.clone(),
            Some(Arc::clone(&tls_identity.acceptor)),
            request_log.clone(),
            shared.latency.clone(),
            shared.push.clone(),
            shutdown_rx.clone(),
        )));
    }
    // The HTTP listeners. Each is its module's router, wrapped in the
    // response-status sink (tagged by listener), served under the shared
    // graceful-shutdown watch, all over the same `SharedHandles` so the
    // request log, latency knob and fixture image are the ones every
    // other listener sees.
    //
    // Graph: the EWS / Autodiscover routes are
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
    //
    // EWS on its own listener advertises that socket's base URL as the
    // Autodiscover ExternalEwsUrl.
    let ews_app = |base: std::net::SocketAddr| {
        ews::router(ews::AppState {
            shared: shared.clone(),
            base_url: format!("http://{base}"),
        })
    };
    // Graph and Gmail also host cloud uploads (OneDrive, Google Drive),
    // whose session URLs must name the listener's own origin: each mount
    // carries its bound address as the `MountBase` those URLs are built
    // from, never the request Host header.
    let mount_base = |addr: std::net::SocketAddr| {
        axum::Extension(saehrimnir::cloud::MountBase(format!("http://{addr}")))
    };
    // Each router is built only for a bound listener (`--listeners`).
    let http: Vec<(Bound, &str, axum::Router)> = [
        graph.map(|b| {
            let app = graph::router(graph::AppState {
                shared: shared.clone(),
            })
            .merge(ews_app(b.addr))
            .layer(mount_base(b.addr));
            (b, "graph", app)
        }),
        gmail.map(|b| {
            let app = gmail::router(gmail::AppState {
                shared: shared.clone(),
            })
            .layer(mount_base(b.addr));
            (b, "gmail", app)
        }),
        caldav.map(|b| {
            let app = caldav::router(caldav::AppState {
                shared: shared.clone(),
            });
            (b, "caldav", app)
        }),
        carddav.map(|b| {
            let app = carddav::router(carddav::AppState {
                shared: shared.clone(),
            });
            (b, "carddav", app)
        }),
        people.map(|b| {
            let app = people::router(people::AppState {
                shared: shared.clone(),
            });
            (b, "people", app)
        }),
        gcal.map(|b| {
            let app = gcal::router(gcal::AppState {
                shared: shared.clone(),
            });
            (b, "gcal", app)
        }),
        ews.map(|b| {
            let app = ews_app(b.addr);
            (b, "ews", app)
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    for (bound, tag, app) in http {
        tasks.push(spawn_unit(serve_http(
            bound.listener,
            with_response_sink(app, request_log.clone(), tag),
            shutdown_rx.clone(),
        )));
    }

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
        for t in tasks {
            let _ = t.await;
        }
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
