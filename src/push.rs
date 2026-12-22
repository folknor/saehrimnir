//! Provider push surfaces (JMAP WebSocket / Gmail Pub/Sub / Graph
//! webhooks).
//!
//! Sæhrimnir's read + delta surfaces are pull-only: a client polls
//! `Email/changes`, `history.list`, `messages/delta`. Real providers
//! also *push* - they tell the client "your state moved, come fetch"
//! over a side channel. [`PushHub`] is the side-channel hub. It is
//! cloned into every HTTP `AppState` via [`crate::shared::SharedHandles`]
//! so the client-facing subscribe endpoints (JMAP `/jmap/ws`, Gmail
//! `users.watch` / `users.stop`, Graph `POST /subscriptions`) and the
//! emission trigger all share one registry.
//!
//! ## Trigger
//!
//! Every recorded account transition supplies a push snapshot. The live
//! fixture write guard releases the fixture lock and hands the snapshots to
//! the hub in commit order. A mutation on account B never pushes account A.
//! `Fixture::record_transition` stages one snapshot ([`AccountPush`]) per
//! account log that advances on a live write; direct protocol writes,
//! fixture steps, raw mail deliveries and SMTP Sent filing all use that
//! same boundary. The announce path arms its hold before the guard
//! releases (see [`crate::announce`]). Graph and Gmail HTTP delivery runs
//! in tasks after dispatch, asynchronously. The locking contract is in
//! [`crate::shared`].
//!
//! ## Subscription lifetime
//!
//! Subscriptions (Graph), watches (Gmail), WebSocket and IMAP IDLE
//! listeners are process-volatile registry state, not fixture-backed, so
//! they record no change-log transition. `POST /test/fixture/reset`
//! clears the logs, sinks, watches and subscriptions, but keeps live
//! WebSocket registrations so a connected client's socket survives.
//!
//! ## IMAP IDLE
//!
//! A connection parked on `IDLE` registers a payload-free waiter; on a
//! wake it diffs its selected mailbox against the session's view and
//! emits the unsolicited responses itself (see `src/imap.rs`). IDLE has no
//! observability log of its own; assert through a live IMAP connection.
//!
//! ## Graph namespaces
//!
//! Each Graph subscription's `resource` classifies into a
//! [`PushNamespace`]. `Shared` (`users/{id}/...`) also binds the
//! subscription to that principal's account rather than the bearer's.
//! `Public` resources have no owning account or state token, so they are
//! skipped individually at fan-out (personal / shared subscriptions on
//! the same account still fire) and the skip is recorded on
//! `GET /test/push/graph/excluded`. Graph and EWS streaming push read the
//! same committed message memberships at both ends of a transition.
//!
//! ## Wire contracts (real, so a real client consumes them unchanged)
//!
//! - **JMAP** (RFC 8620 §7.1 `StateChange` over the RFC 8887 WebSocket
//!   channel): a `{ "@type": "StateChange", "changed": { <accountId>:
//!   { "Email": <state>, "Mailbox": <state>, ... } } }` text frame to
//!   every WebSocket registered for that account.
//! - **Gmail** (Cloud Pub/Sub push): a Pub/Sub push envelope
//!   `{ "message": { "data": base64({ emailAddress, historyId }), ... },
//!   "subscription": ... }` published onto the in-memory Pub/Sub sink
//!   (and POSTed to a registered push endpoint when one is set). Fires
//!   only for an account with an active `users.watch`.
//! - **Graph** (change notifications): a `{ "value": [ { subscriptionId,
//!   changeType, resource, resourceData, clientState, ... } ] }` body
//!   POSTed to the subscription's stored loopback `notificationUrl`,
//!   carrying the stored `clientState`. Fires when a committed change
//!   matches the subscription's account, collection and change type.
//!
//! ## Observability
//!
//! Every emitted JMAP frame and Graph notification is also appended to
//! an in-memory log, and every Pub/Sub message to the sink, so harness
//! scripts (and the integration tests) can assert "push fired" over the
//! `/test/push/*` + `/test/gmail/pubsub/*` admin routes without holding
//! a live socket open. Live transport (WebSocket send, loopback POST)
//! happens alongside the log write for a real client.

