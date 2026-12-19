//! Shared process handles used by the protocol routers.
//!
//! Each router keeps its own state type for protocol-specific fields and
//! shares the live fixture, callback dispatcher and process services here.
//!
//! # Locking contract
//!
//! One fixture per process, behind [`FixtureHandle`]. Its read and write
//! guards protect the live image with a single `RwLock`. A writer takes
//! the publication mutex first, and keeps it through push fan-out after
//! releasing the fixture lock, so snapshots reach the
//! [`PushHub`] in commit order without holding the fixture lock while
//! publishing. Guards are never held across `.await` or Lua dispatcher
//! callbacks. A publication panic happens after the fixture has committed
//! and must not poison it, hence the publication mutex is recovered from
//! poisoning while the fixture lock reports failed mutations.
//!
//! [`SharedHandles`] bundles the volatile process handles (request log,
//! token store, latency knob, push hub, announce counters, cloud store)
//! plus the immutable post-load `baseline` that
//! `POST /test/fixture/reset` rewinds to.

use std::ops::{Deref, DerefMut};
use std::sync::{
    Arc, LockResult, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};

use crate::fixture::Fixture;
use crate::latency::LatencyKnob;
use crate::lua::Dispatcher;
use crate::oauth::TokenStore;
use crate::open_fault::OpenFault;
use crate::push::PushHub;
use crate::request_log::RequestLog;

/// The live fixture and its publication boundary. Writers take the
/// publication mutex first. They release the fixture lock before publishing
/// and keep the publication mutex until the hub has accepted every snapshot.
pub type FixtureHandle = Arc<FixtureLock>;

pub struct FixtureLock {
    fixture: RwLock<Fixture>,
    publication: Mutex<()>,
    push: PushHub,
}

impl FixtureLock {
    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, Fixture>> {
        self.fixture.read()
    }

    pub fn write(&self) -> LockResult<FixtureWriteGuard<'_>> {
        // The fixture lock reports failed mutations. A publication panic
        // happens after the fixture has committed and must not poison it.
        let publication = self
            .publication
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (mut fixture, poisoned) = match self.fixture.write() {
            Ok(fixture) => (fixture, false),
            Err(error) => (error.into_inner(), true),
        };
        fixture.account_logs.pending_pushes = Some(Vec::new());
        let guard = FixtureWriteGuard {
            fixture: Some(fixture),
            _publication: publication,
            push: &self.push,
        };
        if poisoned {
            Err(PoisonError::new(guard))
        } else {
            Ok(guard)
        }
    }

    pub fn push(&self) -> &PushHub {
        &self.push
    }
}

/// Releases the fixture before forwarding snapshots. Neither the guard
/// nor push publication runs across an await or a Lua callback.
pub struct FixtureWriteGuard<'a> {
    fixture: Option<RwLockWriteGuard<'a, Fixture>>,
    _publication: MutexGuard<'a, ()>,
    push: &'a PushHub,
}

impl Deref for FixtureWriteGuard<'_> {
    type Target = Fixture;

    fn deref(&self) -> &Fixture {
        self.fixture.as_deref().expect("fixture guard released")
    }
}

impl DerefMut for FixtureWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Fixture {
        self.fixture.as_deref_mut().expect("fixture guard released")
    }
}

impl Drop for FixtureWriteGuard<'_> {
    fn drop(&mut self) {
        let mut fixture = self.fixture.take().expect("fixture guard released");
        let pushes = fixture.account_logs.pending_pushes.take();
        drop(fixture);
        if let Some(pushes) = pushes
            && !std::thread::panicking()
        {
            self.push.emit_state_advance(&pushes);
        }
    }
}

pub fn handle(mut fixture: Fixture) -> FixtureHandle {
    fixture.observed.ews = Some(crate::push::ews::MailState::new(&fixture));
    Arc::new(FixtureLock {
        fixture: RwLock::new(fixture),
        publication: Mutex::new(()),
        push: PushHub::new(),
    })
}