pub(crate) mod ews;
pub use ews::EwsEvent;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::fixture::{Presence, RecordKind};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// Deterministic stand-in for Pub/Sub's wall-clock `publishTime`. Real
/// Pub/Sub stamps the publish instant; the mock pins it so rendered
/// envelopes stay byte-stable across runs. Tests assert on the decoded
/// `data` payload, never on this field.
const PUBLISH_TIME: &str = "2026-01-01T00:00:00Z";

/// Per-account snapshot the fixture write guard hands to the push hub.
/// Captured by the transition recorder under the fixture guard, so
/// the hub never needs to re-lock the fixture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPush {
    /// The account whose state advanced.
    pub account_id: String,
    /// The account's email address (Gmail Pub/Sub `emailAddress`).
    pub email_address: String,
    /// The account's new state token (`Fixture::state_for`).
    pub state: String,
    /// The account's new Gmail `historyId` (`Fixture::gmail_history_id`).
    pub history_id: u64,
    /// One label set per Gmail history change in this account. An empty
    /// outer vector means the transition produces no Gmail history.
    pub gmail_change_labels: Vec<Vec<String>>,
    /// Whether JMAP `StateChange` includes `CalendarEvent`: the account
    /// lists a calendar or this transition changed its visible events.
    pub has_calendars: bool,
    /// Whether the account owns contact folders (gates `ContactCard`).
    pub has_contacts: bool,
    /// Committed changes visible to Graph subscriptions for this account.
    pub(crate) graph_changes: Vec<Presence>,
    /// Folder-scoped EWS events captured at this transition boundary.
    pub ews_events: Vec<EwsEvent>,
}

/// A live JMAP WebSocket push registration.
struct JmapListener {
    account_id: String,
    tx: mpsc::UnboundedSender<String>,
}

/// A live IMAP `IDLE` registration. The IMAP connection parks in
/// `IDLE` on a selected mailbox and waits for a wake; on each wake it
/// re-reads the fixture and emits the unsolicited untagged responses
/// (`* n EXISTS` / `* n EXPUNGE` / `* n RECENT`) for whatever moved.
/// The wake carries no payload - the idling connection already knows
/// its selected mailbox and recomputes the diff itself, which keeps
/// this hub free of any IMAP wire knowledge and robust to coalesced
/// wakes (two mutations before the connection drains the channel still
/// produce one correct diff).
struct ImapIdleListener {
    account_id: String,
    tx: mpsc::UnboundedSender<()>,
}

/// A Gmail `users.watch` registration. Stored per account.
#[derive(Debug, Clone)]
pub struct GmailWatch {
    pub account_id: String,
    pub topic_name: String,
    pub label_ids: Vec<String>,
    pub exclude_labels: bool,
}

/// Which namespace a subscribed resource lives in.
///
/// A consumer syncing an Exchange-shaped account holds three kinds of
/// resource at once: its own mailbox, mailboxes other principals have
/// shared with it, and the org-wide public-folder tree. The first two
/// are per-account and push-bearing; the third is not owned by any
/// account and real Graph refuses to subscribe to it. The mock keeps
/// that distinction explicit rather than implicit so a consumer can
/// assert that a public-folder resource is *excluded* from the
/// subscription set it fans a state advance out to, instead of
/// silently poisoning the personal subscriptions alongside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushNamespace {
    /// The authenticated account's own mailbox (`me/...`).
    Personal,
    /// Another principal's mailbox (`users/{id}/...`).
    Shared,
    /// The org-wide public-folder tree. Not push-bearing.
    Public,
}

impl PushNamespace {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Shared => "shared",
            Self::Public => "public",
        }
    }

    /// Whether a state advance fans out to a subscription in this
    /// namespace. Public folders are org-wide, carry no per-account
    /// state token, and have no owning account whose log could
    /// advance - so they never emit.
    pub fn emits(self) -> bool {
        !matches!(self, Self::Public)
    }
}

/// Public resource spellings accepted by the exclusion diagnostic.
pub(crate) fn is_public_resource(resource: &str) -> bool {
    let lower = resource.trim_start_matches('/').to_ascii_lowercase();
    lower.starts_with("publicfolders")
        || lower.starts_with("publicfolderroot")
        || lower.contains("/publicfolders")
}

#[derive(Debug, Clone)]
pub(crate) enum GraphCollection {
    Messages,
    FolderMessages(String),
    Events,
    Contacts,
    Public,
}

impl GraphCollection {
    fn wire_kind(&self) -> Option<(RecordKind, &'static str)> {
        match self {
            Self::Messages | Self::FolderMessages(_) => Some((RecordKind::GraphMessage, "Message")),
            Self::Events => Some((RecordKind::Event, "Event")),
            Self::Contacts => Some((RecordKind::Contact, "Contact")),
            Self::Public => None,
        }
    }

    fn path(&self) -> &'static str {
        match self {
            Self::Messages | Self::FolderMessages(_) => "messages",
            Self::Events => "events",
            Self::Contacts => "contacts",
            Self::Public => "publicFolders",
        }
    }

    fn change_type(&self, change: &Presence) -> Option<&'static str> {
        let (kind, _) = self.wire_kind()?;
        if kind != change.kind {
            return None;
        }
        let present = |end: &Option<crate::fixture::Placement>| {
            end.as_ref().is_some_and(|place| match self {
                Self::FolderMessages(folder) => place.in_container(folder),
                _ => true,
            })
        };
        match (present(&change.before), present(&change.after)) {
            (false, true) => Some("created"),
            (true, false) => Some("deleted"),
            (true, true) => Some("updated"),
            (false, false) => None,
        }
    }
}

/// A Graph `POST /subscriptions` registration.
#[derive(Debug, Clone)]
pub(crate) struct GraphSubscription {
    pub id: String,
    pub account_id: String,
    pub resource: String,
    pub change_type: String,
    pub client_state: Option<String>,
    pub notification_url: String,
    pub expiration: String,
    pub collection: GraphCollection,
    pub namespace: PushNamespace,
}

struct Inner {
    gmail_quirks: crate::gmail::Quirks,
    /// Monotonic id source for minted ids (Pub/Sub messageId, Graph
    /// subscription id). Process-scoped; deterministic per call order.
    seq: AtomicU64,
    jmap_ws: Mutex<Vec<JmapListener>>,
    imap_idle: Mutex<Vec<ImapIdleListener>>,
    jmap_log: Mutex<Vec<Value>>,
    gmail_watches: Mutex<HashMap<String, GmailWatch>>,
    /// account_id -> loopback URL a Pub/Sub push is delivered to (real
    /// Pub/Sub delivers to the subscription's push endpoint, configured
    /// out-of-band; the harness registers it here).
    gmail_push_endpoints: Mutex<HashMap<String, String>>,
    pubsub: Mutex<Vec<Value>>,
    graph_subs: Mutex<HashMap<String, GraphSubscription>>,
    graph_log: Mutex<Vec<Value>>,
    /// Subscriptions a state advance deliberately skipped, appended
    /// one entry per (advance, skipped subscription). Absence of a
    /// notification in `graph_log` proves nothing on its own (a
    /// subscription could be missing, or bound to another account);
    /// this log makes the exclusion positively observable.
    graph_excluded: Mutex<Vec<Value>>,
    ews: ews::Subscriptions,
}

/// Cheap-to-clone handle to the shared push registry. See module docs.
#[derive(Clone)]
pub struct PushHub {
    inner: Arc<Inner>,
}

impl Default for PushHub {
    fn default() -> Self {
        Self::new()
    }
}

impl PushHub {
    pub fn new() -> Self {
        Self::with_gmail_quirks(crate::gmail::Quirks::default())
    }

    pub(crate) fn with_gmail_quirks(gmail_quirks: crate::gmail::Quirks) -> Self {
        Self {
            inner: Arc::new(Inner {
                gmail_quirks,
                seq: AtomicU64::new(1),
                jmap_ws: Mutex::new(Vec::new()),
                imap_idle: Mutex::new(Vec::new()),
                jmap_log: Mutex::new(Vec::new()),
                gmail_watches: Mutex::new(HashMap::new()),
                gmail_push_endpoints: Mutex::new(HashMap::new()),
                pubsub: Mutex::new(Vec::new()),
                graph_subs: Mutex::new(HashMap::new()),
                graph_log: Mutex::new(Vec::new()),
                graph_excluded: Mutex::new(Vec::new()),
                ews: ews::Subscriptions::default(),
            }),
        }
    }