#[derive(Clone)]
pub struct SharedHandles {
    pub fixture: FixtureHandle,
    /// Immutable post-load snapshot of the fixture. Cloned once at
    /// startup and held behind an `Arc` so cloning the handle bag
    /// is still a pointer bump. `POST /test/fixture/reset` rewinds
    /// `fixture` to this image so a harness can re-run the same
    /// `[[change]]` script in one process.
    pub baseline: Arc<Fixture>,
    /// Cursor over `Fixture::change_script`. Advanced by
    /// `POST /test/fixture/step`; reset to 0 by
    /// `POST /test/fixture/reset`. Process-scoped; never
    /// persisted.
    pub change_cursor: Arc<Mutex<usize>>,
    pub dispatcher: Option<Arc<Dispatcher>>,
    pub request_log: RequestLog,
    pub token_store: TokenStore,
    /// Per-protocol latency knob. Each protocol's dispatch entry
    /// calls `latency.sleep_for("<protocol>").await` once per
    /// command before doing real work; the global knob applies on
    /// top of any per-protocol setting. Defaults to all-zero so
    /// fixtures that don't drive `POST /test/latency` see no
    /// delay.
    pub latency: LatencyKnob,
    /// Provider push hub: the shared registry behind the JMAP
    /// WebSocket, Gmail Pub/Sub, and Graph webhook surfaces. Cloning
    /// is an `Arc` bump. The fixture handle publishes transition snapshots
    /// to the same hub the subscribe endpoints register with.
    pub push: PushHub,
    /// Forced JMAP session-open failure knob. Armed / cleared over the
    /// `/test/jmap/fail-open` control plane; the `session` handler
    /// consumes one attempt from it before serving the session
    /// resource so a harness can drive a consumer's account-reopen
    /// budget to exhaustion. Defaults to disarmed. Cleared by
    /// `POST /test/fixture/reset`. See `crate::open_fault`.
    pub open_fault: OpenFault,
    /// Per-trigger match counts for the fixture's announce triggers.
    /// Process-volatile; cleared by `POST /test/fixture/reset`. See
    /// `crate::announce`.
    pub announce_counts: crate::announce::AnnounceCounters,
    /// Pending request holds and process-wide correlation ids.
    pub announce_barriers: crate::announce::Barriers,
    /// Cloud attachment uploads (OneDrive on Graph, Google Drive on the
    /// Gmail listener). Process-volatile; entries cleared by
    /// `POST /test/fixture/reset`, id counters never rewound. See
    /// `crate::cloud`.
    pub cloud: crate::cloud::CloudStore,
}

impl SharedHandles {
    /// Capture the loaded fixture as the reset baseline and create its live handle.
    /// Clone these handles for every router serving the same fixture.
    pub fn for_test(fixture: Fixture) -> Self {
        let fixture = handle(fixture);
        let baseline = Arc::new(fixture.read().expect("fixture lock poisoned").clone());
        let push = fixture.push().clone();
        Self {
            fixture,
            baseline,
            change_cursor: Arc::new(Mutex::new(0)),
            dispatcher: None,
            request_log: RequestLog::default(),
            token_store: TokenStore::default(),
            latency: LatencyKnob::default(),
            push,
            open_fault: OpenFault::default(),
            announce_counts: crate::announce::AnnounceCounters::default(),
            announce_barriers: crate::announce::Barriers::default(),
            cloud: crate::cloud::CloudStore::default(),
        }
    }

    /// Builder helper: replace the request log handle and return
    /// `self`. Lets a test do
    /// `SharedHandles::for_test(fix).with_request_log(log.clone())`.
    pub fn with_request_log(mut self, log: RequestLog) -> Self {
        self.request_log = log;
        self
    }

    /// Builder helper: attach a dispatcher.
    pub fn with_dispatcher(mut self, dispatcher: Arc<Dispatcher>) -> Self {
        self.dispatcher = Some(dispatcher);
        self
    }

    /// Builder helper: replace the token store handle.
    pub fn with_token_store(mut self, store: TokenStore) -> Self {
        self.token_store = store;
        self
    }
}