    /// Next monotonic id (for minted subscription ids etc.).
    pub fn next_seq(&self) -> u64 {
        self.inner.seq.fetch_add(1, Ordering::Relaxed)
    }

    // ── JMAP WebSocket registry ─────────────────────────────────────

    /// Register a JMAP push listener for `account_id`. Returns the
    /// receiver end; the caller forwards each frame onto its WebSocket.
    /// A closed receiver is pruned lazily on the next emit.
    pub fn register_jmap_ws(&self, account_id: String) -> mpsc::UnboundedReceiver<String> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner
            .jmap_ws
            .lock()
            .expect("jmap_ws lock poisoned")
            .push(JmapListener { account_id, tx });
        rx
    }

    /// Snapshot of every JMAP `StateChange` frame emitted so far.
    pub fn jmap_log(&self) -> Vec<Value> {
        self.inner
            .jmap_log
            .lock()
            .expect("jmap_log lock poisoned")
            .clone()
    }

    // ── IMAP IDLE registry ──────────────────────────────────────────

    /// Register an IMAP `IDLE` waiter for `account_id`. Returns the
    /// receiver end; the idling connection awaits it and emits the
    /// unsolicited untagged responses on each wake. A closed receiver
    /// (the connection left `IDLE` / dropped) is pruned lazily on the
    /// next emit.
    pub fn register_imap_idle(&self, account_id: String) -> mpsc::UnboundedReceiver<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.inner
            .imap_idle
            .lock()
            .expect("imap_idle lock poisoned")
            .push(ImapIdleListener { account_id, tx });
        rx
    }

    // ── Gmail watch + Pub/Sub registry ──────────────────────────────

    /// Record a `users.watch`. Replaces any prior watch on the account.
    pub fn gmail_watch_set(&self, watch: GmailWatch) {
        self.inner
            .gmail_watches
            .lock()
            .expect("gmail_watches lock poisoned")
            .insert(watch.account_id.clone(), watch);
    }

    /// Register or renew a watch. Publish its current checkpoint unless
    /// the fixture suppresses registration notifications.
    pub(crate) fn gmail_watch_register(&self, watch: GmailWatch, email: &str, history_id: u64) {
        let mut watches = self
            .inner
            .gmail_watches
            .lock()
            .expect("gmail_watches lock poisoned");
        let account_id = watch.account_id.clone();
        let subscription = watch.topic_name.replace("/topics/", "/subscriptions/");
        watches.insert(account_id.clone(), watch);
        if self.inner.gmail_quirks.silent_watch {
            return;
        }
        let envelope = self.pubsub_envelope(email, history_id, &subscription);
        self.publish_pubsub(envelope, &account_id);
    }

    /// Clear a `users.stop`. Returns whether a watch was present.
    pub fn gmail_watch_clear(&self, account_id: &str) -> bool {
        self.inner
            .gmail_watches
            .lock()
            .expect("gmail_watches lock poisoned")
            .remove(account_id)
            .is_some()
    }

    pub fn gmail_watch_get(&self, account_id: &str) -> Option<GmailWatch> {
        self.inner
            .gmail_watches
            .lock()
            .expect("gmail_watches lock poisoned")
            .get(account_id)
            .cloned()
    }

    /// Register the loopback URL a Pub/Sub push for `account_id` is
    /// delivered to (mirrors a real Pub/Sub subscription's push config).
    pub fn gmail_set_push_endpoint(&self, account_id: String, url: String) {
        self.inner
            .gmail_push_endpoints
            .lock()
            .expect("gmail_push_endpoints lock poisoned")
            .insert(account_id, url);
    }

    /// Snapshot of every Pub/Sub envelope published so far.
    pub fn pubsub_messages(&self) -> Vec<Value> {
        self.inner
            .pubsub
            .lock()
            .expect("pubsub lock poisoned")
            .clone()
    }

    pub fn pubsub_clear(&self) {
        self.inner
            .pubsub
            .lock()
            .expect("pubsub lock poisoned")
            .clear();
    }

    /// Publish a `{ emailAddress, historyId }` Gmail notification onto
    /// the mock Pub/Sub source. Used by the test-admin manual-publish
    /// route; the state-mutation trigger goes through
    /// [`Self::emit_state_advance`]. Returns the envelope it published.
    pub fn publish_gmail(&self, email: &str, history_id: u64, account_id: &str) -> Value {
        let subscription = self.subscription_for(account_id);
        let env = self.pubsub_envelope(email, history_id, &subscription);
        self.publish_pubsub(env.clone(), account_id);
        env
    }

    // ── Graph subscription registry ─────────────────────────────────

    pub(crate) fn graph_create_subscription(&self, sub: GraphSubscription) {
        self.inner
            .graph_subs
            .lock()
            .expect("graph_subs lock poisoned")
            .insert(sub.id.clone(), sub);
    }

    /// Update the expiration of a registered subscription.
    pub(crate) fn graph_renew_subscription(&self, id: &str, expiration: String) {
        let mut subs = self
            .inner
            .graph_subs
            .lock()
            .expect("graph_subs lock poisoned");
        if let Some(sub) = subs.get_mut(id) {
            sub.expiration = expiration;
        }
    }

    /// Delete a subscription. Returns whether one was present.
    pub fn graph_delete_subscription(&self, id: &str) -> bool {
        self.inner
            .graph_subs
            .lock()
            .expect("graph_subs lock poisoned")
            .remove(id)
            .is_some()
    }

    /// Snapshot of every Graph notification emitted so far. Each entry
    /// is `{ "notification_url": <url>, "namespace": <tag>,
    /// "body": <notification> }`.
    pub fn graph_log(&self) -> Vec<Value> {
        self.inner
            .graph_log
            .lock()
            .expect("graph_log lock poisoned")
            .clone()
    }

    /// Snapshot of every subscription a state advance skipped. Each
    /// entry is `{ "subscription_id", "account_id", "resource",
    /// "namespace", "reason" }`.
    pub fn graph_excluded(&self) -> Vec<Value> {
        self.inner
            .graph_excluded
            .lock()
            .expect("graph_excluded lock poisoned")
            .clone()
    }

    /// Every registered Graph subscription with its resolved
    /// namespace and whether a state advance fans out to it. Sorted by
    /// id so the rendered JSON is stable across runs (the registry is
    /// a HashMap).
    pub fn graph_subscriptions(&self) -> Vec<Value> {
        let subs: std::collections::BTreeMap<String, GraphSubscription> = self
            .inner
            .graph_subs
            .lock()
            .expect("graph_subs lock poisoned")
            .values()
            .map(|s| (s.id.clone(), s.clone()))
            .collect();
        subs.values()
            .map(|s| {
                json!({
                    "id": s.id,
                    "account_id": s.account_id,
                    "resource": s.resource,
                    "change_type": s.change_type,
                    "notification_url": s.notification_url,
                    "namespace": s.namespace.as_str(),
                    "emits": s.namespace.emits(),
                })
            })
            .collect()
    }

    // ── EWS streaming-subscription registry ─────────────────────────

    pub(crate) fn ews(&self) -> &ews::Subscriptions {
        &self.inner.ews
    }

    // ── Reset ───────────────────────────────────────────────────────

    /// Clear volatile push state (logs, sinks, watches, subscriptions,
    /// endpoints). Live WebSocket registrations are intentionally kept -
    /// a `POST /test/fixture/reset` rewinds the fixture image but must
    /// not yank a connected client's socket. Mirrors the rest of the
    /// reset surface (request log, token store, latency).
    pub fn clear(&self) {
        self.inner
            .jmap_log
            .lock()
            .expect("jmap_log lock poisoned")
            .clear();
        self.inner
            .gmail_watches
            .lock()
            .expect("gmail_watches lock poisoned")
            .clear();
        self.inner
            .gmail_push_endpoints
            .lock()
            .expect("gmail_push_endpoints lock poisoned")
            .clear();
        self.inner
            .pubsub
            .lock()
            .expect("pubsub lock poisoned")
            .clear();
        self.inner
            .graph_subs
            .lock()
            .expect("graph_subs lock poisoned")
            .clear();
        self.inner
            .graph_log
            .lock()
            .expect("graph_log lock poisoned")
            .clear();
        self.inner
            .graph_excluded
            .lock()
            .expect("graph_excluded lock poisoned")
            .clear();
        self.ews().clear();
    }

    // ── Emission ────────────────────────────────────────────────────

    /// Fire every push surface for each account whose state advanced.
    /// Called by the fixture write guard after releasing the fixture lock.
    /// Synchronous: log/sink writes happen inline, live transport
    /// (WebSocket send is non-blocking; loopback POSTs are spawned) does
    /// not await under any lock.
    pub(crate) fn emit_state_advance(&self, pushes: &[AccountPush]) {
        for p in pushes {
            self.emit_jmap(p);
            self.emit_imap(p);
            self.emit_gmail(p);
            self.emit_graph(p);
            self.ews().emit(p);
        }
    }

    /// Wake every IMAP `IDLE` waiter registered for this account, so an
    /// idling connection selected on a mailbox in the account recomputes
    /// and emits its unsolicited untagged responses. Prunes any waiter
    /// whose receiver was dropped (the connection left `IDLE`).
    fn emit_imap(&self, p: &AccountPush) {
        let mut waiters = self
            .inner
            .imap_idle
            .lock()
            .expect("imap_idle lock poisoned");
        waiters.retain(|w| {
            if w.account_id == p.account_id {
                w.tx.send(()).is_ok()
            } else {
                true
            }
        });
    }

    /// Wake every IMAP `IDLE` waiter on every account. Called by
    /// `POST /test/fixture/reset` after it installs the rewound image:
    /// a rewind touches every account at once and advances no state
    /// token, so `emit_state_advance` has nothing to fan out, yet each
    /// idler must re-read the fixture to find its selection stale.
    /// Prunes waiters whose receiver was dropped.
    pub fn wake_all_imap(&self) {
        self.inner
            .imap_idle
            .lock()
            .expect("imap_idle lock poisoned")
            .retain(|w| w.tx.send(()).is_ok());
    }

    fn emit_jmap(&self, p: &AccountPush) {
        let frame = jmap_state_change(p);
        let text = serde_json::to_string(&frame).unwrap_or_default();
        {
            let mut listeners = self.inner.jmap_ws.lock().expect("jmap_ws lock poisoned");
            // Send to each live listener for this account; prune any
            // whose receiver was dropped (the WebSocket closed).
            listeners.retain(|l| {
                if l.account_id == p.account_id {
                    l.tx.send(text.clone()).is_ok()
                } else {
                    true
                }
            });
        }
        self.inner
            .jmap_log
            .lock()
            .expect("jmap_log lock poisoned")
            .push(frame);
    }

    fn emit_gmail(&self, p: &AccountPush) {
        if p.gmail_change_labels.is_empty() {
            return;
        }
        let Some(watch) = self.gmail_watch_get(&p.account_id) else {
            return;
        };
        if !self.inner.gmail_quirks.unfiltered_watch
            && !watch.label_ids.is_empty()
            && !p.gmail_change_labels.iter().any(|labels| {
                let overlaps = labels.iter().any(|label| watch.label_ids.contains(label));
                overlaps != watch.exclude_labels
            })
        {
            return;
        }
        let subscription = watch.topic_name.replace("/topics/", "/subscriptions/");
        let env = self.pubsub_envelope(&p.email_address, p.history_id, &subscription);
        self.publish_pubsub(env, &p.account_id);
    }

    fn emit_graph(&self, p: &AccountPush) {
        // Keyed by id: deterministic fan-out order (the registry is a
        // HashMap) so a fixture staging several namespaces on one
        // account renders the same log every run.
        let subs: std::collections::BTreeMap<String, GraphSubscription> = self
            .inner
            .graph_subs
            .lock()
            .expect("graph_subs lock poisoned")
            .values()
            .filter(|s| s.account_id == p.account_id)
            .map(|s| (s.id.clone(), s.clone()))
            .collect();
        for sub in subs.into_values() {
            let ns = sub.namespace;
            if !ns.emits() {
                // Public-folder resources are org-wide: no owning
                // account, no per-account state token, nothing to
                // notify about. Skipping one must not disturb the
                // personal / shared subscriptions sharing this
                // account, so it is dropped individually here rather
                // than failing the whole fan-out.
                self.inner
                    .graph_excluded
                    .lock()
                    .expect("graph_excluded lock poisoned")
                    .push(json!({
                        "subscription_id": sub.id,
                        "account_id": sub.account_id,
                        "resource": sub.resource,
                        "namespace": ns.as_str(),
                        "reason": "public-folder resources are not push-bearing",
                    }));
                continue;
            }
            let Some(note) = graph_notification(&sub, p) else {
                continue;
            };
            self.inner
                .graph_log
                .lock()
                .expect("graph_log lock poisoned")
                .push(json!({
                    "notification_url": sub.notification_url,
                    "namespace": ns.as_str(),
                    "body": note.clone(),
                }));
            let url = sub.notification_url.clone();
            let body = serde_json::to_vec(&note).unwrap_or_default();
            tokio::spawn(async move {
                if let Err(e) = deliver_post(&url, "application/json", body).await {
                    eprintln!("saehrimnir: graph push delivery to {url} failed: {e}");
                }
            });
        }
    }

    // ── Internals ───────────────────────────────────────────────────

    fn subscription_for(&self, account_id: &str) -> String {
        self.gmail_watch_get(account_id)
            .map(|w| w.topic_name.replace("/topics/", "/subscriptions/"))
            .unwrap_or_else(|| "projects/saehrimnir/subscriptions/mock".to_string())
    }

    fn pubsub_envelope(&self, email: &str, history_id: u64, subscription: &str) -> Value {
        let data = json!({ "emailAddress": email, "historyId": history_id });
        // Cloud Pub/Sub carries message.data as padded standard base64
        // (not the Gmail REST surface base64url).
        let encoded =
            crate::b64::encode(serde_json::to_string(&data).unwrap_or_default().as_bytes());
        let seq = self.next_seq();
        json!({
            "message": {
                "data": encoded,
                "messageId": format!("mock-msg-{seq}"),
                "publishTime": PUBLISH_TIME,
                "attributes": {},
            },
            "subscription": subscription,
        })
    }

    fn publish_pubsub(&self, env: Value, account_id: &str) {
        let endpoint = self
            .inner
            .gmail_push_endpoints
            .lock()
            .expect("gmail_push_endpoints lock poisoned")
            .get(account_id)
            .cloned();
        if let Some(url) = endpoint {
            let body = serde_json::to_vec(&env).unwrap_or_default();
            tokio::spawn(async move {
                if let Err(e) = deliver_post(&url, "application/json", body).await {
                    eprintln!("saehrimnir: gmail pubsub delivery to {url} failed: {e}");
                }
            });
        }
        self.inner
            .pubsub
            .lock()
            .expect("pubsub lock poisoned")
            .push(env);
    }
}

/// Build the RFC 8620 §7.1 `StateChange` frame for one account. Every
/// datatype that carries state reports the same per-account token (the
/// mock has no per-datatype state), gated on the account owning the
/// resource family.
fn jmap_state_change(p: &AccountPush) -> Value {
    let mut types = serde_json::Map::new();
    types.insert("Email".to_string(), json!(p.state));
    types.insert("Mailbox".to_string(), json!(p.state));
    types.insert("Thread".to_string(), json!(p.state));
    types.insert("EmailDelivery".to_string(), json!(p.state));
    if p.has_calendars {
        types.insert("CalendarEvent".to_string(), json!(p.state));
    }
    if p.has_contacts {
        types.insert("ContactCard".to_string(), json!(p.state));
    }
    let mut changed = serde_json::Map::new();
    changed.insert(p.account_id.clone(), Value::Object(types));
    json!({
        "@type": "StateChange",
        "changed": Value::Object(changed),
    })
}

/// Build a Graph change-notification body for one subscription.
fn graph_notification(sub: &GraphSubscription, p: &AccountPush) -> Option<Value> {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    const PATH_COMPONENT: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');

    let (_, odata_type) = sub.collection.wire_kind()?;
    let account = utf8_percent_encode(&sub.account_id, PATH_COMPONENT);
    let path = sub.collection.path();
    let notes: Vec<_> = p
        .graph_changes
        .iter()
        .filter_map(|change| {
            let kind = sub.collection.change_type(change)?;
            if !sub
                .change_type
                .split(',')
                .any(|allowed| allowed.trim() == kind)
            {
                return None;
            }
            let id = utf8_percent_encode(&change.id, PATH_COMPONENT);
            let mut note = json!({
                "subscriptionId": sub.id,
                "subscriptionExpirationDateTime": sub.expiration,
                "changeType": kind,
                "resource": sub.resource,
                "resourceData": {
                    "@odata.type": format!("#Microsoft.Graph.{odata_type}"),
                    "@odata.id": format!("users/{account}/{path}/{id}"),
                    "id": change.id,
                },
                "tenantId": "mock-tenant",
            });
            if let Some(cs) = &sub.client_state {
                note["clientState"] = json!(cs);
            }
            Some(note)
        })
        .collect();
    (!notes.is_empty()).then(|| json!({ "value": notes }))
}

/// Pin the destination before connecting. Never resolve user-supplied
/// hostnames, even for localhost. Both push transports share this gate.
fn loopback_receiver(url: &str) -> Result<(http::Uri, SocketAddr), &'static str> {
    let uri: http::Uri = url.parse().map_err(|_| "invalid receiver URL")?;
    if uri.scheme() != Some(&http::uri::Scheme::HTTP) {
        return Err("expected an http:// receiver");
    }
    let authority = uri.authority().ok_or("missing receiver authority")?;
    let host = authority.host();
    let port = if authority.as_str() == host {
        80
    } else {
        authority
            .as_str()
            .strip_prefix(host)
            .and_then(|s| s.strip_prefix(':'))
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or("invalid receiver authority")?
    };
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<IpAddr>()
            .map_err(|_| "expected a loopback receiver")?
    };
    if !ip.is_loopback() {
        return Err("expected a loopback receiver");
    }
    Ok((uri, SocketAddr::new(ip, port)))
}

/// Plain HTTP/1.1 POST. Read the reply to EOF without following redirects.
async fn deliver_post(url: &str, content_type: &str, body: Vec<u8>) -> Result<(), String> {
    let (uri, addr) = loopback_receiver(url)?;
    let authority = uri.authority().expect("validated receiver authority");
    let path = uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    tokio::io::copy(&mut stream, &mut tokio::io::sink())
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_targets_are_pinned_to_loopback() {
        for (url, address) in [
            ("http://localhost/notify", "127.0.0.1:80"),
            ("http://127.0.0.2:9000/notify?x=1", "127.0.0.2:9000"),
            ("http://[::1]:8181/", "[::1]:8181"),
        ] {
            assert_eq!(loopback_receiver(url).unwrap().1.to_string(), address);
        }
        for url in [
            "https://localhost/",
            "http://example.test/",
            "http://192.0.2.1/",
            "http://[2001:db8::1]/",
            "http://localhost:65536/",
            "http://user@localhost/",
        ] {
            assert!(loopback_receiver(url).is_err(), "{url}");
        }
    }

    #[test]
    fn jmap_frame_gates_calendar_and_contacts() {
        let base = AccountPush {
            account_id: "account-1".to_string(),
            email_address: "a@example.com".to_string(),
            state: "s.3".to_string(),
            history_id: 4,
            gmail_change_labels: Vec::new(),
            has_calendars: false,
            has_contacts: false,
            graph_changes: Vec::new(),
            ews_events: Vec::new(),
        };
        let frame = jmap_state_change(&base);
        let changed = &frame["changed"]["account-1"];
        assert_eq!(changed["Email"], "s.3");
        assert_eq!(changed["Mailbox"], "s.3");
        assert!(changed.get("CalendarEvent").is_none());
        assert!(changed.get("ContactCard").is_none());

        let with = AccountPush {
            has_calendars: true,
            has_contacts: true,
            ..base
        };
        let frame = jmap_state_change(&with);
        let changed = &frame["changed"]["account-1"];
        assert_eq!(changed["CalendarEvent"], "s.3");
        assert_eq!(changed["ContactCard"], "s.3");
    }
}
