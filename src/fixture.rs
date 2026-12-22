//! Fixture loader and validator.
//!
//! Reads a TOML fixture, normalises raw values into typed structs, and
//! enforces the invariants documented in `docs/fixture-format.md`. The
//! returned [`Fixture`] is the canonical model every protocol projects
//! its own wire shape from. `load` dispatches to [`crate::lua`] for
//! `.lua` files and to the TOML loader otherwise; both hand a
//! `RawFixture` to the shared `normalize_with_files` validator.
//!
//! # Determinism
//!
//! Fixture projections are byte-stable for fixed inputs, run settings
//! and request order. This includes referenced files, the time anchor,
//! UIDVALIDITY offset and ports. TLS certificates, log and submission
//! timestamps and concurrent arrival order can vary across runs. See
//! "Reproducible runs" in `docs/orchestration.md`.
//!
//! # Accounts
//!
//! Every resource type carries an `account_id`, derived from its parent
//! and validated against the declared `[[account]]` set at load time. The
//! `Fixture::*_for(account_id)` helpers expose the filtered iterators the
//! protocol layers read through. Per-protocol account scoping (which
//! bearer, SASL login or path segment picks the account) is documented in
//! each protocol's module and in `docs/protocols/`.
//!
//! # State, change logs and transitions
//!
//! State is per account (RFC 8620 section 5.1). A `Fixture` carries a
//! shared `state_seed` plus one [`ChangeLog`] per account (held in
//! [`AccountLogs`]). Each log owns its monotonic counter, its current
//! state token (`{seed}.{N}`) and its own bounded transition ring
//! ([`ChangeLog::MAX_TRANSITIONS`]). A mutation advances only the logs of
//! the accounts it touched ([`Fixture::record_transition`] splits the
//! [`MutationDiff`] per owning account), so one account's churn never
//! moves another's token nor evicts its `sinceState` boundary. Reporting
//! sites read [`Fixture::state_for`]; [`Fixture::primary_state`] serves the
//! process-wide admin sites. JMAP `sessionState` is NOT data state; it is
//! a hash of the session document (see `routes::session_state`).
//!
//! Two accounts may both read the same token string; a token resolves only
//! in the log of the account the request names (the request's `accountId`,
//! the bearer, the principal), so tokens never collide across accounts.
//! Thread and session state carry no log of their own: Thread rides the
//! email log, and the session resource's state is the session hash above.
//! `POST /test/fixture/reset` restores the baseline `Fixture`, so the logs
//! rewind with it. Ordered change steps capture the account of each raw
//! create and update as it happens; Gmail history keeps individual adds and
//! deletes, derived from presence and ordered retirement observations, with
//! each added message's body and labels stored in the owning account's
//! transition, and delete and label records carrying the thread id observed
//! for their own lifetime.
//!
//! An unknown or evicted `sinceState` is `cannotCalculateChanges`; the
//! seed counts as evicted once the ring has dropped anything. Destroyed
//! ids keep their account / parent in parallel vectors captured at retire
//! time (`*_destroyed_accounts`, `*_destroyed_parents`), because the
//! record is gone from the live fixture by the time a walker reads it.
//!
//! ## Derived entries and the observed ledger
//!
//! Producers fill only the raw id lists of a [`MutationDiff`].
//! `record_transition` derives the rest by diffing the fixture against
//! [`Fixture::observed`] ([`Observed`]: each email's account, thread, JMAP
//! visibility and Gmail labels, each mailbox's JMAP counts, and every
//! record's placement, all as of the previous transition):
//! `email_jmap`, `email_label_changes`, `mailbox_counts_moved`,
//! `presence` and `listed_events`; it then moves the ledger forward.
//! Every mutation must therefore land inside a transition: a write after
//! `record_transition` is invisible to the next diff.
//! [`Fixture::mutate`] is the closure form; the change-script step path
//! mutates in place across many ops and calls `record_transition` once.
//!
//! ## Presence
//!
//! Every record-lifecycle walk (the `*_delta_since*` family behind Graph,
//! gcal and People, the JMAP `/changes` walks, per-container
//! `ChangeLog::container_delta_since`, the CalDAV / CardDAV CTags) reads
//! [`Presence`], never the producer id lists; JMAP `Email/changes` and
//! `Thread/changes` apply the same end-to-end rule to `email_jmap`
//! visibility. An id is classified by its placement at the window's two
//! ends (both = updated, end only = created, start only = destroyed,
//! neither = omitted, the RFC 8620 section 5.2 net result), "present"
//! meaning "in this container" for a per-container walk. That is what
//! makes a reissued id correct: the raw id lists carry no cross-list
//! order to tell destroy-then-create from create-then-destroy. A
//! cross-container move is an update account-wide, a tombstone in the
//! container it left and a create in the one it joined. A reissued email
//! that changes account or thread is recorded as the old message leaving
//! and a new one arriving. `listed_events` is event presence restricted
//! to listed calendars, which JMAP `CalendarEvent/changes` and Graph
//! event notifications read; stored presence still drives per-calendar
//! sync and record versions across CalDAV unlisting and restoration. The
//! walks themselves for JMAP live in `fixture/jmap_changes.rs`.
//!
//! ## Validators outside the ring
//!
//! IMAP per-message `MODSEQ`, CalDAV / CardDAV ETags and CTags and the
//! Gmail label versions are kept in per-log touch maps outside the
//! bounded ring, so a validator never falls back to an earlier value
//! after eviction (see the fields on [`ChangeLog`]).
//!
//! # Locking
//!
//! One shared fixture per process behind `shared::FixtureHandle`: a
//! single `RwLock` guards the live image, and a writer additionally holds
//! the publication mutex through push fan-out after releasing the fixture
//! lock (see [`crate::shared`] and [`crate::push`]). Guards are never held
//! across `.await` or Lua dispatcher callbacks.
//!
//! # Wire shapes
//!
//! Each protocol projects its own wire shape from these canonical types;
//! none owns a private copy of the data.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::Deserialize;
use serde::de::IntoDeserializer;

mod calendar_address;
pub use calendar_address::CalendarAddress;
pub(crate) use calendar_address::mailto_address;

pub(crate) mod blob_ids;
mod jmap_changes;
pub use jmap_changes::{ChangesPage, ChangesRefusal, JmapChangesKind};

pub(crate) mod public_pim;

/// Identity of the fixture *source* this process was loaded from.
///
/// Published verbatim on `GET /test/fixture/identity` so a consumer
/// holding its own copy of a fixture file can assert the mock it is
/// actually driving is the copy it thinks it is driving. A consumer
/// hashes its own bytes and compares; drift between the two copies
/// then fails loudly at the top of the gate instead of silently
/// changing what the gate proves.
///
/// Deliberately one-directional: sæhrimnir publishes, and never
/// reaches across the repo boundary to look at a consumer's copy or to
/// decide whether a mismatch matters. Whether to check is the
/// consumer's call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FixtureIdentity {
    /// Path the fixture was read from, absolutised against
    /// [`std::env::current_dir`] when the caller passed a relative
    /// path. `None` for source-string loads (unit tests, and the Lua
    /// `load_source*` entry points), which have no file behind them.
    ///
    /// Absolutising deliberately goes through `current_dir()` and
    /// never `env!("CARGO_MANIFEST_DIR")`: sæhrimnir is a nested
    /// workspace, and a manifest-relative path resolves against the
    /// wrong root the moment the binary is invoked from a parent
    /// checkout (which is exactly how brokkr spawns it).
    pub path: Option<String>,
    /// Lowercase-hex SHA-256 of the fixture source bytes exactly as
    /// read off disk - before parsing, before normalisation. Hashing
    /// the source rather than the normalised [`Fixture`] is what makes
    /// the digest reproducible by a consumer that has the file but not
    /// this crate: `sha256sum <file>` matches.
    ///
    /// Empty only for a [`Fixture`] built by hand in a unit test that
    /// never went through a loader.
    pub sha256: String,
}

impl FixtureIdentity {
    /// Digest `source` and record it with no backing path.
    pub fn of_source(source: &[u8]) -> Self {
        Self {
            path: None,
            sha256: sha256_hex(source),
        }
    }

    /// Attach the file a previously-digested source was read from.
    #[must_use]
    pub fn with_path(mut self, path: &Path) -> Self {
        self.path = Some(absolutise(path));
        self
    }
}

/// Lowercase-hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = straumr_tls::hash::sha256(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        // `write!` into a String is infallible; the lint budget here
        // forbids `unwrap`, and dropping the Result is the documented
        // idiom.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Render `path` as an absolute path string, joining relative paths
/// onto the process's current working directory. Falls back to the
/// path as given when the cwd is unreadable (deleted / permission),
/// which is strictly better than failing a load over a cosmetic field.
fn absolutise(path: &Path) -> String {
    if path.is_absolute() {
        return path.display().to_string();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path).display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

/// Require named groups and switches in both loaders. Deserializing
/// directly into structs would also accept positional TOML arrays.
pub(crate) type RawQuirks = BTreeMap<String, BTreeMap<String, bool>>;

/// Fixture-wide, immutable fault settings. Each protocol owns its own
/// fields. Adding a boolean there updates both loaders (see docs/fixture-format.md).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub fixture: FixtureQuirks,
    pub caldav: crate::caldav::Quirks,
    pub downloads: crate::downloads::Quirks,
    pub ews: crate::ews::Quirks,
    pub gcal: crate::gcal::Quirks,
    pub gmail: crate::gmail::Quirks,
    pub graph: crate::graph::Quirks,
    pub imap: crate::imap::Quirks,
    pub jmap: crate::jmap::Quirks,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FixtureQuirks {
    pub out_of_range_sort_order: bool,
    pub duplicate_attachment_ids: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixture {
    pub quirks: Quirks,
    pub name: String,
    pub imap: ImapConfig,
    /// Source-identity digest of the file this fixture was loaded
    /// from. Populated by the loaders; see [`FixtureIdentity`].
    pub identity: FixtureIdentity,
    /// How many `POST /test/fixture/reset` rewinds this process has
    /// served. Process-volatile, not authored: every loader starts it at
    /// 0, and the reset handler carries it across the baseline clone and
    /// bumps it, so it is the one value a rewind cannot take back. An
    /// IMAP SELECT records it beside the UIDVALIDITY it announced, which
    /// is how a session notices a rewind that left the UIDVALIDITY where
    /// it was (see `imap::Conn::selection_is_stale`). Never on the wire.
    pub reset_epoch: u64,
    /// Graph `calendarView/delta` sync state ([`crate::delta_rounds`]).
    /// A shared handle, not data: every clone of a loaded fixture (the
    /// live image, the reset baseline) holds the same store, so delta
    /// tokens survive a reset; an independently loaded fixture gets its
    /// own. Never compared.
    pub calendar_delta: crate::delta_rounds::DeltaStore,
    /// Shared state-token seed (e.g. `"fixture-state"`). Every
    /// account's state string is `{seed}` at load and `{seed}.{N}`
    /// after its Nth mutation; the seed is the same value for every
    /// account so the primary's wire tokens stay byte-identical to
    /// the single-counter format. Per-account independence comes from
    /// each account owning its own counter inside [`Self::account_logs`],
    /// not from a per-account seed string.
    pub state_seed: String,
    /// Declared accounts: at least one, exactly one flagged `primary`
    /// (the fallback when a request names no account). Every resource
    /// carries an `account_id`, and each listener scopes reads and
    /// writes through it.
    pub accounts: Vec<Account>,
    pub mailboxes: Vec<Mailbox>,
    pub emails: Vec<Email>,
    pub oauth: OAuthConfig,
    pub jmap: JmapConfig,
    /// CalDAV server-capability configuration. Defaults to
    /// exposing explicit RSVP discovery and reply capture. See [`CalDavConfig`].
    pub caldav: CalDavConfig,
    /// SMTP provider behaviour. Defaults to "a submission is captured
    /// and filed nowhere". See [`SmtpConfig`].
    pub smtp: SmtpConfig,
    /// Request-ordered change-script triggers. Empty by default. See
    /// [`AnnounceTrigger`].
    pub announce: Vec<AnnounceTrigger>,
    /// Discovery surface (WebFinger / OIDC discovery / Mozilla
    /// autoconfig) served on the JMAP HTTP listener. Empty by
    /// default; fixtures that don't exercise ratatoskr's
    /// account-setup cascade can omit the section. See
    /// `DiscoveryConfig`.
    pub discovery: DiscoveryConfig,
    /// `[[download]]` files served at `/files/{id}/...` on the JMAP
    /// listener, keyed by id. Static: no protocol mutates them. See
    /// `crate::downloads`.
    pub downloads: BTreeMap<String, crate::downloads::Download>,
    /// Calendars projected over the Microsoft Graph
    /// `/v1.0/me/calendars/...` surface (and, eventually, the
    /// CalDAV listener). Empty by default; fixtures that don't need
    /// calendar coverage can omit the `[[calendar]]` table.
    pub calendars: Vec<Calendar>,
    /// Events scoped to one of the declared calendars by
    /// `calendar_id`. Empty by default.
    pub events: Vec<Event>,
    /// Contact folders projected over the Graph
    /// `/v1.0/me/contactFolders/...` surface. Empty by default.
    pub contact_folders: Vec<ContactFolder>,
    /// Contacts scoped to a `ContactFolder` by `folder_id`. Empty by
    /// default.
    pub contacts: Vec<Contact>,
    /// Outlook master category list. Projects over the Graph
    /// `/v1.0/me/outlook/masterCategories` surface (the Graph
    /// analogue of Gmail labels / JMAP keywords). Flat per-account
    /// in real Graph - no folder scope. Empty by default.
    pub categories: Vec<Category>,
    /// Microsoft Graph groups. Cross-account by nature: each group
    /// declares a `members` list naming declared `[[account]]` ids
    /// who belong to it. Projects over the Graph `/v1.0/groups/...`
    /// surface plus the `/v1.0/me/memberOf` /
    /// `/v1.0/users/{userId}/memberOf` walkers. Empty by default.
    pub groups: Vec<Group>,
    /// RFC 4314 access-control grants for IMAP shared folders. Each
    /// entry shares an owned mailbox with another declared account,
    /// exposing it under that account's `#user/<owner>/...` other-
    /// users namespace. Empty by default; fixtures that don't need
    /// shared-folder coverage omit the `[[acl]]` table. See
    /// `AclGrant` and `docs/protocols/imap.md`.
    pub acls: Vec<AclGrant>,
    /// Org-wide EWS public-folder tree. Empty by default; fixtures
    /// that don't exercise the EWS public-folder surface omit the
    /// `[[public_folder]]` table. See `PublicFolder`.
    pub public_folders: Vec<PublicFolder>,
    /// Items inside the public folders, scoped to a `PublicFolder` by
    /// `folder_id`. Empty by default. See `PublicItem`.
    pub public_items: Vec<PublicItem>,
    /// Gmail SendAs identities. Flat per-account: an account may
    /// declare zero or more `[[send_as]]` rows. Real Gmail uses the
    /// `sendAsEmail` as the primary key; the mock enforces uniqueness per
    /// `(account_id, send_as_email)` so a multi-account fixture can
    /// reuse the same address across accounts. Empty by default;
    /// fixtures that don't need sendAs coverage can omit the table.
    pub send_as: Vec<SendAs>,
    /// Google People contact groups (`contactGroups/*`). Served by
    /// `GET /v1/contactGroups`, which the Google client fetches
    /// unconditionally when listing address books. May be empty; the
    /// endpoint must still answer 200, not 404. Empty by default.
    pub contact_groups: Vec<ContactGroup>,
    /// Google People `otherContacts` corpus (auto-collected
    /// addresses). Served by `GET /v1/otherContacts`. Empty by
    /// default.
    pub other_contacts: Vec<OtherContact>,
    /// Google directory (GAL) people. Served by
    /// `people:listDirectoryPeople` / `searchDirectoryPeople`, together
    /// with each account's explicit directory-access declaration (see
    /// [`DirectoryEntry`]). Empty by default: no account may read a
    /// directory, and the endpoints answer 403.
    pub directory_people: Vec<DirectoryEntry>,
    /// Per-account mutation logs, keyed by `account_id`. Each log
    /// tracks its own monotonic counter / current state token and its
    /// own bounded ring of transitions, all sharing
    /// [`Self::state_seed`]. A mutation advances only the logs of the
    /// accounts it actually touched, so account B's churn never moves
    /// account A's state token nor evicts A's `sinceState` boundary
    /// (RFC 8620 section 5.1). An account with no entry here has never been
    /// mutated; its state is the bare seed. Empty at load time. JMAP
    /// `Email/changes` / `Mailbox/changes` and the Graph / gcal /
    /// People / CalDAV delta surfaces walk the requesting account's
    /// log to compute deltas between two known states.
    ///
    /// Derefs to `BTreeMap<String, ChangeLog>`; it also carries the
    /// IMAP mailbox-incarnation ledger (`MailboxIncarnations`), which
    /// lives here rather than as its own `Fixture` field so hand-built
    /// test fixtures that spell `account_logs: Default::default()` pick
    /// it up without a new struct-literal field.
    pub account_logs: AccountLogs,
    /// Optional incremental-sync script. Populated by the Lua
    /// `change({...})` builder; empty for fixtures (TOML or Lua)
    /// that don't author any. The harness drives steps via
    /// `POST /test/fixture/step`; each step is applied atomically
    /// through `Fixture::mutate` so its full diff lands in one
    /// `Transition`. The script itself is read-only state on the
    /// fixture image and is restored on `POST /test/fixture/reset`
    /// alongside the rest of the baseline.
    pub change_script: Vec<ChangeStep>,
    /// Per-mailbox IMAP UID assignment history. Each entry is the
    /// insertion-ordered list of email ids ever assigned a UID in
    /// that mailbox. The Nth slot's UID is `N + 1`. Slots flip to
    /// `None` when an email is removed from the mailbox (delete,
    /// move out, expunge); slots are NEVER reclaimed while the
    /// mailbox's UIDVALIDITY holds, so existing UIDs stay put and
    /// `UIDNEXT` (= len + 1) only grows. The one exception is a
    /// UID-space reset, which compacts the history to its live slots
    /// and bumps the UIDVALIDITY in the same commit
    /// (`track_mailbox_incarnations`).
    /// This is the storage IMAP RFC 3501 §2.3.1.1 requires: a UID
    /// once assigned must never refer to a different message in
    /// the same `(UIDVALIDITY, mailbox)` pair, even after the
    /// original message is gone. Pre-fix the wire derived UIDs
    /// from filter-then-enumerate over the live email list, which
    /// silently reused UIDs after deletes / moves and let UIDNEXT
    /// shrink. JMAP / Graph / CalDAV don't read this field; it's
    /// IMAP-specific bookkeeping kept in the canonical Fixture so
    /// every mutation site updates exactly one place.
    pub mailbox_uid_history: std::collections::HashMap<String, Vec<Option<String>>>,
    /// Monotonic counter for synthesized `mock-event-N` ids
    /// produced by mutating handlers (JMAP `CalendarEvent/set` /
    /// gcal POST / Graph POST events). Initialised at load time
    /// to one past the highest `mock-event-N` already declared
    /// in the fixture, then incremented exactly once per mint via
    /// [`Self::mint_event_id`]. Never decremented or reset short
    /// of `/test/fixture/reset` (which restores the post-load
    /// baseline). Pre-fix every site used `events.len() + 1`,
    /// which collided with still-live ids after a destroy.
    pub synthetic_event_seq: u64,
    /// Monotonic counter for synthesized `mock-email-N` ids;
    /// same shape as `synthetic_event_seq`.
    pub synthetic_email_seq: u64,
    /// Monotonic counter for synthesized `mock-category-N` ids
    /// assigned by Graph master category creation under both
    /// `/me` and `/users/{userId}`. Same shape as `synthetic_event_seq`.
    pub synthetic_category_seq: u64,
    /// Monotonic counter for synthesized `mock-contact-N` ids
    /// produced by JMAP `ContactCard/set` create. Same shape as
    /// `synthetic_event_seq`.
    pub synthetic_contact_seq: u64,
    /// High-water mark for synthesized `mock-mailbox-N` ids, minted by
    /// [`Self::mint_mailbox_id`] for every protocol's container create.
    /// Unlike the other counters it also LEARNS: `record_transition`
    /// raises it past every `mock-mailbox-N` any mutation path created
    /// (a change script can author one), so a destroyed id is never
    /// minted again. Ids are this server's identity contract - a
    /// reissued id aliases a client's stale references (a `createdIds`
    /// map, a cached mailbox) and folds a destroy and a create into one
    /// JMAP `/changes` entry. A change script that authors a retired
    /// literal id on purpose is fault injection the mint path never does.
    pub synthetic_mailbox_seq: u64,
    /// Volatile blob store backing JMAP `Blob/upload`. Keyed by the
    /// minted `blobId` (`uploadblob-N`), each entry holds the uploaded
    /// content type and bytes. JMAP `Email/import` reads from here to
    /// project the uploaded RFC 822 message into a fixture `Email`,
    /// so the JMAP client's raw-send path (upload -> import-into-Drafts ->
    /// `EmailSubmission/set`) round-trips. Empty at load; not part of
    /// the authored fixture, so `RawFixture` / `normalize` never touch
    /// it, and `POST /test/fixture/reset` clears it back to the
    /// post-load baseline (also empty).
    pub uploaded_blobs: BTreeMap<String, UploadedBlob>,
    /// The Gmail user-label registry, one row per `(account_id, suffix)`
    /// where the label's wire id is `Label_<suffix>`. A user label has two
    /// possible backings, both projecting the same id: a live roleless
    /// mailbox `<suffix>` of the account, and the raw keyword `<suffix>`
    /// on its messages. The mailbox backing is read live; the keyword
    /// backing is DURABLE, the row's `keyword` bit, so a keyword label
    /// outlives its last carrier as a real Gmail label does. See
    /// [`GmailLabelRow`] and `docs/protocols/gmail.md`
    /// § "User labels". Seeded at load from the authored keywords; reset
    /// rewinds it with the fixture.
    pub gmail_labels: BTreeMap<(String, String), GmailLabelRow>,
    /// The fixture as of the last recorded transition; see [`Observed`].
    pub observed: Observed,
    /// Every email id a Graph content edit retired
    /// ([`Self::replace_email_content`]). Reserved for the rest of the
    /// fixture epoch: never minted, never authored, and its generated
    /// blob ids never spelled by another email (see [`blob_ids`]), so an
    /// old JMAP Email id or blob URL can never come to name different
    /// bytes, and a Graph handle (always the first id of its chain, hence
    /// in this set once edited) never collides with a live row's own id.
    /// Reset rewinds it with the fixture.
    pub(crate) replaced_email_ids: BTreeSet<String>,
}

/// A Gmail user-label color pair. Mirrors the Gmail API `color` object
/// (`{ textColor, backgroundColor }`). Stored on [`GmailLabelRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailLabelColor {
    pub text_color: String,
    pub background_color: String,
}

/// One row of [`Fixture::gmail_labels`].
///
/// A label exists while `keyword` is set or a live roleless mailbox of
/// the account backs it. `keyword` is set from the authored fixture and,
/// at every transition, from the final raw keywords of each touched
/// live message (so an IMAP or JMAP keyword write registers the label
/// too); only Gmail `labels.delete` clears it. A row with neither
/// backing is dropped at the next transition, so a later registration of
/// the same suffix never inherits a dead label's name or color.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GmailLabelRow {
    pub keyword: bool,
    /// Display name set by `labels.patch` on a keyword-only label. While
    /// a mailbox backs the label the mailbox name is the name and this
    /// override is dormant; it shows again if that backing leaves.
    pub name: Option<String>,
    pub color: Option<GmailLabelColor>,
}

/// A user label as `labels.list` names it; see [`Fixture::gmail_user_labels`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailUserLabel {
    /// The wire id is `Label_<suffix>`.
    pub suffix: String,
    pub name: String,
    pub color: Option<GmailLabelColor>,
    /// A live roleless mailbox `<suffix>` backs the label.
    pub mailbox: bool,
}

/// Whether raw keyword `kw` projects a Gmail user label: not a `$` flag
/// keyword, and not empty (an empty suffix would project `Label_`).
pub fn gmail_keyword_label(kw: &str) -> bool {
    !kw.is_empty() && !kw.starts_with('$')
}

/// One blob uploaded via JMAP `Blob/upload`. Held in
/// [`Fixture::uploaded_blobs`] until an `Email/import` consumes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedBlob {
    /// The account the upload URL named (RFC 8620 section 6.1: a blob
    /// belongs to the account it was uploaded to). `Email/import` and an
    /// `Email/set` create resolve only their own account's uploads.
    pub account_id: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// The per-account change logs plus the IMAP mailbox-incarnation
/// ledger. Derefs to the log map so every `account_logs.get(..)` /
/// `.entry(..)` site reads as before.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccountLogs {
    logs: BTreeMap<String, ChangeLog>,
    incarnations: MailboxIncarnations,
    /// Move counts by account and Graph item id. Keep them across log
    /// eviction, content replacement and scripted REST id reuse so a
    /// move back never revives a previously retired EWS handle.
    ews_moves: BTreeMap<String, BTreeMap<String, u64>>,
    /// Retired email snapshots visible only to the opt-in inventory lists.
    stale_inventory: BTreeMap<String, (std::sync::Arc<Email>, u64)>,
    /// JMAP EmailSubmission rows per account (`src/jmap_submission.rs`).
    /// Here for the same reason as the incarnations: part of the fixture
    /// image (so `POST /test/fixture/reset` rewinds it to the empty
    /// baseline) without a new `Fixture` struct-literal field.
    pub(crate) submissions: BTreeMap<String, crate::jmap_submission::SubmissionLedger>,
    /// Gmail draft handles and settings, restored with the fixture baseline.
    pub(crate) gmail: BTreeMap<String, crate::gmail::settings::GmailState>,
    /// CalDAV-only content lines by globally unique live event id. Follow
    /// the event through moves and retire them with the event or slot.
    pub(crate) caldav_residue: BTreeMap<String, crate::caldav::ical::Residue>,
    /// Snapshots staged by the current live write guard, drained on release.
    /// Absent on a detached fixture and in the reset baseline.
    pub(crate) pending_pushes: Option<Vec<crate::push::AccountPush>>,
}

impl std::ops::Deref for AccountLogs {
    type Target = BTreeMap<String, ChangeLog>;
    fn deref(&self) -> &Self::Target {
        &self.logs
    }
}

impl std::ops::DerefMut for AccountLogs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.logs
    }
}

/// Largest accepted `--uidvalidity-epoch`. Leaves the upper half of the
/// u32 space as headroom for in-run recreates, UID-space resets and
/// epoch moves on `/test/fixture/reset`; a unix-seconds epoch stays
/// below it until 2038.
pub const MAX_UIDVALIDITY_EPOCH: u32 = i32::MAX as u32;

/// IMAP mailbox incarnations (RFC 3501 2.3.1.1 / RFC 9051 2.3.1.1).
///
/// A UID is only meaningful under the `(mailbox name, UIDVALIDITY)` it
/// was assigned in. A mailbox taking a previously occupied path must
/// report a validity above that path's high-water mark. Path arrivals
/// normally keep their UIDs and validity, raising the validity when
/// needed to cross that mark. A reissued fixture id must also advance
/// past its own previous validity. An explicit UID-space reset raises
/// validity and compacts the UID history.
///
/// Opt-in epoch: under `--uidvalidity-epoch` every reported value is the
/// ledger value plus the epoch, and `/test/fixture/reset` moves the epoch
/// to the highest value reported so far, so neither a fresh process nor a
/// rewind can hand out a UIDVALIDITY a client already holds with
/// different UID contents (given a strictly growing epoch across
/// restarts). With no epoch the rewind keeps the baseline numbering.
/// An explicit zero uses that same numbering until the first rewind.
///
/// Bookkeeping runs inside `Fixture::record_transition`, the one point
/// every mailbox mutation passes through. Paths are resolved against the
/// snapshot taken after the previous mailbox-touching transition (or at
/// load), because a destroyed mailbox is already gone by the time its
/// transition is recorded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MailboxIncarnations {
    /// UIDVALIDITY per mailbox id; absent = 1. Retained after a destroy
    /// so a recreate under the same id lands strictly above it.
    uidvalidity: HashMap<String, u32>,
    /// Highest UIDVALIDITY a mailbox held when it left a path, keyed
    /// by `(account_id, lowercased IMAP path)`.
    vacated: HashMap<(String, String), u32>,
    /// `mailbox id -> (account_id, lowercased IMAP path)` as of the
    /// last observation.
    paths: HashMap<String, (String, String)>,
    /// Opt-in offset added to every ledger value on the wire. Presence
    /// enables epoch advancement on reset, including when the offset is 0.
    epoch: Option<u32>,
}

impl MailboxIncarnations {
    fn offset(&self) -> u32 {
        self.epoch.unwrap_or(0)
    }

    fn max_validity(&self) -> u32 {
        self.uidvalidity
            .values()
            .chain(self.vacated.values())
            .copied()
            .max()
            .unwrap_or(1)
    }

    fn next_validity(&self, floor: u32) -> Result<u32, &'static str> {
        floor
            .checked_add(1)
            .filter(|next| *next <= u32::MAX - self.offset())
            .ok_or("UIDVALIDITY is exhausted")
    }

    fn advance(
        &mut self,
        live: HashMap<String, (String, String)>,
        diff: &MutationDiff,
    ) -> Result<(), &'static str> {
        let created: HashSet<&str> = diff.mailbox_created.iter().map(String::as_str).collect();
        // Record every vacancy before assigning arrivals. This also
        // covers swaps and descendants moved by an ancestor.
        for (id, old) in &self.paths {
            if live.get(id) == Some(old) {
                continue;
            }
            let validity = self.uidvalidity.get(id).copied().unwrap_or(1);
            let slot = self.vacated.entry(old.clone()).or_insert(validity);
            *slot = (*slot).max(validity);
            if !live.contains_key(id) {
                self.uidvalidity.insert(id.clone(), validity);
            }
        }
        for (id, key) in &live {
            let reissued = created.contains(id.as_str())
                && (self.uidvalidity.contains_key(id) || self.paths.contains_key(id));
            if !reissued && self.paths.get(id) == Some(key) {
                continue;
            }
            let current = self.uidvalidity.get(id).copied().unwrap_or(1);
            let by_path = self
                .vacated
                .get(key)
                .copied()
                .filter(|floor| *floor >= current);
            let by_id = reissued.then_some(current);
            if let Some(floor) = by_path.into_iter().chain(by_id).max() {
                self.uidvalidity
                    .insert(id.clone(), self.next_validity(floor)?);
            }
        }
        for id in &diff.mailbox_uids_reset {
            if let Some(key) = live.get(id) {
                let current = self.uidvalidity.get(id).copied().unwrap_or(1);
                let floor = self.vacated.get(key).copied().unwrap_or(1).max(current);
                self.uidvalidity
                    .insert(id.clone(), self.next_validity(floor)?);
            }
        }
        self.paths = live;
        Ok(())
    }
}

/// Bounded ring of recent state transitions.
///
/// Each transition records the (oldState -> newState) pair and the
/// per-resource id sets the mutation touched. `Email/changes` walks
/// from the entry whose `from_state == sinceState` to the head and
/// unions the email-side ids; `Mailbox/changes` does the same for
/// the mailbox-side ids.
///
/// The ring is bounded at [`ChangeLog::MAX_TRANSITIONS`]. Once full,
/// the oldest transition is dropped on every push, which means a
/// `sinceState` that fell off the end now resolves to "unknown" and
/// the caller returns `cannotCalculateChanges`. Bounded retention
/// matches RFC 8620 §5.2: the server is free to forget how to compute
/// changes from arbitrarily-old states.
///
/// The seed state (the value of `Fixture::state` at load time) is
/// recorded separately, since it is no transition's `to_state`. It
/// resolves to the full delta only while it still sits one step before
/// the first retained transition; once the ring has evicted anything,
/// a walk from the seed would silently omit the evicted changes, so the
/// seed becomes unknown like every other evicted state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChangeLog {
    transitions: std::collections::VecDeque<Transition>,
    counter: u64,
    seed: String,
    /// Current state token for this account: the bare `seed` while
    /// `counter == 0`, then `{seed}.{counter}` after the first
    /// mutation. Cached here so `Fixture::state_for` is a plain
    /// borrow rather than a re-format on every reporting site.
    state: String,
    /// Counter of the last transition that left each live email of this
    /// account present (created or touched in place), keyed by email id;
    /// an email absent here has been untouched since load. Kept OUTSIDE
    /// the bounded ring on purpose: the IMAP per-message `MODSEQ` is read
    /// from here, and a value recovered from the ring would fall back to
    /// the baseline once its transition was evicted, so a client that
    /// disconnected at an older `HIGHESTMODSEQ` would have its
    /// `CHANGEDSINCE` skip a change it never saw. Driven by each
    /// transition's derived [`Presence`] ends, not the producer id lists,
    /// so a reissued id and a create-then-destroy resolve correctly.
    email_modseqs: BTreeMap<String, u64>,
    /// Last derived label change, including role changes with no email presence.
    gmail_label_versions: BTreeMap<String, u64>,
    /// Counter of the last transition that left each live record of
    /// this account present, keyed by kind and id; absent = untouched
    /// since load. The same outside-the-ring rule as `email_modseqs`,
    /// for the CalDAV / CardDAV ETags (a record) and the own-lifecycle
    /// half of their CTags (a calendar / contact folder): a validator
    /// recovered from the ring would fall back to its load-time value
    /// once the touching transition was evicted, while the bytes it
    /// validates had moved on.
    record_touches: BTreeMap<(RecordKind, String), u64>,
    /// Counter of the last transition that had a record of the kind
    /// sitting in the container at either end (created, updated,
    /// destroyed in it, or moved in or out), keyed by member kind and
    /// container id. The member half of a CalDAV / CardDAV CTag; never
    /// removed, since a container's history outlives its members.
    container_touches: BTreeMap<(RecordKind, String), u64>,
    /// `to` counter of the newest EVICTED transition that carried Gmail
    /// history content ([`Transition::carries_gmail_history`]), or `0`
    /// when none has been evicted. A Gmail `startHistoryId` whose counter
    /// is at or above this floor is still answerable after eviction: every
    /// transition lost between it and the ring front was mail-free, so it
    /// would have produced no history record. Without it, calendar,
    /// contact or identity churn alone could push a Gmail cursor that saw
    /// no mail change into a full resync.
    gmail_evicted_through: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transition {
    pub from_state: String,
    pub to_state: String,
    pub email_created: Vec<String>,
    pub email_updated: Vec<String>,
    pub email_destroyed: Vec<String>,
    /// Parallel to `email_destroyed`: the `account_id` each destroyed
    /// email belonged to at retire time. Captured at destroy because
    /// the email is gone from the live fixture by the time the
    /// per-account delta walker reads it. Length must equal
    /// `email_destroyed`. Same role as `event_destroyed_parents`.
    pub email_destroyed_accounts: Vec<String>,
    /// Gmail-specific sidecar to `email_updated`: the per-email label-set
    /// delta (Gmail labels added / removed) for each updated email whose
    /// label set actually moved. The generic change log records only
    /// that an email was updated, not which labels changed; the Gmail
    /// `history.list` `labelsAdded` / `labelsRemoved` projection needs
    /// the precise delta (a client applies each label add / remove as a
    /// scope change). Derived by `record_transition` from each email's
    /// label set at the previous transition ([`Observed::emails`]) and
    /// now for the same lifetime, so a multi-op step reports its net
    /// label change. See
    /// `docs/protocols/gmail.md`.
    pub email_label_changes: Vec<EmailLabelChange>,
    /// Message lifetimes that began or ended in this transition, in
    /// lifetime order per id (see [`GmailEvent`]).
    pub gmail_events: Vec<GmailEvent>,
    /// JMAP visibility of every email this transition touched (see
    /// [`JmapVisibility`]). Filled by `record_transition`, never by a
    /// producer.
    pub email_jmap: Vec<JmapVisibility>,
    pub mailbox_created: Vec<String>,
    pub mailbox_updated: Vec<String>,
    pub mailbox_destroyed: Vec<String>,
    /// Parallel to `mailbox_destroyed`. Captured at destroy time.
    pub mailbox_destroyed_accounts: Vec<String>,
    /// Mailboxes whose JMAP counts (`totalEmails` / `unreadEmails` /
    /// `totalThreads` / `unreadThreads`) moved in this transition while
    /// the mailbox itself lived on both sides. Derived by
    /// `record_transition` (see [`Observed::counts`]), never by a
    /// producer. Only `Mailbox/changes` reads it: an entry is an update
    /// there, and a window whose every surviving update came from here
    /// reports the count names as `updatedProperties`.
    pub mailbox_counts_moved: Vec<String>,
    /// Event presence restricted to listed calendars, derived from
    /// both ends of the transition. Used by CalendarEvent/changes and
    /// Graph event subscriptions. Stored presence drives container sync
    /// and record versions across CalDAV unlisting and restoration.
    pub listed_events: Vec<Presence>,
    pub event_created: Vec<String>,
    pub event_updated: Vec<String>,
    pub event_destroyed: Vec<String>,
    /// Parallel to `event_destroyed`: the `calendar_id` each
    /// destroyed event lived in. Captured at destroy time because
    /// the event is gone from the fixture by the time the delta
    /// walker reads it. Lets `event_delta_since` filter tombstones
    /// to a specific calendar so a per-calendar `calendarView/delta`
    /// doesn't surface tombstones for sibling calendars. Length
    /// must equal `event_destroyed`.
    pub event_destroyed_parents: Vec<String>,
    pub calendar_created: Vec<String>,
    pub calendar_updated: Vec<String>,
    pub calendar_destroyed: Vec<String>,
    /// Parallel to `calendar_destroyed`: the `account_id` each
    /// destroyed calendar belonged to.
    pub calendar_destroyed_accounts: Vec<String>,
    pub contact_created: Vec<String>,
    pub contact_updated: Vec<String>,
    pub contact_destroyed: Vec<String>,
    /// Parallel to `contact_destroyed`: the `folder_id` each
    /// destroyed contact lived in. Same role as
    /// `event_destroyed_parents`; lets folder-scoped
    /// `contacts/delta` filter tombstones.
    pub contact_destroyed_parents: Vec<String>,
    pub contact_folder_created: Vec<String>,
    pub contact_folder_updated: Vec<String>,
    pub contact_folder_destroyed: Vec<String>,
    /// Parallel to `contact_folder_destroyed`: the `account_id` each
    /// destroyed contact folder belonged to. Contact folders are the
    /// one folder-like resource that carries no surviving parent to
    /// resolve an account from at destroy time, so the producer must
    /// capture it here (same role as `email_destroyed_accounts`).
    pub contact_folder_destroyed_accounts: Vec<String>,
    pub category_created: Vec<String>,
    pub category_updated: Vec<String>,
    pub category_destroyed: Vec<String>,
    /// Parallel to `category_destroyed`: the `account_id` each
    /// destroyed category belonged to. Categories are flat per-account
    /// with no parent resource, so the producer captures the account
    /// at destroy time.
    pub category_destroyed_accounts: Vec<String>,
    /// Shared-folder ACL grants added by this mutation. An ACL touch
    /// is the one resource that is inherently two-sided: it advances
    /// both the owner's log (its mailbox's sharing changed) and the
    /// grantee's log (a mailbox entered / left its other-users
    /// namespace), so `split_diff_by_account` routes each entry to
    /// both accounts. See [`AclRef`].
    pub acl_granted: Vec<AclRef>,
    /// Shared-folder ACL grants withdrawn by this mutation.
    pub acl_revoked: Vec<AclRef>,
    /// Sending identities (`Fixture::send_as` rows) whose JMAP-visible
    /// fields changed. Identities are fixed at load (never created or
    /// destroyed at runtime), so there is no created / destroyed list.
    pub identity_updated: Vec<String>,
    /// Both ends of every record this transition touched (see
    /// [`Presence`]). Filled by `record_transition`, never by a
    /// producer. Every lifecycle delta walk reads this, not the id lists.
    pub presence: Vec<Presence>,
}

/// One shared-folder ACL touch, as recorded in a [`MutationDiff`] /
/// [`Transition`]. `mailbox_id` + `identifier` name the grant (the
/// same pair the fixture `[[acl]]` table keys on); `owner_account_id`
/// is the mailbox's owning account, captured at mutation time so a
/// revoke - which leaves nothing behind to resolve ownership from -
/// can still be routed to the owner's change log. Same role the
/// `*_destroyed_accounts` sidecars play for the other resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclRef {
    pub mailbox_id: String,
    pub identifier: String,
    pub owner_account_id: String,
}

/// The record kinds whose lifetimes the change log tracks: each can be
/// created and destroyed, and every delta walk over one of them
/// classifies an id by [`Presence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordKind {
    Email,
    Mailbox,
    Calendar,
    Event,
    Contact,
    ContactFolder,
    Category,
    /// A Microsoft Graph message, keyed by [`Email::graph_id`] rather
    /// than the email id: a Graph content edit retires one email and
    /// creates another under the same Graph item, which Graph must see
    /// as one item updated (and a later delete of the replacement as
    /// that item destroyed). Derived from the email presences, never
    /// named by a producer.
    GraphMessage,
}

/// Where a record sat at one end of a transition: its owning account and
/// its containers (one for an event or contact, every membership for a
/// Graph message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub account_id: String,
    pub containers: Vec<String>,
}

impl Placement {
    pub(crate) fn in_container(&self, container: &str) -> bool {
        self.containers.iter().any(|id| id == container)
    }
}

/// One touched record across one transition: where it was before (`None`
/// = did not exist) and where it is after (`None` = gone). Derived by
/// `record_transition` against [`Observed::records`] for every id the
/// diff names, never supplied by a producer.
///
/// This is what makes the change log lifetime-aware. An id is NOT one
/// record's lifetime: a change script may destroy `ev-1` and create a new
/// `ev-1`, a CalDAV client may DELETE a resource and PUT the same href
/// again, a step may create and destroy an id in either order. The
/// producer lists (`*_created` / `*_updated` / `*_destroyed`) say only
/// which ids were touched, not in what order across lists, so no fold
/// over them can tell destroy-then-create (exists at both ends: an
/// update) from create-then-destroy (exists at neither: nothing). The
/// endpoints can, in one rule: a walk takes the window's first `before`
/// and last `after` per id and reports present-at-both as updated,
/// only-after as created, only-before as destroyed, neither as nothing.
/// A per-container walk applies the same rule with "present" meaning
/// "in this container", so a move out tombstones the record where it was
/// and a move in creates it where it went.
///
/// Routed to the log of each end's account; in a log, an end whose
/// account is another one reads as `None` (a record leaving the account
/// is destroyed there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    pub kind: RecordKind,
    pub id: String,
    pub before: Option<Placement>,
    pub after: Option<Placement>,
}

impl Presence {
    /// A mailbox item move has exactly one folder at each end within
    /// one account. Share this test between EWS identity and streaming.
    pub(crate) fn ews_move(&self) -> Option<(&str, &str, &str)> {
        let before = self.before.as_ref()?;
        let after = self.after.as_ref()?;
        let ([from], [to]) = (before.containers.as_slice(), after.containers.as_slice()) else {
            return None;
        };
        (self.kind == RecordKind::GraphMessage
            && before.account_id == after.account_id
            && from != to)
            .then_some((&after.account_id, from, to))
    }

    /// This presence as seen from `account_id`'s log.
    fn relative_to(&self, account_id: &str) -> Self {
        let keep = |p: &Option<Placement>| p.clone().filter(|p| p.account_id == account_id);
        Self {
            kind: self.kind,
            id: self.id.clone(),
            before: keep(&self.before),
            after: keep(&self.after),
        }
    }

    /// Whether either end sat in `container`.
    pub fn touches_container(&self, kind: RecordKind, container: &str) -> bool {
        self.kind == kind
            && [&self.before, &self.after]
                .into_iter()
                .flatten()
                .any(|p| p.in_container(container))
    }
}

/// What [`Fixture::destroy_mailbox_cascade`] does with the messages in
/// the mailbox it destroys. The protocols disagree, so the caller picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberPolicy {
    /// Drop the membership; destroy a message only when it was its last
    /// mailbox. IMAP `DELETE` (the same rule `UID EXPUNGE` applies), and
    /// Gmail `labels.delete` (which strips first, so no member is left).
    UnlinkDestroyOrphans,
    /// Destroy every member outright, other memberships notwithstanding.
    /// Graph permanent folder delete: an Exchange item lives in one
    /// folder, so its folder's permanent removal removes the item. On the
    /// shared fixture this is a cross-protocol deletion - the message
    /// leaves every other mailbox it projects into too.
    DestroyAll,
}

/// One updated email's Gmail label-set delta.
/// `added` / `removed` are Gmail label ids (the `label_ids_for`
/// projection: `INBOX`, `UNREAD`, `STARRED`, `Label_<...>`, ...).
/// Carried alongside `email_updated` so the Gmail `history.list`
/// projection can emit `labelsAdded` / `labelsRemoved` records;
/// every other protocol's `/changes` walker ignores it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmailLabelChange {
    pub message: GmailMessageRef,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Labels on the message before or after the change, for Gmail watches.
    watch_labels: Vec<String>,
}

/// The message and thread ids observed together during one Gmail lifetime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GmailMessageRef {
    pub id: String,
    pub thread_id: String,
}

/// A message and its Gmail labels as observed during its own lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailMessageSnapshot {
    pub email: std::sync::Arc<Email>,
    pub labels: Vec<String>,
}

/// System flags share IMAP's case folding. User labels and categories match exactly.
pub(crate) fn has_system_keyword(keywords: &[String], kw: &str) -> bool {
    keywords.iter().any(|k| k.eq_ignore_ascii_case(kw))
}

pub(crate) fn set_system_keyword(keywords: &mut Vec<String>, kw: &str, present: bool) {
    if !present {
        keywords.retain(|k| !k.eq_ignore_ascii_case(kw));
    } else if !has_system_keyword(keywords, kw) {
        keywords.push(kw.to_owned());
    }
}

/// The fixture keyword spelling IMAP `\Deleted`. RFC 8621 section 4.1.1:
/// a message carrying it MUST NOT be visible over JMAP.
pub const IMAP_DELETED_KEYWORD: &str = "$deleted";

/// One touched email's JMAP visibility across one transition: whether
/// JMAP could see it before (`false` for an email the transition
/// created) and after (`false` for one it destroyed). Recorded by
/// [`Fixture::record_transition`] for every email id the diff names, so
/// the JMAP `Email/changes` / `Thread/changes` walkers can tell a message
/// that appeared or vanished from JMAP (IMAP `\Deleted` toggled) from an
/// ordinary update. `thread_id` survives a destroy, so a gone message's
/// thread is still known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JmapVisibility {
    pub id: String,
    pub account_id: String,
    pub thread_id: String,
    pub before: bool,
    pub after: bool,
}

/// What the fixture looked like at the last recorded transition: the
/// "before" side every derived change-log entry is computed against.
/// Seeded from the loaded fixture ([`Fixture::observe_all`]), so it is
/// part of the reset baseline, and moved forward only by
/// `record_transition`. That makes "every mutation lands inside a
/// transition" load-bearing: a write made outside one is invisible to
/// the next diff against this ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    /// Every email, visible to JMAP or not.
    pub emails: BTreeMap<String, EmailSeen>,
    /// Every live mailbox's JMAP counts as last served.
    pub counts: BTreeMap<String, MailboxCounts>,
    /// Every live record of every [`RecordKind`] and where it sat: the
    /// `before` side of each [`Presence`].
    pub records: BTreeMap<(RecordKind, String), Placement>,
    /// Every live email's [`Email::graph_id`], keyed by email id: the
    /// Graph item a touched email belonged to before the transition.
    pub graph_ids: BTreeMap<String, String>,
    pub(crate) ews: Option<crate::push::ews::MailState>,
}

/// One email as of the last recorded transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailSeen {
    pub account_id: String,
    pub thread_id: String,
    /// [`Email::jmap_visible`].
    pub visible: bool,
    /// [`Fixture::gmail_label_ids`], computed with the mailbox roles of
    /// the time, so a later role change reads as a label change.
    pub labels: Vec<String>,
}

/// The four RFC 8621 section 2.1 Mailbox counts. See
/// [`Fixture::jmap_mailbox_counts`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MailboxCounts {
    pub total_emails: u64,
    pub unread_emails: u64,
    pub total_threads: u64,
    pub unread_threads: u64,
}

/// Identifies a producer's raw id list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RawMutation {
    Created,
    Updated,
    Destroyed,
}

/// Resource-id deltas a single mutator pass produced. Returned by the
/// closure passed to [`Fixture::mutate`]; the caller never constructs
/// transitions directly. An all-empty `MutationDiff` is treated as a
/// no-op: the state token does not bump and no transition is recorded.
///
/// `event_destroyed_parents` / `contact_destroyed_parents` carry the
/// parent (calendar_id / folder_id) for each destroyed id so the
/// per-calendar / per-folder delta walkers can filter tombstones.
/// Producers must push to both vectors at the same time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationDiff {
    /// Apply-time account keyed by record kind, raw list, and entry index.
    /// Ordered steps capture this because a single id can name successive
    /// lifetimes. Single-lifetime producers can use the live fixture and
    /// destroy sidecars for routing.
    pub raw_accounts: BTreeMap<(RecordKind, RawMutation, usize), String>,
    pub email_created: Vec<String>,
    pub email_updated: Vec<String>,
    /// Live messages whose only change was Gmail category membership.
    pub gmail_category_updated: Vec<String>,
    pub email_destroyed: Vec<String>,
    /// Parallel to `email_destroyed`: account_id of each destroyed
    /// email. Producers must push to both vectors at the same time
    /// so the per-account delta walker can filter tombstones.
    pub email_destroyed_accounts: Vec<String>,
    /// Gmail label deltas. Filled by `record_transition`; a producer
    /// leaves it empty (see [`Transition::email_label_changes`]).
    /// Routed per-account by email id in `split_diff_by_account`.
    pub email_label_changes: Vec<EmailLabelChange>,
    /// Ordered observations of emails retired inside a mutation, captured
    /// before their mailbox roles can change. Discarded if the mutation fails.
    pub gmail_retired: Vec<GmailMessageSnapshot>,
    /// Derived by record_transition from presence and retirement
    /// observations, in lifetime order per id. Routed per account by
    /// each event's owner.
    pub gmail_events: Vec<GmailEvent>,
    /// Filled by `record_transition` from the touched email ids; a
    /// producer leaves it empty. Not counted by `is_empty`.
    pub email_jmap: Vec<JmapVisibility>,
    pub mailbox_created: Vec<String>,
    pub mailbox_updated: Vec<String>,
    pub mailbox_destroyed: Vec<String>,
    /// Parallel to `mailbox_destroyed`.
    pub mailbox_destroyed_accounts: Vec<String>,
    /// Filled per account by `record_transition`; a producer leaves it
    /// empty. Not counted by `is_empty`. See
    /// [`Transition::mailbox_counts_moved`].
    pub mailbox_counts_moved: Vec<String>,
    /// Derived by `record_transition`. See [`Transition::listed_events`].
    pub listed_events: Vec<Presence>,
    pub event_created: Vec<String>,
    pub event_updated: Vec<String>,
    pub event_destroyed: Vec<String>,
    pub event_destroyed_parents: Vec<String>,
    pub calendar_created: Vec<String>,
    pub calendar_updated: Vec<String>,
    pub calendar_destroyed: Vec<String>,
    pub calendar_destroyed_accounts: Vec<String>,
    pub contact_created: Vec<String>,
    pub contact_updated: Vec<String>,
    pub contact_destroyed: Vec<String>,
    pub contact_destroyed_parents: Vec<String>,
    pub contact_folder_created: Vec<String>,
    pub contact_folder_updated: Vec<String>,
    pub contact_folder_destroyed: Vec<String>,
    /// Parallel to `contact_folder_destroyed`. Producers must push to
    /// both vectors at the same time so the per-account splitter can
    /// route the tombstone to the right log.
    pub contact_folder_destroyed_accounts: Vec<String>,
    pub category_created: Vec<String>,
    pub category_updated: Vec<String>,
    pub category_destroyed: Vec<String>,
    /// Parallel to `category_destroyed`.
    pub category_destroyed_accounts: Vec<String>,
    /// Shared-folder ACL grants added by this mutation. Routed to
    /// *both* the owning and the granted account (see [`AclRef`]).
    pub acl_granted: Vec<AclRef>,
    /// Shared-folder ACL grants withdrawn by this mutation.
    pub acl_revoked: Vec<AclRef>,
    /// Sending identity ids whose JMAP-visible fields changed. Routed
    /// to the row's account.
    pub identity_updated: Vec<String>,
    /// Mailboxes whose IMAP UID space is reset by this mutation: a new
    /// UIDVALIDITY and its live messages renumbered from 1 (what a
    /// server does after an index rebuild). Applied at commit, inside
    /// `record_transition`, so a step that fails after queuing a reset
    /// leaves the ledger and UID history untouched. Push only through
    /// [`Self::reset_mailbox_uids`], which also records the mailbox in
    /// `mailbox_updated` - that entry is what advances the owning
    /// account's state and routes the transition; this field is not
    /// split per account and does not count toward `is_empty`.
    pub mailbox_uids_reset: Vec<String>,
    /// Filled by `record_transition`; a producer leaves it empty. Not
    /// counted by `is_empty`. See [`Transition::presence`].
    pub presence: Vec<Presence>,
}

impl MutationDiff {
    /// Queue an IMAP UID-space reset of `mailbox_id` (see
    /// [`Self::mailbox_uids_reset`]).
    pub fn reset_mailbox_uids(&mut self, mailbox_id: &str) {
        self.mailbox_uids_reset.push(mailbox_id.to_string());
        self.mailbox_updated.push(mailbox_id.to_string());
    }

    pub fn is_empty(&self) -> bool {
        self.email_created.is_empty()
            && self.email_updated.is_empty()
            && self.gmail_category_updated.is_empty()
            && self.email_destroyed.is_empty()
            && self.mailbox_created.is_empty()
            && self.mailbox_updated.is_empty()
            && self.mailbox_destroyed.is_empty()
            && self.event_created.is_empty()
            && self.event_updated.is_empty()
            && self.event_destroyed.is_empty()
            && self.calendar_created.is_empty()
            && self.calendar_updated.is_empty()
            && self.calendar_destroyed.is_empty()
            && self.contact_created.is_empty()
            && self.contact_updated.is_empty()
            && self.contact_destroyed.is_empty()
            && self.contact_folder_created.is_empty()
            && self.contact_folder_updated.is_empty()
            && self.contact_folder_destroyed.is_empty()
            && self.category_created.is_empty()
            && self.category_updated.is_empty()
            && self.category_destroyed.is_empty()
            && self.acl_granted.is_empty()
            && self.acl_revoked.is_empty()
            && self.identity_updated.is_empty()
    }
}

/// Extract the trailing counter from a `{seed}.{counter}` state token.
/// The bare seed (no trailing `.<n>`, counter 0) yields `0`. Splits on
/// the last `.` so a seed string that itself contains dots still
/// resolves correctly.
fn counter_of_state(state: &str) -> u64 {
    state
        .rsplit_once('.')
        .and_then(|(_, n)| n.parse::<u64>().ok())
        .unwrap_or(0)
}

impl ChangeLog {
    /// Bounded retention. Set to comfortably exceed the longest test
    /// scripts we run (the `lifecycle` and `scale` tests stay below
    /// 100 mutations); pick something high enough that an unrelated
    /// long-running fixture won't trip the eviction path mid-test
    /// but low enough that the per-mutation snapshot stays cheap.
    pub const MAX_TRANSITIONS: usize = 256;

    fn seed(seed_state: &str) -> Self {
        Self {
            transitions: std::collections::VecDeque::new(),
            counter: 0,
            seed: seed_state.to_string(),
            state: seed_state.to_string(),
            email_modseqs: BTreeMap::new(),
            gmail_label_versions: BTreeMap::new(),
            record_touches: BTreeMap::new(),
            container_touches: BTreeMap::new(),
            gmail_evicted_through: 0,
        }
    }

    /// See `record_touches`; `0` = untouched since load.
    fn record_touch(&self, kind: RecordKind, id: &str) -> u64 {
        self.record_touches
            .get(&(kind, id.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// See `container_touches`; `0` = untouched since load.
    fn container_touch(&self, member: RecordKind, container: &str) -> u64 {
        self.container_touches
            .get(&(member, container.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Advance this account's state token by one and return the
    /// `(from, to)` pair. The caller pushes the freshly-built
    /// transition (whose `from_state` / `to_state` must equal this
    /// pair) into the ring.
    fn advance(&mut self) -> (String, String) {
        let from = self.state.clone();
        self.counter += 1;
        self.state = format!("{}.{}", self.seed, self.counter);
        (from, self.state.clone())
    }

    /// Push a freshly-recorded transition, evicting the oldest when
    /// the ring is full (which also retires the seed as a walkable
    /// `sinceState`; see `window`).
    fn push(&mut self, trans: Transition) {
        let counter = counter_of_state(&trans.to_state);
        for p in trans
            .presence
            .iter()
            .filter(|p| p.kind == RecordKind::Email)
        {
            if p.after.is_some() {
                self.email_modseqs.insert(p.id.clone(), counter);
            } else {
                self.email_modseqs.remove(&p.id);
                self.gmail_label_versions.remove(&p.id);
            }
        }
        for change in &trans.email_label_changes {
            self.gmail_label_versions
                .insert(change.message.id.clone(), counter);
        }
        for p in &trans.presence {
            let key = (p.kind, p.id.clone());
            if p.after.is_some() {
                self.record_touches.insert(key, counter);
            } else {
                self.record_touches.remove(&key);
            }
            if matches!(p.kind, RecordKind::Event | RecordKind::Contact) {
                for end in [&p.before, &p.after].into_iter().flatten() {
                    for container in &end.containers {
                        self.container_touches
                            .insert((p.kind, container.clone()), counter);
                    }
                }
            }
        }
        if self.transitions.len() >= ChangeLog::MAX_TRANSITIONS
            && let Some(evicted) = self.transitions.pop_front()
            && evicted.carries_gmail_history()
        {
            self.gmail_evicted_through = counter_of_state(&evicted.to_state);
        }
        self.transitions.push_back(trans);
    }

    /// Counter of the last transition that left `email_id` present, or
    /// `0` (the seed baseline) when none has; plus one, the wire MODSEQ.
    /// See [`Fixture::email_modseq`] and `email_modseqs`.
    fn modseq_for_email(&self, email_id: &str) -> u64 {
        self.email_modseqs.get(email_id).copied().unwrap_or(0) + 1
    }

    /// Walk this account's log for the unfiltered delta of one record
    /// kind between `since` and the current state, by [`Presence`]: an
    /// id present at both ends of the window is updated, at the end only
    /// created, at the start only destroyed, at neither omitted. `None`
    /// when the log cannot answer for `since` (see `window`).
    fn delta_since(&self, since: &str, kind: RecordKind) -> Option<DeltaSet> {
        let ends = presence_ends(self.window(since)?, kind);
        Some(classify(ends, |p| p.is_some()))
    }

    /// The retained transitions after `since`, oldest first, or `None`
    /// when the log cannot say what happened since then.
    ///
    /// `since == state` is the empty window. A retained `from_state`
    /// starts the window there. The seed starts it at the front only
    /// while nothing has been evicted: once the ring has dropped a
    /// transition, the seed is older than the oldest retained state and
    /// a walk from it would silently omit whatever was dropped, so it
    /// resolves to `None` like any other evicted token.
    fn window(&self, since: &str) -> Option<impl Iterator<Item = &Transition>> {
        let skip = self.window_start(since)?;
        Some(self.transitions.iter().skip(skip))
    }

    /// Index of the first transition of [`Self::window`]; the window is
    /// every retained transition from there on.
    fn window_start(&self, since: &str) -> Option<usize> {
        let skip = if since == self.state {
            self.transitions.len()
        } else if since == self.seed
            && u64::try_from(self.transitions.len()).is_ok_and(|n| n == self.counter)
        {
            0
        } else {
            self.transitions
                .iter()
                .position(|t| t.from_state == since)?
        };
        Some(skip)
    }

    /// Delta of one container (a mailbox, calendar or contact folder): the
    /// changes a client holding the container's contents at `since`
    /// needs to reach its contents now. The [`Presence`] rule of
    /// [`Self::delta_since`] with "present" meaning "in `container`": a
    /// record that moved out is destroyed here, one that moved in is
    /// created here, and one that left and came back (or was destroyed
    /// and re-created here under the same id) is updated. Ends come only
    /// from the window's first `before` and last `after`, so an
    /// A -> B -> C walk tombstones in A and reports nothing in B.
    fn container_delta_since(
        &self,
        since: &str,
        kind: RecordKind,
        container: &str,
    ) -> Option<DeltaSet> {
        let ends = presence_ends(self.window(since)?, kind);
        Some(classify(ends, |p| {
            p.is_some_and(|p| p.in_container(container))
        }))
    }
}

/// One id's window ends: its first `before` and last `after`.
type Ends<'a> = (&'a str, Option<&'a Placement>, Option<&'a Placement>);

/// First `before` and last `after` per id of `kind` across `walked`, in
/// first-touch order.
fn presence_ends<'a, I>(walked: I, kind: RecordKind) -> Vec<Ends<'a>>
where
    I: Iterator<Item = &'a Transition>,
{
    let mut ends: Vec<Ends<'a>> = Vec::new();
    let mut index: HashMap<&'a str, usize> = HashMap::new();
    for p in walked.flat_map(|t| &t.presence).filter(|p| p.kind == kind) {
        match index.get(p.id.as_str()) {
            Some(&i) => ends[i].2 = p.after.as_ref(),
            None => {
                index.insert(p.id.as_str(), ends.len());
                ends.push((p.id.as_str(), p.before.as_ref(), p.after.as_ref()));
            }
        }
    }
    ends
}

/// Classify per-id window ends: `present` decides what counts as being
/// there.
fn classify<F>(ends: Vec<Ends<'_>>, present: F) -> DeltaSet
where
    F: Fn(Option<&Placement>) -> bool,
{
    let mut out = DeltaSet::default();
    for (id, before, after) in ends {
        classify_membership(&mut out, id, present(before), present(after));
    }
    out
}

fn classify_membership(out: &mut DeltaSet, id: &str, before: bool, after: bool) {
    match (before, after) {
        (true, true) => out.updated.push(id.to_owned()),
        (false, true) => out.created.push(id.to_owned()),
        (true, false) => out.destroyed.push(id.to_owned()),
        (false, false) => {}
    }
}

impl Fixture {
    /// Borrowing iterator over one account's retained transitions,
    /// oldest first. CalDAV's per-resource ETag / CTag derivation
    /// walks this in reverse to find the last transition that touched
    /// a given event / calendar; the account is resolved from the
    /// calendar / event's owning account. An account with no log yet
    /// yields an empty iterator (the caller falls back to the seed).
    pub fn change_log_transitions_for(
        &self,
        account_id: &str,
    ) -> impl DoubleEndedIterator<Item = &Transition> {
        self.account_logs
            .get(account_id)
            .into_iter()
            .flat_map(|l| l.transitions.iter())
    }

    /// The change-log seed - the state token every account has after
    /// load, before any mutation. Used as the fallback CalDAV state
    /// value when no transition has touched a resource yet.
    pub fn change_log_seed(&self) -> &str {
        &self.state_seed
    }

    /// Current state token for `account_id`: the bare seed when the
    /// account has never been mutated, else `{seed}.{counter}` from
    /// its log. Every per-protocol reporting site resolves the state
    /// it emits through here so a mutation on one account never moves
    /// a sibling's wire token.
    pub fn state_for(&self, account_id: &str) -> &str {
        self.account_logs
            .get(account_id)
            .map(|l| l.state.as_str())
            .unwrap_or(&self.state_seed)
    }

    /// Whether an account's transition log can still walk from this state.
    pub(crate) fn retains_state(&self, account_id: &str, state: &str) -> bool {
        match self.account_logs.get(account_id) {
            Some(log) => log.window_start(state).is_some(),
            None => state == self.state_seed,
        }
    }

    /// Current state token for the primary account. The few genuinely
    /// process-wide reporting sites (the `/test/snapshot-state` +
    /// `/test/fixture/step` admin endpoints) report this rather than any
    /// one resource account's token. NOT the JMAP `sessionState`, which
    /// names the Session object and must not move on data mutations -
    /// see `routes::session_state`.
    pub fn primary_state(&self) -> &str {
        self.state_for(&self.primary_account().id)
    }

    /// CONDSTORE `HIGHESTMODSEQ` for an account: the per-account change
    /// counter plus one. The `+ 1` keeps it `>= 1` (the IMAP client rejects a
    /// MODSEQ of 0) and
    /// matches the Gmail `historyId` convention (`counter + 1`), so a
    /// never-mutated account reports `HIGHESTMODSEQ 1`. Every mutation
    /// that advances the account's log advances this value, which is
    /// what lets a `FETCH (CHANGEDSINCE <modseq>)` see a delta.
    ///
    /// Deliberately account-wide, not per mailbox. RFC 7162 phrases
    /// HIGHESTMODSEQ per mailbox, but a mod-sequence space shared
    /// across mailboxes is allowed, and the account counter is always
    /// `>=` every message `MODSEQ` in every one of the account's
    /// mailboxes and advances on every change to any of them, expunges
    /// included. So no client can miss a change through it; the only
    /// cost is an empty `CHANGEDSINCE` recheck when something else in
    /// the account moved. A per-mailbox value would need a second
    /// derived ledger (per-mailbox membership changes plus an expunge
    /// watermark, with its own reset story) to remove only those
    /// rechecks; weighed and refused. Accepted consequence: a grantee
    /// can watch a shared mailbox's STATUS HIGHESTMODSEQ move with
    /// activity elsewhere in the owner's account (timing only, no
    /// content).
    pub fn imap_highestmodseq(&self, account_id: &str) -> u64 {
        self.account_logs
            .get(account_id)
            .map(|l| l.counter)
            .unwrap_or(0)
            + 1
    }

    /// Per-message CONDSTORE `MODSEQ` for an email: the change counter
    /// of the most recent transition that created or touched it, plus
    /// one (same `+ 1` baseline as [`Self::imap_highestmodseq`]). An
    /// email untouched since load resolves to `1`. Read from the log's
    /// durable per-email map, never from the bounded ring: a client may
    /// stay disconnected holding a `HIGHESTMODSEQ` older than anything
    /// the ring still retains, and its `CHANGEDSINCE` must still see
    /// every message changed after it.
    pub fn email_modseq(&self, account_id: &str, email_id: &str) -> u64 {
        self.account_logs
            .get(account_id)
            .map(|l| l.modseq_for_email(email_id))
            .unwrap_or(1)
    }

    /// The opaque, header-safe DAV validator for a live record (CalDAV
    /// event / CardDAV contact ETag body) owned by `account_id`: the
    /// reset epoch, the counter of the last transition that touched it,
    /// and the account. Read from the log's durable touch map, never
    /// from the bounded ring, so it cannot fall back to its load-time
    /// value after eviction; monotone per account, so it never repeats
    /// for different bytes; carrying the epoch, so a fixture reset (which
    /// rewinds the logs to baseline) cannot reissue a pre-reset tag; and
    /// carrying the account, because counters are per account and a
    /// record that moved accounts must not collide. It names no record:
    /// a tag is only ever compared with the same resource's current tag.
    pub fn dav_record_tag(&self, account_id: &str, kind: RecordKind, id: &str) -> String {
        let n = self
            .account_logs
            .get(account_id)
            .map_or(0, |l| l.record_touch(kind, id));
        self.dav_tag(account_id, n)
    }

    /// The DAV collection validator (CalDAV calendar / CardDAV address
    /// book CTag): as [`Self::dav_record_tag`], over the later of the
    /// collection's own last touch (created, recreated, properties
    /// changed) and the last transition that had a `member` record in it
    /// at either end. Both halves are durable, so a collection that went
    /// A -> B -> A between a client's two reads still reports a new tag.
    pub fn dav_collection_tag(
        &self,
        account_id: &str,
        own: RecordKind,
        member: RecordKind,
        id: &str,
    ) -> String {
        let n = self.account_logs.get(account_id).map_or(0, |l| {
            l.record_touch(own, id).max(l.container_touch(member, id))
        });
        self.dav_tag(account_id, n)
    }

    fn dav_tag(&self, account_id: &str, counter: u64) -> String {
        let hex: String = account_id.bytes().map(|b| format!("{b:02x}")).collect();
        format!("{}-{counter}-{hex}", self.reset_epoch)
    }

    /// The account requests fall back to when they name none. Normalize
    /// guarantees exactly one primary exists, so the unwrap is
    /// structural.
    pub fn primary_account(&self) -> &Account {
        self.accounts
            .iter()
            .find(|a| a.primary)
            .expect("normalize guarantees one primary account")
    }

    /// Borrow the [`Account`] with `id`. Returns None for unknown
    /// ids so callers can map that to the protocol-appropriate
    /// "account not found" error.
    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// Mint a never-before-issued mailbox id (`mock-mailbox-<n>`). Every
    /// protocol's container-create path goes through here. The counter
    /// (`synthetic_mailbox_seq`) only grows, so a create after a delete
    /// gets a fresh id rather than the destroyed one; the live-id probe
    /// covers an authored id that is not of the `mock-mailbox-N` shape
    /// the high-water mark learns from. The first mint after load is
    /// still `mock-mailbox-<declared count + 1>`.
    pub fn mint_mailbox_id(&mut self) -> String {
        loop {
            self.synthetic_mailbox_seq += 1;
            let candidate = format!("mock-mailbox-{}", self.synthetic_mailbox_seq);
            if !self.mailboxes.iter().any(|m| m.id == candidate) {
                return candidate;
            }
        }
    }

    /// Mailboxes scoped to one account. The full
    /// `fixture.mailboxes` field stays public for the few sites
    /// that need a cross-account view (loader, snapshot, lookup
    /// by id); per-protocol handlers should go through this
    /// helper so a future per-account route addition reads as a
    /// one-line argument change rather than a rewrite.
    pub fn mailboxes_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Mailbox> + 'a {
        self.mailboxes
            .iter()
            .filter(move |m| m.account_id == account_id)
    }

    /// Borrow a mailbox by id across all accounts. Used by the IMAP
    /// shared-folder resolver, which starts from an [`AclGrant`]'s
    /// `mailbox_id` and needs the owning account before it can scope
    /// the listing.
    pub fn mailbox_by_id(&self, id: &str) -> Option<&Mailbox> {
        self.mailboxes.iter().find(|m| m.id == id)
    }

    /// ACL grants that make a mailbox visible to `viewer` (i.e. grants
    /// whose `identifier` is `viewer`). Drives the `#user/...` shared-
    /// folder listing and SELECT access check.
    pub fn acls_for_viewer<'a>(
        &'a self,
        viewer: &'a str,
    ) -> impl Iterator<Item = &'a AclGrant> + 'a {
        self.acls.iter().filter(move |a| a.identifier == viewer)
    }

    /// Whether this fixture models a server that shares mailboxes across
    /// accounts at all: any static `[[acl]]` grant, any change-script
    /// `acl_grant` op (a grant that will exist mid-run counts BEFORE its
    /// step fires - the other-users namespace must be advertised from the
    /// first NAMESPACE so a post-attach grant can surface without a
    /// reconnect), or any declared non-personal account. Gates the IMAP
    /// `NAMESPACE` other-users advertisement: a personal-only fixture
    /// models the common personal-server shape (Gmail IMAP, plain
    /// single-user Dovecot) where no `#user/` root exists and a client
    /// never needs to re-poll for shares.
    pub fn imap_advertises_other_namespace(&self) -> bool {
        if !self.acls.is_empty() {
            return true;
        }
        if self.accounts.iter().any(|account| !account.is_personal) {
            return true;
        }
        self.change_script.iter().any(|step| {
            step.ops
                .iter()
                .any(|op| matches!(op, ChangeOp::AclGrant { .. }))
        })
    }

    /// Every ACL grant on `mailbox_id`, in declared order. Drives the
    /// IMAP `GETACL` listing (the owner is added by the caller).
    pub fn acls_for_mailbox<'a>(
        &'a self,
        mailbox_id: &'a str,
    ) -> impl Iterator<Item = &'a AclGrant> + 'a {
        self.acls.iter().filter(move |a| a.mailbox_id == mailbox_id)
    }

    /// The RFC 4314 rights `viewer` holds on `mailbox_id`, or `None`
    /// if the viewer neither owns the mailbox nor holds a grant on it.
    /// The owning account always holds [`OWNER_RIGHTS`].
    pub fn rights_for(&self, mailbox_id: &str, viewer: &str) -> Option<String> {
        let mailbox = self.mailbox_by_id(mailbox_id)?;
        if mailbox.account_id == viewer {
            return Some(OWNER_RIGHTS.to_string());
        }
        self.acls
            .iter()
            .find(|a| a.mailbox_id == mailbox_id && a.identifier == viewer)
            .map(|a| a.rights.clone())
    }

    /// A public folder by id.
    pub fn public_folder(&self, id: &str) -> Option<&PublicFolder> {
        self.public_folders.iter().find(|f| f.id == id)
    }

    /// Public folders whose parent is `parent` (`None` = the top-level
    /// folders that hang off `publicfoldersroot`). Drives the EWS
    /// `FindFolder` hierarchy walk.
    pub fn public_folders_under<'a>(
        &'a self,
        parent: Option<&'a str>,
    ) -> impl Iterator<Item = &'a PublicFolder> + 'a {
        self.public_folders
            .iter()
            .filter(move |f| f.parent_id.as_deref() == parent)
    }

    /// Items in a public folder, in declared order. Drives EWS
    /// `FindItem`.
    pub fn public_items_in<'a>(
        &'a self,
        folder_id: &'a str,
    ) -> impl Iterator<Item = &'a PublicItem> + 'a {
        self.public_items
            .iter()
            .filter(move |i| !i.retired && i.folder_id == folder_id)
    }

    /// A live public-folder item by id, across every folder. Drives EWS
    /// `GetItem`. A retired entry (deleted, or the source side of a
    /// move) is invisible here.
    pub fn public_item(&self, id: &str) -> Option<&PublicItem> {
        self.public_items.iter().find(|i| !i.retired && i.id == id)
    }

    pub(crate) fn public_pim_item(
        &self,
        id: &str,
    ) -> Option<(&PublicFolder, &public_pim::PublicPim)> {
        self.public_folders.iter().find_map(|folder| {
            folder
                .pim_items
                .iter()
                .find(|item| item.id == id)
                .map(|item| (folder, item))
        })
    }

    /// Mutable twin of [`Self::public_item`], for the EWS write surface.
    pub fn public_item_mut(&mut self, id: &str) -> Option<&mut PublicItem> {
        self.public_items
            .iter_mut()
            .find(|i| !i.retired && i.id == id)
    }

    /// A fresh public item id (`pubitem-N`) that no entry - live OR
    /// retired - has ever held in this run. Retired entries stay in
    /// `public_items` precisely so their ids stay reserved: `public_items`
    /// only grows between resets, so scanning it is a complete record of
    /// every id issued, and an id a client still holds from before a move
    /// or delete can never come to name a different item. `None` only on
    /// counter exhaustion.
    pub fn mint_public_item_id(&self) -> Option<String> {
        let mut n = u64::try_from(self.public_items.len())
            .ok()?
            .checked_add(1)?;
        loop {
            let id = format!("pubitem-{n}");
            if !self.public_items.iter().any(|i| i.id == id) && self.public_pim_item(&id).is_none()
            {
                return Some(id);
            }
            n = n.checked_add(1)?;
        }
    }

    /// A public-folder attachment by its EWS `AttachmentId` (the
    /// fixture `blob_id`), across every item. Drives EWS
    /// `GetAttachment`, which addresses an attachment by id alone with
    /// no item context - the loader enforces org-wide uniqueness of
    /// public attachment blob ids so this lookup is unambiguous.
    /// Returns the owning item alongside the attachment so the
    /// response can name it.
    pub fn public_attachment(&self, attachment_id: &str) -> Option<(&PublicItem, &Attachment)> {
        self.public_items
            .iter()
            .filter(|it| !it.retired)
            .find_map(|it| {
                it.attachments
                    .iter()
                    .find(|a| a.blob_id == attachment_id)
                    .map(|a| (it, a))
            })
    }

    /// Emails scoped to one account.
    pub fn emails_for<'a>(&'a self, account_id: &'a str) -> impl Iterator<Item = &'a Email> + 'a {
        self.emails
            .iter()
            .filter(move |e| e.account_id == account_id)
    }

    /// Inventory rows may include explicitly staged retired emails.
    pub fn inventory_emails_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Email> + 'a {
        self.emails_for(account_id).chain(
            self.account_logs
                .stale_inventory
                .values()
                .map(|(email, _)| email.as_ref())
                .filter(move |email| email.account_id == account_id),
        )
    }

    /// Called after committing the retirement so the expiry is based on its
    /// account's new counter. A live replacement takes precedence immediately.
    pub(crate) fn retain_retired_inventory(&mut self, email: std::sync::Arc<Email>, window: u32) {
        if !self.observed.emails.contains_key(&email.id) {
            let expires_at = self.gmail_history_id(&email.account_id) - 1 + u64::from(window);
            self.account_logs
                .stale_inventory
                .insert(email.id.clone(), (email, expires_at));
        }
    }

    /// Calendars scoped to one account.
    pub fn calendars_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Calendar> + 'a {
        self.calendars
            .iter()
            .filter(move |c| c.account_id == account_id)
    }

    /// Stored events scoped to one account, including rows retained for
    /// CalDAV restoration. Wire lookups must restrict results to
    /// listed calendars, including when filtering by a resolved id.
    pub fn events_for<'a>(&'a self, account_id: &'a str) -> impl Iterator<Item = &'a Event> + 'a {
        self.events
            .iter()
            .filter(move |e| e.account_id == account_id)
    }

    /// Whether the account currently lists this calendar.
    pub(crate) fn calendar_listed(&self, account_id: &str, calendar_id: &str) -> bool {
        self.calendars_for(account_id).any(|c| c.id == calendar_id)
    }

    pub(crate) fn event_listed(&self, event: &Event) -> bool {
        self.calendar_listed(&event.account_id, &event.calendar_id)
    }

    pub(crate) fn listed_events_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Event> + 'a {
        self.events_for(account_id)
            .filter(|event| self.event_listed(event))
    }

    /// Contact folders scoped to one account.
    pub fn contact_folders_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a ContactFolder> + 'a {
        self.contact_folders
            .iter()
            .filter(move |c| c.account_id == account_id)
    }

    /// The contact folder marked as this account's default.
    pub fn default_contact_folder<'a>(&'a self, account_id: &'a str) -> Option<&'a ContactFolder> {
        self.contact_folders_for(account_id).find(|f| f.is_default)
    }

    /// Contacts scoped to one account.
    pub fn contacts_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Contact> + 'a {
        self.contacts
            .iter()
            .filter(move |c| c.account_id == account_id)
    }

    /// Google contact groups scoped to one account.
    pub fn contact_groups_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a ContactGroup> + 'a {
        self.contact_groups
            .iter()
            .filter(move |g| g.account_id == account_id)
    }

    /// Google `otherContacts` scoped to one account.
    pub fn other_contacts_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a OtherContact> + 'a {
        self.other_contacts
            .iter()
            .filter(move |c| c.account_id == account_id)
    }

    /// Directory (GAL) people scoped to one account.
    pub fn directory_people_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a DirectoryPerson> + 'a {
        self.directory_people.iter().filter_map(move |d| match d {
            DirectoryEntry::Person(p) if p.account_id == account_id => Some(p),
            _ => None,
        })
    }

    /// Whether `account_id` may read its directory: its explicit
    /// `[[account]] directory` declaration, else whether it has any
    /// directory people at all (judged on the unfiltered rows, so a
    /// permitted search with no matches is an empty page, not a 403).
    pub fn directory_permitted(&self, account_id: &str) -> bool {
        self.directory_people
            .iter()
            .find_map(|d| match d {
                DirectoryEntry::Access {
                    account_id: a,
                    permitted,
                } if a == account_id => Some(*permitted),
                _ => None,
            })
            .unwrap_or_else(|| self.directory_people_for(account_id).next().is_some())
    }

    /// Categories scoped to one account.
    pub fn categories_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Category> + 'a {
        self.categories
            .iter()
            .filter(move |c| c.account_id == account_id)
    }

    /// SendAs identities scoped to one account.
    pub fn send_as_for<'a>(&'a self, account_id: &'a str) -> impl Iterator<Item = &'a SendAs> + 'a {
        self.send_as
            .iter()
            .filter(move |s| s.account_id == account_id)
    }

    /// Read-only view of the per-mailbox UID history. Returns the
    /// empty slice for an unknown mailbox (no email has ever lived
    /// there).
    pub fn uid_history(&self, mailbox_id: &str) -> &[Option<String>] {
        self.mailbox_uid_history
            .get(mailbox_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Predicted next UID for `mailbox_id`. Equals
    /// `uid_history.len() + 1`; only grows under one UIDVALIDITY,
    /// regardless of deletes / moves. A UID-space reset
    /// ([`MutationDiff::reset_mailbox_uids`]) shrinks it together with
    /// a UIDVALIDITY bump.
    pub fn uidnext(&self, mailbox_id: &str) -> u32 {
        u32::try_from(self.uid_history(mailbox_id).len() + 1).expect("uidnext fits in u32")
    }

    /// IMAP UIDVALIDITY of the live mailbox `mailbox_id`: 1 for every
    /// first incarnation, strictly greater for a mailbox recreated at a
    /// path (or under an id) an earlier incarnation held. See
    /// [`MailboxIncarnations`].
    pub fn imap_uidvalidity(&self, mailbox_id: &str) -> u32 {
        let inc = &self.account_logs.incarnations;
        inc.offset() + inc.uidvalidity.get(mailbox_id).copied().unwrap_or(1)
    }

    /// The opt-in UIDVALIDITY epoch every reported value is offset by
    /// (see [`MailboxIncarnations`]); `None` unless set.
    pub fn uidvalidity_epoch(&self) -> Option<u32> {
        self.account_logs.incarnations.epoch
    }

    /// Set the UIDVALIDITY epoch. Refused (returning `false`, nothing
    /// changed) when the offset would leave the ledger too little
    /// headroom for later resets and recreates; `run.rs` checks the CLI
    /// value against [`MAX_UIDVALIDITY_EPOCH`] up front.
    pub fn set_uidvalidity_epoch(&mut self, epoch: u32) -> bool {
        if epoch > MAX_UIDVALIDITY_EPOCH {
            return false;
        }
        self.account_logs.incarnations.epoch = Some(epoch);
        true
    }

    /// Prepare a rewind from the current image. The caller holds the
    /// fixture write guard through this check and the eventual swap.
    pub(crate) fn rewound(&self, baseline: &Self) -> Result<Self, &'static str> {
        let epoch = if self.uidvalidity_epoch().is_some() {
            let high_water = self.uidvalidity_high_water();
            high_water
                .checked_add(baseline.account_logs.incarnations.max_validity())
                .ok_or("UIDVALIDITY is exhausted")?;
            Some(high_water)
        } else {
            None
        };
        let mut rewound = baseline.clone();
        rewound.account_logs.incarnations.epoch = epoch;
        // Even a deterministic rewind invalidates existing selections.
        rewound.reset_epoch = self.reset_epoch + 1;
        Ok(rewound)
    }

    /// Highest UIDVALIDITY for any mailbox or path (live, destroyed or
    /// vacated), including the epoch.
    pub fn uidvalidity_high_water(&self) -> u32 {
        let inc = &self.account_logs.incarnations;
        inc.offset() + inc.max_validity()
    }

    /// Check the complete proposed tree before anything is published.
    /// Close to UIDVALIDITY exhaustion, preflight the exact ledger
    /// changes with the same calculation used at commit.
    pub(crate) fn check_mailbox_edit(
        &self,
        mailboxes: &[Mailbox],
        diff: &MutationDiff,
    ) -> Result<(), String> {
        crate::mailbox_tree::validate(mailboxes)?;
        if !self.uidvalidity_has_headroom() {
            self.account_logs
                .incarnations
                .clone()
                .advance(Self::live_mailbox_paths(mailboxes), diff)?;
        }
        Ok(())
    }

    fn live_mailbox_paths(mailboxes: &[Mailbox]) -> HashMap<String, (String, String)> {
        let mut paths =
            crate::mailbox_tree::imap_paths(mailboxes).expect("live mailbox tree is valid");
        mailboxes
            .iter()
            .map(|m| {
                let path = paths
                    .remove(m.id.as_str())
                    .expect("every mailbox has a path");
                (
                    m.id.clone(),
                    (m.account_id.clone(), path.to_ascii_lowercase()),
                )
            })
            .collect()
    }

    /// Snapshot live paths after loading a fixture.
    pub fn observe_mailbox_paths(&mut self) {
        self.account_logs.incarnations.paths = Self::live_mailbox_paths(&self.mailboxes);
    }

    fn track_mailbox_incarnations(&mut self, diff: &MutationDiff) {
        if diff.mailbox_created.is_empty()
            && diff.mailbox_updated.is_empty()
            && diff.mailbox_destroyed.is_empty()
            && diff.mailbox_uids_reset.is_empty()
        {
            return;
        }
        let inc = &mut self.account_logs.incarnations;
        inc.advance(Self::live_mailbox_paths(&self.mailboxes), diff)
            .expect("UIDVALIDITY headroom is checked before committing a mailbox edit");
        // A destroyed mailbox loses its UID history. A same-transition
        // reissue keeps already allocated slots under its new validity.
        for id in &diff.mailbox_destroyed {
            if !inc.paths.contains_key(id) {
                self.mailbox_uid_history.remove(id);
            }
        }
        for id in &diff.mailbox_uids_reset {
            if inc.paths.contains_key(id)
                && let Some(history) = self.mailbox_uid_history.get_mut(id)
            {
                history.retain(Option::is_some);
            }
        }
    }

    /// A path arrival or an id reissue can raise the maximum by one,
    /// followed by one more for an explicit reset in the same diff.
    fn uidvalidity_has_headroom(&self) -> bool {
        self.uidvalidity_high_water() <= u32::MAX - 2
    }

    /// Allocate the next UID slot in `mailbox_id` for `email_id`.
    /// Pushes onto the history (slot index = uid - 1) and returns
    /// the assigned UID. Callers must invoke this whenever an
    /// email gains membership in a mailbox: load-time declaration,
    /// JMAP `Email/set` create / mailboxIds add, change-script
    /// `EmailCreate` / `EmailMove`, IMAP `UID COPY`.
    pub fn assign_uid(&mut self, mailbox_id: &str, email_id: String) -> u32 {
        let history = self
            .mailbox_uid_history
            .entry(mailbox_id.to_string())
            .or_default();
        history.push(Some(email_id));
        u32::try_from(history.len()).expect("uid fits in u32")
    }

    /// The live UID `email_id` holds in `mailbox_id`, if any.
    pub fn live_uid(&self, mailbox_id: &str, email_id: &str) -> Option<u32> {
        self.uid_history(mailbox_id)
            .iter()
            .position(|slot| slot.as_deref() == Some(email_id))
            .map(|i| u32::try_from(i + 1).expect("uid fits in u32"))
    }

    /// Mark the slot holding `email_id` in `mailbox_id` as retired
    /// (`None`). Idempotent: missing email or mailbox is a no-op.
    /// A given email is in a mailbox at most once (the loader and
    /// `email_move_op` reject a duplicated `mailbox_ids` entry, and
    /// every runtime writer adds a membership only when absent), so
    /// the first matching slot wins. The slot is never reclaimed; UIDs
    /// past it stay assigned.
    pub fn retire_uid(&mut self, mailbox_id: &str, email_id: &str) {
        if let Some(history) = self.mailbox_uid_history.get_mut(mailbox_id) {
            for slot in history.iter_mut() {
                if slot.as_deref() == Some(email_id) {
                    *slot = None;
                    break;
                }
            }
        }
    }

    /// Sync per-mailbox UID assignments after an in-place edit to
    /// `email.mailbox_ids`: assign UIDs in newly-joined mailboxes
    /// and retire UIDs in newly-left ones. Handy for the JMAP /
    /// change-script paths that apply a JSON patch and don't track
    /// the membership diff explicitly.
    pub fn sync_mailbox_uids(
        &mut self,
        email_id: &str,
        old_mailboxes: &[String],
        new_mailboxes: &[String],
    ) {
        for old in old_mailboxes {
            if !new_mailboxes.iter().any(|n| n == old) {
                self.retire_uid(old, email_id);
            }
        }
        for new in new_mailboxes {
            if !old_mailboxes.iter().any(|o| o == new) {
                self.assign_uid(new, email_id.to_string());
            }
        }
    }

    /// Rebuild `mailbox_uid_history` from the current `emails`
    /// list, treating each email's membership in each mailbox as a
    /// fresh load-time declaration. Used by hand-built test
    /// fixtures (the canonical loader does this in
    /// `normalize_with_files`); not for production mutation paths,
    /// which must use `assign_uid` / `retire_uid` so existing UIDs
    /// stay stable.
    #[doc(hidden)]
    pub fn rebuild_uid_history(&mut self) {
        self.mailbox_uid_history.clear();
        for email in &self.emails {
            for mb in &email.mailbox_ids {
                self.mailbox_uid_history
                    .entry(mb.clone())
                    .or_default()
                    .push(Some(email.id.clone()));
            }
        }
        self.observe_mailbox_paths();
    }
}

/// What changed for one record kind over the half-open range
/// `(from, to]`, classified per id by its [`Presence`] at the window's
/// two ends (the RFC 8620 section 5.2 net result): an id that did not
/// exist at either end is omitted (the caller never knew it existed),
/// one that existed at both is updated even if it was destroyed and
/// re-created under the same id in between.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaSet {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
}

impl Fixture {
    /// Mint a never-before-issued event id (`mock-event-<n>`). Same rule
    /// as [`Self::mint_mailbox_id`]: the counter only grows,
    /// `record_transition` teaches it every `mock-event-N` any path
    /// created (a change script or a CalDAV PUT may author one), and the
    /// live-id probe covers an authored id it has not seen yet. Reset
    /// only via `/test/fixture/reset` (which restores the post-load
    /// baseline).
    pub fn mint_event_id(&mut self) -> String {
        loop {
            self.synthetic_event_seq += 1;
            let candidate = format!("mock-event-{}", self.synthetic_event_seq);
            if !self.events.iter().any(|e| e.id == candidate) {
                return candidate;
            }
        }
    }

    /// Mint a never-before-issued email id (`mock-email-<n>`). Same rule
    /// as [`Self::mint_mailbox_id`]: the counter only grows,
    /// `record_transition` teaches it every `mock-email-N` id any path
    /// created (a change script may author one), and the live-id probe
    /// covers an authored id the high-water mark has not seen yet. A
    /// candidate whose generated blob ids an authored id or attachment
    /// already spells, or that a Graph content edit retired
    /// ([`Self::replaced_email_ids`]), is skipped too (see [`blob_ids`]).
    /// Reserve scripted creates even before their steps run.
    pub fn mint_email_id(&mut self) -> String {
        loop {
            self.synthetic_email_seq += 1;
            let candidate = format!("mock-email-{}", self.synthetic_email_seq);
            if !self.scripted_email_conflict(&candidate)
                && !self.emails.iter().any(|e| e.id == candidate)
                && self.id_alias(&candidate).is_none()
            {
                return candidate;
            }
        }
    }

    /// Default `received_at` for a message delivered from raw RFC 822
    /// bytes with no timestamp of its own: the newest `received_at` in
    /// the whole fixture, or `2026-01-01T00:00:00Z` when it holds no
    /// mail. Fixture-wide rather than per-account on purpose - it is a
    /// deterministic anchor, not a chronology claim; a caller that
    /// needs a specific time supplies one.
    pub fn delivery_anchor(&self) -> Timestamp {
        self.emails
            .iter()
            .map(|e| e.received_at)
            .max()
            .unwrap_or_else(|| {
                "2026-01-01T00:00:00Z"
                    .parse::<Timestamp>()
                    .expect("hardcoded RFC3339")
            })
    }

    /// Category-side analogue of [`Self::mint_event_id`]. Drives
    /// Graph master category creation under `/me` and `/users/{userId}`.
    /// Both routes allocate an id here when the client omits it. With
    /// `quirks.graph.client_category_ids`, a supplied id bypasses allocation.
    pub fn mint_category_id(&mut self) -> String {
        loop {
            self.synthetic_category_seq += 1;
            let candidate = format!("mock-category-{}", self.synthetic_category_seq);
            if !self.categories.iter().any(|c| c.id == candidate) {
                return candidate;
            }
        }
    }

    /// Contact-side analogue of [`Self::mint_event_id`]. Drives every
    /// server-side contact create that names no id.
    pub fn mint_contact_id(&mut self) -> String {
        loop {
            self.synthetic_contact_seq += 1;
            let candidate = format!("mock-contact-{}", self.synthetic_contact_seq);
            if !self.contacts.iter().any(|c| c.id == candidate) {
                return candidate;
            }
        }
    }

    /// Destroy mailbox `mailbox_id` together with everything that refers
    /// to it, recording it all into `diff`. Called from inside a
    /// `mutate` closure by every protocol delete that removes a mailbox
    /// still holding messages (IMAP `DELETE`, Graph permanent folder
    /// delete, Gmail `labels.delete`), so none of them leaves an email
    /// naming a mailbox that no longer exists.
    ///
    /// The CALLER decides the protocol's semantics: it refuses or
    /// re-parents children first (a child would be left with a dangling
    /// `parent_id`, so this panics in debug if one remains), and picks
    /// what happens to member messages through `members`. Each member
    /// either loses the membership (recorded as `email_updated` plus its
    /// Gmail label delta) or is destroyed (UID slots retired in every mailbox it was in, owner
    /// recorded in the parallel sidecar). Every `[[acl]]` grant on the
    /// mailbox is revoked and any stored Gmail label color dropped.
    pub fn destroy_mailbox_cascade(
        &mut self,
        mailbox_id: &str,
        members: MemberPolicy,
        diff: &mut MutationDiff,
    ) {
        let Some(mailbox) = self.mailbox_by_id(mailbox_id).cloned() else {
            return;
        };
        debug_assert!(
            !self
                .mailboxes
                .iter()
                .any(|m| m.parent_id.as_deref() == Some(mailbox_id)),
            "destroy_mailbox_cascade: caller left children under {mailbox_id:?}"
        );
        let member_ids: Vec<String> = self
            .emails
            .iter()
            .filter(|e| e.mailbox_ids.iter().any(|m| m == mailbox_id))
            .map(|e| e.id.clone())
            .collect();
        for eid in member_ids {
            let Some(idx) = self.emails.iter().position(|e| e.id == eid) else {
                continue;
            };
            let sole = self.emails[idx].mailbox_ids.iter().all(|m| m == mailbox_id);
            let destroy = match members {
                MemberPolicy::DestroyAll => true,
                MemberPolicy::UnlinkDestroyOrphans => sole,
            };
            if destroy {
                let email = self.emails.remove(idx);
                for mb in &email.mailbox_ids {
                    self.retire_uid(mb, &email.id);
                }
                diff.email_destroyed.push(email.id.clone());
                diff.email_destroyed_accounts.push(email.account_id.clone());
                self.observe_email_retirement(email, diff);
            } else {
                self.emails[idx].mailbox_ids.retain(|m| m != mailbox_id);
                self.retire_uid(mailbox_id, &eid);
                diff.email_updated.push(eid);
            }
        }
        let owner = mailbox.account_id.clone();
        let mut kept = Vec::with_capacity(self.acls.len());
        for acl in std::mem::take(&mut self.acls) {
            if acl.mailbox_id == mailbox_id {
                diff.acl_revoked.push(AclRef {
                    mailbox_id: acl.mailbox_id,
                    identifier: acl.identifier,
                    owner_account_id: owner.clone(),
                });
            } else {
                kept.push(acl);
            }
        }
        self.acls = kept;
        // The Gmail label row, if any, is pruned at the transition
        // boundary unless a keyword backing keeps the label alive.
        self.mailboxes.retain(|m| m.id != mailbox_id);
        diff.mailbox_destroyed.push(mailbox_id.to_string());
        diff.mailbox_destroyed_accounts.push(owner);
    }

    /// Store an uploaded blob and return its minted `blobId`. The id
    /// is `uploadblob-N`, N counting up from one past the current store
    /// size to the first id neither an upload nor any email attachment
    /// carries at allocation time, so it is deterministic for a given
    /// request sequence (the store is insert-only short of
    /// `/test/fixture/reset`). Scripted attachments and messages carried
    /// in the public tree also reserve their ids. Drives JMAP `Blob/upload`.
    pub fn store_uploaded_blob(
        &mut self,
        account_id: String,
        content_type: String,
        data: Vec<u8>,
    ) -> String {
        // Skip any id an attachment already carries (a fixture or change
        // script may author `uploadblob-N`): an upload and a stored
        // attachment sharing an id would make the download route serve
        // one payload under the id another resolves to.
        let mut n = self.uploaded_blobs.len() + 1;
        let blob_id = loop {
            let candidate = format!("uploadblob-{n}");
            let taken = self.uploaded_blobs.contains_key(&candidate)
                || self.attachment_id_reserved(&candidate);
            if !taken {
                break candidate;
            }
            n += 1;
        };
        self.uploaded_blobs.insert(
            blob_id.clone(),
            UploadedBlob {
                account_id,
                content_type,
                data,
            },
        );
        blob_id
    }

    /// An uploaded blob of `account_id`, if one exists under `blob_id`.
    pub fn uploaded_blob(&self, account_id: &str, blob_id: &str) -> Option<&UploadedBlob> {
        self.uploaded_blobs
            .get(blob_id)
            .filter(|b| b.account_id == account_id)
    }

    /// Apply a mutation, record its transition, and bump `state`.
    /// The closure is the only thing allowed to touch the fixture
    /// fields; it returns the resource-id diff so we can capture it
    /// without re-walking the (potentially large) email/mailbox
    /// vectors. An all-empty diff is a no-op (no state bump, no
    /// transition recorded) so that idempotent set-calls (e.g. an
    /// `update` block that only patches keywords already present)
    /// stay observable as "nothing changed".
    ///
    /// Most callers want this shape. The change-script step path
    /// in `routes.rs` already mutates the fixture in place across
    /// many ops and only needs to record the cumulative transition
    /// at the end; that path uses [`Self::record_transition`]
    /// directly.
    pub fn mutate<F>(&mut self, f: F) -> Transition
    where
        F: FnOnce(&mut Fixture) -> MutationDiff,
    {
        let diff = f(self);
        self.record_transition(diff)
    }

    /// Record a `MutationDiff` against the current fixture state:
    /// bump `state`, append a `Transition` to the change_log, and
    /// return the recorded transition. Public so callers that have
    /// already mutated the fixture in place (the change-script step
    /// applier in particular) can capture the cumulative diff
    /// without going through `mutate`'s closure dance.
    ///
    /// All-empty diff stays a no-op (no state bump, no transition
    /// appended); the returned transition has `from == to` and
    /// empty id sets so callers reporting `oldState` / `newState`
    /// see "nothing changed".
    pub fn record_transition(&mut self, diff: MutationDiff) -> Transition {
        // The aggregate (cross-account) transition we hand back keeps
        // every id the mutation touched and reports the *primary*
        // account's pre/post state. No caller reads the aggregate's
        // from/to for a per-account `newState` (set handlers resolve
        // that via `state_for`; the admin step path reports
        // `primary_state`), but tying it to the primary keeps it
        // meaningful for a single-account fixture (the common case).
        let agg_from = self.primary_state().to_string();
        if diff.is_empty() {
            return transition_from_diff(agg_from.clone(), agg_from, MutationDiff::default());
        }
        self.track_mailbox_incarnations(&diff);
        // Every writer can retire an event or remove a recurrence slot.
        // Reusing the id or generating the slot again starts it clean.
        for id in &diff.event_destroyed {
            self.account_logs.caldav_residue.remove(id);
        }
        for id in &diff.event_updated {
            if let Some(lines) = self.account_logs.caldav_residue.get_mut(id)
                && !lines.detached.is_empty()
                && let Some(event) = self.events.iter().find(|e| e.id == *id)
            {
                let series = crate::recurrence::Series::of(event).slots_only();
                lines.detached.retain(|stamp, _| {
                    series.recurs() && series.slot_at(stamp).is_some_and(|slot| !slot.excluded)
                });
            }
        }
        // Reissuing the id ends the old inventory lifetime even if the
        // replacement is also destroyed inside this transition.
        for id in &diff.email_created {
            self.account_logs.stale_inventory.remove(id);
        }

        for (id, account) in diff
            .email_destroyed
            .iter()
            .zip(&diff.email_destroyed_accounts)
        {
            if let Some(gmail) = self.account_logs.gmail.get_mut(account) {
                gmail.retire_draft_message(id);
            }
        }
        // Learn every synthesized-shape mailbox id any path created,
        // live or not (created-and-destroyed in one diff counts), so
        // `mint_mailbox_id` never reissues it.
        let created_max = max_mock_seq(
            diff.mailbox_created.iter().map(String::as_str),
            "mock-mailbox-",
        );
        self.synthetic_mailbox_seq = self.synthetic_mailbox_seq.max(created_max);
        let created_email_max =
            max_mock_seq(diff.email_created.iter().map(String::as_str), "mock-email-");
        self.synthetic_email_seq = self.synthetic_email_seq.max(created_email_max);
        let created_event_max =
            max_mock_seq(diff.event_created.iter().map(String::as_str), "mock-event-");
        self.synthetic_event_seq = self.synthetic_event_seq.max(created_event_max);
        let created_contact_max = max_mock_seq(
            diff.contact_created.iter().map(String::as_str),
            "mock-contact-",
        );
        self.synthetic_contact_seq = self.synthetic_contact_seq.max(created_contact_max);
        let created_category_max = max_mock_seq(
            diff.category_created.iter().map(String::as_str),
            "mock-category-",
        );
        self.synthetic_category_seq = self.synthetic_category_seq.max(created_category_max);
        let mut diff = diff;
        debug_assert!(
            diff.email_jmap.is_empty()
                && diff.email_label_changes.is_empty()
                && diff.gmail_events.is_empty()
                && diff.mailbox_counts_moved.is_empty()
                && diff.presence.is_empty()
                && diff.listed_events.is_empty(),
            "derived diff fields are filled by record_transition, not by a producer"
        );
        let (email_jmap, label_changes, previous_emails) = self.observe_emails(&diff);
        diff.email_jmap = email_jmap;
        diff.email_label_changes = label_changes;
        diff.presence = self.observe_presence(&diff);
        diff.listed_events = self.observe_listed_events(&diff.presence);
        let mut ews_events = self.observed.ews.take().map(|mut observed| {
            let events = observed.observe(self, &diff.presence);
            self.observed.ews = Some(observed);
            events
        });
        self.observe_gmail_lifetimes(&mut diff, &previous_emails);
        let touched: Vec<String> = diff
            .email_created
            .iter()
            .chain(&diff.email_updated)
            .cloned()
            .collect();
        self.gmail_register_keywords(touched.iter());
        self.gmail_prune_labels();
        // Route raw entries by owning account and project each derived
        // presence into the accounts at its two ends.
        let touches_mail = !(diff.email_created.is_empty()
            && diff.email_updated.is_empty()
            && diff.email_destroyed.is_empty()
            && diff.mailbox_created.is_empty()
            && diff.mailbox_updated.is_empty()
            && diff.mailbox_destroyed.is_empty());
        let mut per_account = self.split_diff_by_account(diff.clone());
        if touches_mail {
            for (account_id, sub) in &mut per_account {
                sub.mailbox_counts_moved = self.observe_counts(account_id, sub);
                diff.mailbox_counts_moved
                    .extend(sub.mailbox_counts_moved.iter().cloned());
                // A count move is an update of a mailbox that lived across
                // the transition; give it a presence so the lifecycle walk
                // sees it, unless a producer already touched the mailbox.
                for id in &sub.mailbox_counts_moved {
                    let has = sub
                        .presence
                        .iter()
                        .any(|p| p.kind == RecordKind::Mailbox && &p.id == id);
                    if has {
                        continue;
                    }
                    let place = Some(Placement {
                        account_id: account_id.clone(),
                        containers: Vec::new(),
                    });
                    let p = Presence {
                        kind: RecordKind::Mailbox,
                        id: id.clone(),
                        before: place.clone(),
                        after: place,
                    };
                    diff.presence.push(p.clone());
                    sub.presence.push(p);
                }
            }
            // A destroyed mailbox leaves the ledger, unless the same id was
            // created again in this diff: then the counts just observed
            // are the new mailbox's baseline.
            for id in &diff.mailbox_destroyed {
                if !self.mailboxes.iter().any(|m| &m.id == id) {
                    self.observed.counts.remove(id);
                }
            }
        }
        let agg_diff = diff;
        let seed = self.state_seed.clone();
        let capture_push = self.account_logs.pending_pushes.is_some();
        for (account_id, sub) in per_account {
            let log = self
                .account_logs
                .entry(account_id.clone())
                .or_insert_with(|| ChangeLog::seed(&seed));
            let (from, to) = log.advance();
            let trans = transition_from_diff(from, to, sub);
            let notification = capture_push.then(|| {
                (
                    trans.gmail_change_labels(),
                    trans
                        .presence
                        .iter()
                        .filter(|p| {
                            matches!(p.kind, RecordKind::GraphMessage | RecordKind::Contact)
                        })
                        .chain(&trans.listed_events)
                        .cloned()
                        .collect(),
                    !trans.listed_events.is_empty(),
                )
            });
            log.push(trans);
            if let Some((gmail_change_labels, graph_changes, listed_events_changed)) = notification
            {
                // Removing the last calendar can still change CalendarEvent state.
                let has_calendars =
                    listed_events_changed || self.calendars_for(&account_id).next().is_some();
                let has_contacts = self.contact_folders_for(&account_id).next().is_some();
                let push = crate::push::AccountPush {
                    email_address: self
                        .account(&account_id)
                        .map(|a| a.name.clone())
                        .unwrap_or_default(),
                    state: self.state_for(&account_id).to_string(),
                    history_id: self.gmail_history_id(&account_id),
                    gmail_change_labels,
                    has_calendars,
                    has_contacts,
                    graph_changes,
                    ews_events: ews_events
                        .as_mut()
                        .and_then(|events| events.remove(&account_id))
                        .unwrap_or_default(),
                    account_id,
                };
                self.account_logs
                    .pending_pushes
                    .as_mut()
                    .expect("write guard staging snapshots")
                    .push(push);
            }
        }
        let logs = &self.account_logs.logs;
        self.account_logs
            .stale_inventory
            .retain(|id, (email, expires_at)| {
                !self.observed.emails.contains_key(id)
                    && logs
                        .get(&email.account_id)
                        .is_some_and(|log| log.counter < *expires_at)
            });
        let agg_to = self.primary_state().to_string();
        transition_from_diff(agg_from, agg_to, agg_diff)
    }

    /// Diff every email the transition touched against
    /// [`Observed::emails`], then move the ledger to the live state.
    ///
    /// Returns each touched email's JMAP visibility before and after
    /// ([`JmapVisibility`]), and the Gmail label delta of every email
    /// whose lifetime spans both sides and whose label set moved. Only a
    /// touched email can change visibility (a function of its own
    /// keywords and existence), so the ledger stays exact for the rest.
    /// Labels also depend on mailbox roles, so the members of every
    /// mailbox the diff updates are re-observed too, for their labels
    /// only: they get no visibility entry, which `Email/changes` would
    /// read as an update of an email nothing changed. A created or
    /// destroyed email gets no label delta; Gmail reports it as
    /// `messagesAdded` / `messagesDeleted`.
    fn observe_emails(
        &mut self,
        diff: &MutationDiff,
    ) -> (
        Vec<JmapVisibility>,
        Vec<EmailLabelChange>,
        HashMap<String, EmailSeen>,
    ) {
        let gone: HashMap<&str, &str> = diff
            .email_destroyed
            .iter()
            .map(String::as_str)
            .zip(diff.email_destroyed_accounts.iter().map(String::as_str))
            .collect();
        let live: HashMap<&str, &Email> = self.emails.iter().map(|e| (e.id.as_str(), e)).collect();
        let roles = self.mailbox_roles();
        let retired: std::collections::HashSet<&str> = diff
            .gmail_retired
            .iter()
            .map(|snapshot| snapshot.email.id.as_str())
            .collect();
        let mut seen_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut visibility = Vec::new();
        let mut labels = Vec::new();
        let mut ledger: Vec<(String, Option<EmailSeen>)> = Vec::new();
        let touched = diff
            .email_created
            .iter()
            .chain(&diff.email_updated)
            .chain(&diff.email_destroyed)
            .map(|id| (id, true))
            .chain(diff.gmail_category_updated.iter().map(|id| (id, false)));
        for (id, shared_changed) in touched {
            if !seen_ids.insert(id.as_str()) {
                continue;
            }
            let now = live.get(id.as_str()).copied();
            let before = self.observed.emails.get(id.as_str());
            // An id with different account or thread placement at its
            // two ends reports the old message leaving and the new one
            // arriving. A retirement also breaks Gmail label continuity
            // when the replacement keeps the same placement.
            if let (Some(e), Some(seen)) = (now, before)
                && (e.account_id != seen.account_id || e.thread_id != seen.thread_id)
            {
                visibility.push(JmapVisibility {
                    id: id.clone(),
                    account_id: seen.account_id.clone(),
                    thread_id: seen.thread_id.clone(),
                    before: seen.visible,
                    after: false,
                });
                visibility.push(JmapVisibility {
                    id: id.clone(),
                    account_id: e.account_id.clone(),
                    thread_id: e.thread_id.clone(),
                    before: false,
                    after: e.jmap_visible(),
                });
                ledger.push((id.clone(), Some(EmailSeen::of(e, &roles))));
                continue;
            }
            if shared_changed {
                let (account_id, thread_id) = match (now, before) {
                    (Some(e), _) => (e.account_id.clone(), e.thread_id.clone()),
                    (None, Some(seen)) => (seen.account_id.clone(), seen.thread_id.clone()),
                    (None, None) => (
                        gone.get(id.as_str()).map_or_else(
                            || self.primary_account().id.clone(),
                            |a| (*a).to_string(),
                        ),
                        id.clone(),
                    ),
                };
                visibility.push(JmapVisibility {
                    id: id.clone(),
                    account_id,
                    thread_id,
                    before: before.is_some_and(|s| s.visible),
                    after: now.is_some_and(Email::jmap_visible),
                });
            }
            let seen = now.map(|e| EmailSeen::of(e, &roles));
            if !retired.contains(id.as_str())
                && let (Some(b), Some(a)) = (before, &seen)
                && let Some(c) = gmail_label_change(id, &a.thread_id, &b.labels, &a.labels)
            {
                labels.push(c);
            }
            ledger.push((id.clone(), seen));
        }
        if !diff.mailbox_updated.is_empty() {
            for e in &self.emails {
                if seen_ids.contains(e.id.as_str())
                    || !e
                        .mailbox_ids
                        .iter()
                        .any(|m| diff.mailbox_updated.contains(m))
                {
                    continue;
                }
                let seen = EmailSeen::of(e, &roles);
                if let Some(b) = self.observed.emails.get(&e.id)
                    && let Some(c) =
                        gmail_label_change(&e.id, &seen.thread_id, &b.labels, &seen.labels)
                {
                    labels.push(c);
                }
                ledger.push((e.id.clone(), Some(seen)));
            }
        }
        let mut previous = HashMap::new();
        for (id, seen) in ledger {
            let old = match seen {
                Some(s) => self.observed.emails.insert(id.clone(), s),
                None => self.observed.emails.remove(&id),
            };
            if let Some(old) = old
                && self
                    .observed
                    .emails
                    .get(&id)
                    .is_none_or(|now| now.account_id != old.account_id)
            {
                previous.insert(id, old);
            }
        }
        (visibility, labels, previous)
    }

    /// Capture the actual retired email at an ordered mutation boundary.
    /// The observation travels with the transaction and is only committed
    /// once the entire mutation succeeds.
    pub fn observe_email_retirement(&self, email: Email, diff: &mut MutationDiff) {
        let labels = self.gmail_label_ids(&email);
        diff.gmail_retired.push(GmailMessageSnapshot {
            email: std::sync::Arc::new(email),
            labels,
        });
    }

    /// Put `proposed` in place of the email at `idx` as a NEW email, for
    /// a write that changes content JMAP and Gmail serve as immutable
    /// under one id (RFC 8621 section 4 lets only `keywords` and
    /// `mailboxIds` change; a Gmail message id names fixed content). The
    /// old email is retired (its UIDs too) and recorded destroyed; the
    /// replacement gets a freshly minted id, fresh UIDs in each of its
    /// mailboxes, the same fixture position (so `reply_thread`'s
    /// fixture-order tie-break is unchanged) and the old row's
    /// [`Email::graph_id`], so Graph keeps addressing the item by the id
    /// its create returned and sees one update
    /// ([`RecordKind::GraphMessage`]). The old id joins
    /// [`Self::replaced_email_ids`]. A Gmail draft handle naming the old
    /// message follows to the new one. Call inside the mutation; returns
    /// the new email id.
    pub(crate) fn replace_email_content(
        &mut self,
        idx: usize,
        mut proposed: Email,
        diff: &mut MutationDiff,
    ) -> String {
        let old = self.emails[idx].clone();
        let new_id = self.mint_email_id();
        for mb in &old.mailbox_ids {
            self.retire_uid(mb, &old.id);
        }
        proposed.id.clone_from(&new_id);
        proposed.graph_id = Some(old.graph_id().to_string());
        proposed.import_blob_id = None;
        proposed.account_id.clone_from(&old.account_id);
        let mailboxes = proposed.mailbox_ids.clone();
        self.emails[idx] = proposed;
        for mb in &mailboxes {
            self.assign_uid(mb, new_id.clone());
        }
        if let Some(gmail) = self.account_logs.gmail.get_mut(&old.account_id) {
            gmail.repoint_draft_message(&old.id, &new_id);
        }
        self.replaced_email_ids.insert(old.id.clone());
        diff.email_destroyed.push(old.id.clone());
        diff.email_destroyed_accounts.push(old.account_id.clone());
        diff.email_created.push(new_id.clone());
        self.observe_email_retirement(old, diff);
        new_id
    }

    fn observe_gmail_lifetimes(
        &self,
        diff: &mut MutationDiff,
        previous_emails: &HashMap<String, EmailSeen>,
    ) {
        let presence: BTreeMap<_, _> = diff
            .presence
            .iter()
            .filter(|p| p.kind == RecordKind::Email)
            .map(|p| (p.id.as_str(), p))
            .collect();
        // Events are pushed in lifetime order per id: the lifetime that
        // was live before the transition ends first, then every lifetime
        // that began and ended inside it (added, then deleted), then the
        // lifetime live after it begins.
        let mut retired = std::collections::HashSet::new();
        for snapshot in std::mem::take(&mut diff.gmail_retired) {
            let id = snapshot.email.id.as_str();
            let first_retirement = retired.insert(snapshot.email.id.clone());
            let deleted = GmailEvent::Deleted {
                message: GmailMessageRef {
                    id: snapshot.email.id.clone(),
                    thread_id: snapshot.email.thread_id.clone(),
                },
                account_id: snapshot.email.account_id.clone(),
                labels: snapshot.labels.clone(),
            };
            // Only the first retirement can end the lifetime observed
            // before the transition. Any other retired email was also
            // created inside this transition, so it was added first.
            if !first_retirement || presence.get(id).is_none_or(|p| p.before.is_none()) {
                diff.gmail_events.push(GmailEvent::Added(snapshot));
            }
            diff.gmail_events.push(deleted);
        }
        for p in diff.presence.iter().filter(|p| p.kind == RecordKind::Email) {
            let account_changed = p
                .before
                .as_ref()
                .zip(p.after.as_ref())
                .is_some_and(|(before, after)| before.account_id != after.account_id);
            let was_retired = retired.contains(&p.id);
            if !was_retired
                && let Some(before) = &p.before
                && (p.after.is_none() || account_changed)
            {
                let previous = previous_emails.get(&p.id);
                let thread_id =
                    previous.map_or_else(|| p.id.clone(), |email| email.thread_id.clone());
                diff.gmail_events.push(GmailEvent::Deleted {
                    message: GmailMessageRef {
                        id: p.id.clone(),
                        thread_id,
                    },
                    account_id: before.account_id.clone(),
                    labels: previous.map_or_else(Vec::new, |email| email.labels.clone()),
                });
            }
            if p.after.is_some()
                && (p.before.is_none() || was_retired || account_changed)
                && let Some(email) = self.emails.iter().find(|e| e.id == p.id)
            {
                diff.gmail_events
                    .push(GmailEvent::Added(GmailMessageSnapshot {
                        email: std::sync::Arc::new(email.clone()),
                        labels: self.observed.emails[&p.id].labels.clone(),
                    }));
            }
        }
    }

    /// Where the live record `(kind, id)` sits, or `None` when there is
    /// none.
    fn placement_of(&self, kind: RecordKind, id: &str) -> Option<Placement> {
        let at = |account_id: &str, container: Option<&str>| Placement {
            account_id: account_id.to_string(),
            containers: container.into_iter().map(str::to_string).collect(),
        };
        match kind {
            RecordKind::Email => self
                .emails
                .iter()
                .find(|e| e.id == id)
                .map(|e| at(&e.account_id, None)),
            RecordKind::Mailbox => self
                .mailboxes
                .iter()
                .find(|m| m.id == id)
                .map(|m| at(&m.account_id, None)),
            RecordKind::Calendar => self
                .calendars
                .iter()
                .find(|c| c.id == id)
                .map(|c| at(&c.account_id, None)),
            RecordKind::Event => self
                .events
                .iter()
                .find(|e| e.id == id)
                .map(|e| at(&e.account_id, Some(&e.calendar_id))),
            RecordKind::Contact => self
                .contacts
                .iter()
                .find(|c| c.id == id)
                .map(|c| at(&c.account_id, Some(&c.folder_id))),
            RecordKind::ContactFolder => self
                .contact_folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| at(&f.account_id, None)),
            RecordKind::Category => self
                .categories
                .iter()
                .find(|c| c.id == id)
                .map(|c| at(&c.account_id, None)),
            RecordKind::GraphMessage => self
                .emails
                .iter()
                .find(|e| e.graph_id() == id)
                .map(Email::graph_placement),
        }
    }

    /// Every live record of every kind, for seeding [`Observed::records`].
    fn all_placements(&self) -> BTreeMap<(RecordKind, String), Placement> {
        let mut out = BTreeMap::new();
        let mut put = |kind, id: &str, account_id: &str, container: Option<&str>| {
            out.insert(
                (kind, id.to_string()),
                Placement {
                    account_id: account_id.to_string(),
                    containers: container.into_iter().map(str::to_string).collect(),
                },
            );
        };
        for e in &self.emails {
            put(RecordKind::Email, &e.id, &e.account_id, None);
        }
        for m in &self.mailboxes {
            put(RecordKind::Mailbox, &m.id, &m.account_id, None);
        }
        for c in &self.calendars {
            put(RecordKind::Calendar, &c.id, &c.account_id, None);
        }
        for e in &self.events {
            put(
                RecordKind::Event,
                &e.id,
                &e.account_id,
                Some(&e.calendar_id),
            );
        }
        for c in &self.contacts {
            put(
                RecordKind::Contact,
                &c.id,
                &c.account_id,
                Some(&c.folder_id),
            );
        }
        for f in &self.contact_folders {
            put(RecordKind::ContactFolder, &f.id, &f.account_id, None);
        }
        for c in &self.categories {
            put(RecordKind::Category, &c.id, &c.account_id, None);
        }
        out.extend(self.emails.iter().map(|e| {
            (
                (RecordKind::GraphMessage, e.graph_id().to_string()),
                e.graph_placement(),
            )
        }));
        out
    }

    /// Derive one [`Presence`] per record the diff names (created,
    /// updated or destroyed, in any combination and order), from
    /// [`Observed::records`] (before) and the live fixture (after), then
    /// move the ledger forward for those records.
    fn observe_presence(&mut self, diff: &MutationDiff) -> Vec<Presence> {
        let kinds: [(RecordKind, [&Vec<String>; 3]); 7] = [
            (
                RecordKind::Email,
                [
                    &diff.email_created,
                    &diff.email_updated,
                    &diff.email_destroyed,
                ],
            ),
            (
                RecordKind::Mailbox,
                [
                    &diff.mailbox_created,
                    &diff.mailbox_updated,
                    &diff.mailbox_destroyed,
                ],
            ),
            (
                RecordKind::Calendar,
                [
                    &diff.calendar_created,
                    &diff.calendar_updated,
                    &diff.calendar_destroyed,
                ],
            ),
            (
                RecordKind::Event,
                [
                    &diff.event_created,
                    &diff.event_updated,
                    &diff.event_destroyed,
                ],
            ),
            (
                RecordKind::Contact,
                [
                    &diff.contact_created,
                    &diff.contact_updated,
                    &diff.contact_destroyed,
                ],
            ),
            (
                RecordKind::ContactFolder,
                [
                    &diff.contact_folder_created,
                    &diff.contact_folder_updated,
                    &diff.contact_folder_destroyed,
                ],
            ),
            (
                RecordKind::Category,
                [
                    &diff.category_created,
                    &diff.category_updated,
                    &diff.category_destroyed,
                ],
            ),
        ];
        let mut out = Vec::new();
        for (kind, lists) in kinds {
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for id in lists.into_iter().flatten() {
                if !seen.insert(id.as_str()) {
                    continue;
                }
                let key = (kind, id.clone());
                let before = self.observed.records.get(&key).cloned();
                let after = self.placement_of(kind, id);
                match &after {
                    Some(p) => {
                        self.observed.records.insert(key, p.clone());
                    }
                    None => {
                        self.observed.records.remove(&key);
                    }
                }
                out.push(Presence {
                    kind,
                    id: id.clone(),
                    before,
                    after,
                });
            }
        }
        out.extend(self.observe_graph_messages(diff));
        out
    }

    /// Project stored event touches into the account-wide wire inventory.
    /// A calendar ownership change can also affect untouched children.
    /// Calendar presences supply the previous owner when it differs from
    /// the current fixture, so no second observed baseline is needed.
    fn observe_listed_events(&self, presence: &[Presence]) -> Vec<Presence> {
        let changed_calendars: BTreeMap<_, _> = presence
            .iter()
            .filter(|p| p.kind == RecordKind::Calendar && p.before != p.after)
            .map(|p| (p.id.as_str(), p))
            .collect();
        let listed = |place: &Placement, before: bool| {
            let calendar = &place.containers[0];
            if before && let Some(change) = changed_calendars.get(calendar.as_str()) {
                return change
                    .before
                    .as_ref()
                    .is_some_and(|p| p.account_id == place.account_id);
            }
            self.calendar_listed(&place.account_id, calendar)
        };

        let touched = presence.iter().filter(|p| p.kind == RecordKind::Event);
        let mut out: Vec<_> = touched
            .clone()
            .filter_map(|event| {
                let before = event.before.as_ref().filter(|p| listed(p, true));
                let after = event.after.as_ref().filter(|p| listed(p, false));
                (before.is_some() || after.is_some()).then(|| Presence {
                    kind: RecordKind::Event,
                    id: event.id.clone(),
                    before: before.cloned(),
                    after: after.cloned(),
                })
            })
            .collect();

        if !changed_calendars.is_empty() {
            let touched: HashSet<_> = touched.map(|event| event.id.as_str()).collect();
            for event in &self.events {
                if !changed_calendars.contains_key(event.calendar_id.as_str())
                    || touched.contains(event.id.as_str())
                {
                    continue;
                }
                let place = Placement {
                    account_id: event.account_id.clone(),
                    containers: vec![event.calendar_id.clone()],
                };
                let before = listed(&place, true);
                let after = listed(&place, false);
                if before != after {
                    out.push(Presence {
                        kind: RecordKind::Event,
                        id: event.id.clone(),
                        before: before.then(|| place.clone()),
                        after: after.then_some(place),
                    });
                }
            }
        }
        out
    }

    /// One [`RecordKind::GraphMessage`] presence per Graph item a touched
    /// email belonged to before (the ledger) or belongs to now (the live
    /// row), then move the ledger forward. A Graph content edit's
    /// destroy of email `a` and create of email `b` under item `g` is
    /// thus `g` present at both ends: one update, which is how Graph
    /// sees an in-place draft edit. A present-to-present entry with an
    /// unchanged placement is still emitted; it is the update.
    fn observe_graph_messages(&mut self, diff: &MutationDiff) -> Vec<Presence> {
        // In the order the diff names them, as the email presences are.
        let mut touched: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for id in diff
            .email_created
            .iter()
            .chain(&diff.email_updated)
            .chain(&diff.email_destroyed)
        {
            let before = self.observed.graph_ids.get(id).cloned();
            let after = self
                .emails
                .iter()
                .find(|e| &e.id == id)
                .map(|e| e.graph_id().to_string());
            for g in before.into_iter().chain(after) {
                if seen.insert(g.clone()) {
                    touched.push(g);
                }
            }
        }
        for id in diff
            .email_created
            .iter()
            .chain(&diff.email_updated)
            .chain(&diff.email_destroyed)
        {
            match self.emails.iter().find(|e| &e.id == id) {
                Some(e) => {
                    let g = e.graph_id().to_string();
                    self.observed.graph_ids.insert(id.clone(), g);
                }
                None => {
                    self.observed.graph_ids.remove(id);
                }
            }
        }
        let mut out = Vec::new();
        for g in touched {
            let key = (RecordKind::GraphMessage, g.clone());
            let before = self.observed.records.get(&key).cloned();
            let after = self.placement_of(RecordKind::GraphMessage, &g);
            match &after {
                Some(p) => {
                    self.observed.records.insert(key, p.clone());
                }
                None => {
                    self.observed.records.remove(&key);
                }
            }
            let change = Presence {
                kind: RecordKind::GraphMessage,
                id: g,
                before,
                after,
            };
            // Advance even on a detached fixture, independently of push
            // capture. Each Graph item occurs only once per transition.
            // Stable handles keep generation zero across all moves.
            if !self.quirks.ews.stable_move_ids
                && let Some((account, _, _)) = change.ews_move()
            {
                *self
                    .account_logs
                    .ews_moves
                    .entry(account.to_string())
                    .or_default()
                    .entry(change.id.clone())
                    .or_default() += 1;
            }
            out.push(change);
        }
        out
    }

    /// Recompute `account_id`'s mailbox counts, move
    /// [`Observed::counts`] to them, and return the mailboxes whose
    /// counts moved, in fixture order. A mailbox `sub` created has no
    /// "before" to compare and is reported as created instead.
    fn observe_counts(&mut self, account_id: &str, sub: &MutationDiff) -> Vec<String> {
        let now = self.jmap_mailbox_counts(account_id);
        let mut moved = Vec::new();
        for (id, counts) in now {
            let prev = self.observed.counts.insert(id.clone(), counts);
            if prev.is_some_and(|p| p != counts) && !sub.mailbox_created.contains(&id) {
                moved.push(id);
            }
        }
        // `jmap_mailbox_counts` is keyed by id; report in fixture order.
        let order: HashMap<&str, usize> = self
            .mailboxes
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id.as_str(), i))
            .collect();
        moved.sort_by_key(|id| order.get(id.as_str()).copied().unwrap_or(usize::MAX));
        moved
    }

    /// Seed [`Observed`] from the fixture as it stands. Called once by
    /// the loader, and by a test that builds a fixture in place before
    /// mutating it; never on a fixture with history, whose ledger is the
    /// "before" its next transition is diffed against.
    pub fn observe_all(&mut self) {
        if self.observed.ews.is_some() {
            self.observed.ews = Some(crate::push::ews::MailState::new(self));
        }
        let roles = self.mailbox_roles();
        self.observed.emails = self
            .emails
            .iter()
            .map(|e| (e.id.clone(), EmailSeen::of(e, &roles)))
            .collect();
        let accounts: Vec<String> = self.accounts.iter().map(|a| a.id.clone()).collect();
        self.observed.counts = accounts
            .iter()
            .flat_map(|a| self.jmap_mailbox_counts(a))
            .collect();
        self.observed.records = self.all_placements();
        self.observed.graph_ids = self
            .emails
            .iter()
            .map(|e| (e.id.clone(), e.graph_id().to_string()))
            .collect();
    }

    /// The thread a message the SERVER is creating joins, from its reply
    /// headers - the mock's form of the RFC 8621 section 3 suggestion. The
    /// parents are tried in order: each `in_reply_to` id, then the
    /// `references` ids last to first (nearest ancestor first). The first
    /// email of the same account (fixture order) carrying that
    /// Message-ID whose subject matches under [`thread_subject`] wins;
    /// no match leaves the message its own thread (`None`). The subject
    /// check is what keeps a reply whose subject was deliberately changed
    /// in a thread of its own.
    ///
    /// Used where the protocol leaves threading to the server and the
    /// caller named no thread: JMAP `Email/set` create and `Email/import`,
    /// Graph JSON and raw-MIME draft creation, and `POST /test/email`.
    /// Never for authored fixture mail (explicit `thread_id`,
    /// `docs/fixture-format.md`)
    /// or Gmail `messages.send` (Gmail joins a thread only on an explicit
    /// `threadId`).
    pub fn reply_thread(&self, email: &Email) -> Option<String> {
        let subject = thread_subject(email.subject.as_deref().unwrap_or(""));
        let bare = |id: &str| {
            id.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        };
        let parents = email
            .in_reply_to
            .iter()
            .chain(email.references.iter().rev())
            .map(|id| bare(id));
        for parent in parents {
            let found = self.emails_for(&email.account_id).find(|e| {
                e.id != email.id
                    && e.message_id.iter().any(|m| bare(m) == parent)
                    && thread_subject(e.subject.as_deref().unwrap_or("")) == subject
            });
            if let Some(e) = found {
                return Some(e.thread_id.clone());
            }
        }
        None
    }

    /// Mailbox id -> role, for [`gmail_labels_with`].
    fn mailbox_roles(&self) -> HashMap<String, Option<Role>> {
        self.mailboxes
            .iter()
            .map(|m| (m.id.clone(), m.role))
            .collect()
    }

    /// RFC 8621 section 2.1 counts of every mailbox of `account_id`,
    /// over the emails JMAP may see:
    ///
    /// - `totalEmails` / `unreadEmails`: members, and members with
    ///   neither `$seen` nor `$draft`.
    /// - `totalThreads`: threads with a member in the mailbox.
    /// - `unreadThreads`: those threads in which ANY email of the
    ///   account is unread, wherever it is filed - except that an email
    ///   only in Trash does not make a thread unread for another mailbox,
    ///   and only an email in Trash does for the Trash mailbox.
    ///
    /// `Mailbox/get` serves these, and `record_transition` compares them
    /// across every mail-touching transition, so the two cannot drift.
    pub fn jmap_mailbox_counts(&self, account_id: &str) -> BTreeMap<String, MailboxCounts> {
        let trash: std::collections::HashSet<&str> = self
            .mailboxes_for(account_id)
            .filter(|m| m.role == Some(Role::Trash))
            .map(|m| m.id.as_str())
            .collect();
        let unread = |e: &Email| {
            !has_system_keyword(&e.keywords, "$seen") && !has_system_keyword(&e.keywords, "$draft")
        };
        let mut unread_outside_trash: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        let mut unread_in_trash: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for e in self.jmap_emails_for(account_id).filter(|e| unread(e)) {
            if e.mailbox_ids.iter().any(|m| trash.contains(m.as_str())) {
                unread_in_trash.insert(&e.thread_id);
            }
            if e.mailbox_ids.iter().any(|m| !trash.contains(m.as_str())) {
                unread_outside_trash.insert(&e.thread_id);
            }
        }
        let mut members: BTreeMap<&str, (u64, u64, BTreeSet<&str>)> = self
            .mailboxes_for(account_id)
            .map(|m| (m.id.as_str(), (0, 0, BTreeSet::new())))
            .collect();
        for e in self.jmap_emails_for(account_id) {
            let is_unread = unread(e);
            for m in &e.mailbox_ids {
                if let Some((total, unread, threads)) = members.get_mut(m.as_str()) {
                    *total += 1;
                    *unread += u64::from(is_unread);
                    threads.insert(&e.thread_id);
                }
            }
        }
        members
            .into_iter()
            .map(|(id, (total, unread, threads))| {
                let unread_threads = if trash.contains(id) {
                    &unread_in_trash
                } else {
                    &unread_outside_trash
                };
                let counts = MailboxCounts {
                    total_emails: total,
                    unread_emails: unread,
                    total_threads: threads.len() as u64,
                    unread_threads: threads
                        .iter()
                        .filter(|t| unread_threads.contains(*t))
                        .count() as u64,
                };
                (id.to_string(), counts)
            })
            .collect()
    }

    /// The emails of `account_id` JMAP may see: RFC 8621 section 4.1.1
    /// hides a message carrying IMAP `\Deleted` from every JMAP read and
    /// count. Every JMAP read and id lookup goes through this.
    pub fn jmap_emails_for<'a>(
        &'a self,
        account_id: &'a str,
    ) -> impl Iterator<Item = &'a Email> + 'a {
        self.emails_for(account_id).filter(|e| e.jmap_visible())
    }

    /// Route each raw entry by its apply-time owner when supplied.
    /// Otherwise resolve creates and updates through the live fixture or
    /// destroy sidecars, and destroys through the parallel account or
    /// parent vectors. Unresolved accounts fall back to the primary.
    fn split_diff_by_account(&self, diff: MutationDiff) -> BTreeMap<String, MutationDiff> {
        let primary = self.primary_account().id.clone();
        let email_acct: HashMap<&str, &str> = self
            .emails
            .iter()
            .map(|e| (e.id.as_str(), e.account_id.as_str()))
            .collect();
        let mailbox_acct: HashMap<&str, &str> = self
            .mailboxes
            .iter()
            .map(|m| (m.id.as_str(), m.account_id.as_str()))
            .collect();
        let calendar_acct: HashMap<&str, &str> = self
            .calendars
            .iter()
            .map(|c| (c.id.as_str(), c.account_id.as_str()))
            .collect();
        let event_cal: HashMap<&str, &str> = self
            .events
            .iter()
            .map(|e| (e.id.as_str(), e.calendar_id.as_str()))
            .collect();
        let folder_acct: HashMap<&str, &str> = self
            .contact_folders
            .iter()
            .map(|f| (f.id.as_str(), f.account_id.as_str()))
            .collect();
        let contact_folder_of: HashMap<&str, &str> = self
            .contacts
            .iter()
            .map(|c| (c.id.as_str(), c.folder_id.as_str()))
            .collect();
        let category_acct: HashMap<&str, &str> = self
            .categories
            .iter()
            .map(|c| (c.id.as_str(), c.account_id.as_str()))
            .collect();

        // A retired record can still carry raw entries requiring
        // routing. Use the destroy sidecar when there is no live owner
        // or apply-time account for that entry.
        let email_gone: HashMap<String, String> = diff
            .email_destroyed
            .iter()
            .cloned()
            .zip(diff.email_destroyed_accounts.iter().cloned())
            .collect();
        let mailbox_gone: HashMap<String, String> = diff
            .mailbox_destroyed
            .iter()
            .cloned()
            .zip(diff.mailbox_destroyed_accounts.iter().cloned())
            .collect();
        let resolve_email = |id: &str| {
            email_acct
                .get(id)
                .map(|a| (*a).to_string())
                .or_else(|| email_gone.get(id).cloned())
                .unwrap_or_else(|| primary.clone())
        };
        let resolve_mailbox = |id: &str| {
            mailbox_acct
                .get(id)
                .map(|a| (*a).to_string())
                .or_else(|| mailbox_gone.get(id).cloned())
                .unwrap_or_else(|| primary.clone())
        };
        let gone = |ids: &[String], accts: &[String]| -> HashMap<String, String> {
            ids.iter().cloned().zip(accts.iter().cloned()).collect()
        };
        let calendar_gone = gone(&diff.calendar_destroyed, &diff.calendar_destroyed_accounts);
        let folder_gone = gone(
            &diff.contact_folder_destroyed,
            &diff.contact_folder_destroyed_accounts,
        );
        let category_gone = gone(&diff.category_destroyed, &diff.category_destroyed_accounts);
        let event_parent_gone = gone(&diff.event_destroyed, &diff.event_destroyed_parents);
        let contact_parent_gone = gone(&diff.contact_destroyed, &diff.contact_destroyed_parents);
        // Calendar id -> account, live or destroyed in this diff (used
        // both for calendars and as the event parent resolver).
        let cal_to_acct = |cal: &str| {
            calendar_acct
                .get(cal)
                .map(|a| (*a).to_string())
                .or_else(|| calendar_gone.get(cal).cloned())
                .unwrap_or_else(|| primary.clone())
        };
        let resolve_calendar = |id: &str| cal_to_acct(id);
        let resolve_event = |id: &str| match event_cal.get(id) {
            Some(cal) => cal_to_acct(cal),
            None => event_parent_gone
                .get(id)
                .map_or_else(|| primary.clone(), |cal| cal_to_acct(cal)),
        };
        let folder_to_acct = |folder: &str| {
            folder_acct
                .get(folder)
                .map(|a| (*a).to_string())
                .or_else(|| folder_gone.get(folder).cloned())
                .unwrap_or_else(|| primary.clone())
        };
        let resolve_contact = |id: &str| match contact_folder_of.get(id) {
            Some(folder) => folder_to_acct(folder),
            None => contact_parent_gone
                .get(id)
                .map_or_else(|| primary.clone(), |f| folder_to_acct(f)),
        };
        let resolve_folder = |id: &str| folder_to_acct(id);
        let resolve_category = |id: &str| {
            category_acct
                .get(id)
                .map(|a| (*a).to_string())
                .or_else(|| category_gone.get(id).cloned())
                .unwrap_or_else(|| primary.clone())
        };

        let mut out: BTreeMap<String, MutationDiff> = BTreeMap::new();
        let raw_accounts = diff.raw_accounts;
        let raw_account =
            |kind, mutation, index| raw_accounts.get(&(kind, mutation, index)).cloned();

        for (index, id) in diff.email_created.into_iter().enumerate() {
            let a = raw_account(RecordKind::Email, RawMutation::Created, index)
                .unwrap_or_else(|| resolve_email(&id));
            out.entry(a).or_default().email_created.push(id);
        }
        for (index, id) in diff.email_updated.into_iter().enumerate() {
            let a = raw_account(RecordKind::Email, RawMutation::Updated, index)
                .unwrap_or_else(|| resolve_email(&id));
            out.entry(a).or_default().email_updated.push(id);
        }
        for event in diff.gmail_events {
            out.entry(event.account_id().to_string())
                .or_default()
                .gmail_events
                .push(event);
        }
        for change in diff.email_label_changes {
            let a = resolve_email(&change.message.id);
            out.entry(a).or_default().email_label_changes.push(change);
        }
        for v in diff.email_jmap {
            out.entry(v.account_id.clone())
                .or_default()
                .email_jmap
                .push(v);
        }
        for (id, acct) in diff
            .email_destroyed
            .into_iter()
            .zip(diff.email_destroyed_accounts)
        {
            let sub = out.entry(acct.clone()).or_default();
            sub.email_destroyed.push(id);
            sub.email_destroyed_accounts.push(acct);
        }
        for (index, id) in diff.mailbox_created.into_iter().enumerate() {
            let a = raw_account(RecordKind::Mailbox, RawMutation::Created, index)
                .unwrap_or_else(|| resolve_mailbox(&id));
            out.entry(a).or_default().mailbox_created.push(id);
        }
        for (index, id) in diff.mailbox_updated.into_iter().enumerate() {
            let a = raw_account(RecordKind::Mailbox, RawMutation::Updated, index)
                .unwrap_or_else(|| resolve_mailbox(&id));
            out.entry(a).or_default().mailbox_updated.push(id);
        }
        for (id, acct) in diff
            .mailbox_destroyed
            .into_iter()
            .zip(diff.mailbox_destroyed_accounts)
        {
            let sub = out.entry(acct.clone()).or_default();
            sub.mailbox_destroyed.push(id);
            sub.mailbox_destroyed_accounts.push(acct);
        }
        for (index, id) in diff.event_created.into_iter().enumerate() {
            let a = raw_account(RecordKind::Event, RawMutation::Created, index)
                .unwrap_or_else(|| resolve_event(&id));
            out.entry(a).or_default().event_created.push(id);
        }
        for (index, id) in diff.event_updated.into_iter().enumerate() {
            let a = raw_account(RecordKind::Event, RawMutation::Updated, index)
                .unwrap_or_else(|| resolve_event(&id));
            out.entry(a).or_default().event_updated.push(id);
        }
        for (index, (id, parent)) in diff
            .event_destroyed
            .into_iter()
            .zip(diff.event_destroyed_parents)
            .enumerate()
        {
            let a = raw_account(RecordKind::Event, RawMutation::Destroyed, index)
                .unwrap_or_else(|| cal_to_acct(&parent));
            let sub = out.entry(a).or_default();
            sub.event_destroyed.push(id);
            sub.event_destroyed_parents.push(parent);
        }
        for id in diff.calendar_created {
            let a = resolve_calendar(&id);
            out.entry(a).or_default().calendar_created.push(id);
        }
        for id in diff.calendar_updated {
            let a = resolve_calendar(&id);
            out.entry(a).or_default().calendar_updated.push(id);
        }
        for (id, acct) in diff
            .calendar_destroyed
            .into_iter()
            .zip(diff.calendar_destroyed_accounts)
        {
            let sub = out.entry(acct.clone()).or_default();
            sub.calendar_destroyed.push(id);
            sub.calendar_destroyed_accounts.push(acct);
        }
        for (index, id) in diff.contact_created.into_iter().enumerate() {
            let a = raw_account(RecordKind::Contact, RawMutation::Created, index)
                .unwrap_or_else(|| resolve_contact(&id));
            out.entry(a).or_default().contact_created.push(id);
        }
        for (index, id) in diff.contact_updated.into_iter().enumerate() {
            let a = raw_account(RecordKind::Contact, RawMutation::Updated, index)
                .unwrap_or_else(|| resolve_contact(&id));
            out.entry(a).or_default().contact_updated.push(id);
        }
        for (index, (id, parent)) in diff
            .contact_destroyed
            .into_iter()
            .zip(diff.contact_destroyed_parents)
            .enumerate()
        {
            let a = raw_account(RecordKind::Contact, RawMutation::Destroyed, index)
                .unwrap_or_else(|| folder_to_acct(&parent));
            let sub = out.entry(a).or_default();
            sub.contact_destroyed.push(id);
            sub.contact_destroyed_parents.push(parent);
        }
        for (index, id) in diff.contact_folder_created.into_iter().enumerate() {
            let a = raw_account(RecordKind::ContactFolder, RawMutation::Created, index)
                .unwrap_or_else(|| resolve_folder(&id));
            out.entry(a).or_default().contact_folder_created.push(id);
        }
        for (index, id) in diff.contact_folder_updated.into_iter().enumerate() {
            let a = raw_account(RecordKind::ContactFolder, RawMutation::Updated, index)
                .unwrap_or_else(|| resolve_folder(&id));
            out.entry(a).or_default().contact_folder_updated.push(id);
        }
        for (id, acct) in diff
            .contact_folder_destroyed
            .into_iter()
            .zip(diff.contact_folder_destroyed_accounts)
        {
            let sub = out.entry(acct.clone()).or_default();
            sub.contact_folder_destroyed.push(id);
            sub.contact_folder_destroyed_accounts.push(acct);
        }
        for id in diff.category_created {
            let a = resolve_category(&id);
            out.entry(a).or_default().category_created.push(id);
        }
        for id in diff.category_updated {
            let a = resolve_category(&id);
            out.entry(a).or_default().category_updated.push(id);
        }
        for (id, acct) in diff
            .category_destroyed
            .into_iter()
            .zip(diff.category_destroyed_accounts)
        {
            let sub = out.entry(acct.clone()).or_default();
            sub.category_destroyed.push(id);
            sub.category_destroyed_accounts.push(acct);
        }
        // ACL touches are two-sided: the owner's sharing changed and
        // the grantee's other-users namespace changed. Both logs
        // advance, so both accounts' next delta walk (and both
        // accounts' push subscribers) observe the transition. The
        // grantee side is the one the consumer actually gates on - a
        // revoked shared mailbox has to become visible as a change on
        // the *viewer's* connection, not only the owner's.
        for a in diff.acl_granted {
            for acct in [a.owner_account_id.clone(), a.identifier.clone()] {
                out.entry(acct).or_default().acl_granted.push(a.clone());
            }
        }
        for a in diff.acl_revoked {
            for acct in [a.owner_account_id.clone(), a.identifier.clone()] {
                out.entry(acct).or_default().acl_revoked.push(a.clone());
            }
        }
        for id in diff.identity_updated {
            let a = self
                .send_as
                .iter()
                .find(|s| s.id == id)
                .map_or_else(|| primary.clone(), |s| s.account_id.clone());
            out.entry(a).or_default().identity_updated.push(id);
        }
        // Each end goes to its own account's log, seen from there: a
        // record that changed account is destroyed in the one it left and
        // created in the one it joined. A presence with neither end (made
        // and unmade inside this diff) is nothing to any walk.
        let mut route_presence =
            |changes: Vec<Presence>, field: fn(&mut MutationDiff) -> &mut Vec<Presence>| {
                for p in changes {
                    let mut accts: Vec<&str> = [&p.before, &p.after]
                        .into_iter()
                        .flatten()
                        .map(|e| e.account_id.as_str())
                        .collect();
                    accts.dedup();
                    for a in accts {
                        field(out.entry(a.to_string()).or_default()).push(p.relative_to(a));
                    }
                }
            };
        route_presence(diff.presence, |sub| &mut sub.presence);
        route_presence(diff.listed_events, |sub| &mut sub.listed_events);

        out
    }

    /// Walk one account's log for an unfiltered delta. Folds the
    /// "account never mutated" case (no log entry) into a seed-only
    /// resolution: `since == seed` is the empty delta, anything else
    /// is `cannotCalculateChanges`.
    fn walk_account(&self, since: &str, account_id: &str, kind: RecordKind) -> Option<DeltaSet> {
        match self.account_logs.get(account_id) {
            Some(log) => log.delta_since(since, kind),
            None => self.seed_only_delta(since),
        }
    }

    /// One container's delta (see `ChangeLog::container_delta_since`),
    /// walking the log of `account_id`, the container's owner; `None`
    /// owner means an unknown container, which has seed-only resolution.
    fn walk_container(
        &self,
        since: &str,
        account_id: Option<&str>,
        kind: RecordKind,
        container: &str,
    ) -> Option<DeltaSet> {
        match account_id.and_then(|a| self.account_logs.get(a)) {
            Some(log) => log.container_delta_since(since, kind, container),
            None => self.seed_only_delta(since),
        }
    }

    /// Resolution for an account with no log yet: the seed is the only
    /// known state.
    fn seed_only_delta(&self, since: &str) -> Option<DeltaSet> {
        if since == self.state_seed {
            Some(DeltaSet::default())
        } else {
            None
        }
    }

    /// Walk the resolved folder's committed Graph message memberships in
    /// its owning account's log. The walk is keyed by Graph item id
    /// ([`RecordKind::GraphMessage`], [`Email::graph_id`]), so a draft
    /// content edit is one update. An evicted or unknown token returns
    /// `None` for the caller's bootstrap fallback.
    pub fn graph_message_delta_since(
        &self,
        since: &str,
        account_id: &str,
        folder_id: &str,
    ) -> Option<DeltaSet> {
        self.walk_container(since, Some(account_id), RecordKind::GraphMessage, folder_id)
    }

    /// EWS item generation as of the last committed transition.
    pub(crate) fn ews_generation(&self, account_id: &str, graph_id: &str) -> u64 {
        self.account_logs
            .ews_moves
            .get(account_id)
            .and_then(|moves| moves.get(graph_id))
            .copied()
            .unwrap_or_default()
    }

    /// The live email Graph item `graph_id` names in `account_id`.
    pub fn graph_email(&self, account_id: &str, graph_id: &str) -> Option<&Email> {
        self.emails
            .iter()
            .find(|e| e.account_id == account_id && e.graph_id() == graph_id)
    }

    /// Index of [`Self::graph_email`] in `emails`.
    pub fn graph_email_index(&self, account_id: &str, graph_id: &str) -> Option<usize> {
        self.emails
            .iter()
            .position(|e| e.account_id == account_id && e.graph_id() == graph_id)
    }

    /// Per-calendar event delta. Drives the Microsoft Graph
    /// `calendarView/delta` and `events/delta` surfaces: a follow-up
    /// call with a known `$deltatoken` returns only the events that
    /// changed since that token, plus a fresh deltaLink. Tokens older
    /// than the seed (or evicted from the owning account's bounded
    /// ring) return `None`; the Graph layer converts that to a full
    /// re-bootstrap.
    ///
    /// All three sets are scoped to the named calendar, including an
    /// event that moved out of it (a tombstone here, a create in the
    /// calendar it went to); see `ChangeLog::container_delta_since`.
    pub fn event_delta_since(&self, since: &str, calendar_id: &str) -> Option<DeltaSet> {
        // The calendar's owning account holds the log. An unknown
        // calendar has no transitions of its own; seed-only resolution
        // applies.
        let account_id = self
            .calendars
            .iter()
            .find(|c| c.id == calendar_id)
            .map(|c| c.account_id.as_str());
        self.walk_container(since, account_id, RecordKind::Event, calendar_id)
    }

    /// Cross-calendar storage delta for one account, including retained
    /// events. JMAP `CalendarEvent/changes` tracks listed event visibility
    /// through [`Self::jmap_changes`].
    pub fn event_delta_since_any(&self, since: &str, account_id: &str) -> Option<DeltaSet> {
        self.walk_account(since, account_id, RecordKind::Event)
    }

    /// Delta for a fixed contact folder in its owning account.
    pub fn contact_delta_since(&self, since: &str, folder_id: &str) -> Option<DeltaSet> {
        let account_id = self
            .contact_folders
            .iter()
            .find(|f| f.id == folder_id)
            .map(|f| f.account_id.as_str());
        self.walk_container(since, account_id, RecordKind::Contact, folder_id)
    }

    /// Graph contact delta compares the folder the cursor saw with the folder
    /// the route selects now. The account log survives retirement of either
    /// folder. A paged bootstrap can have served contacts from intermediate
    /// states, so its first delta also retracts those rows if they left.
    pub(crate) fn graph_contact_delta_since(
        &self,
        since: &str,
        account_id: &str,
        prior_folder: Option<&str>,
        current_folder: Option<&str>,
        paged_bootstrap: bool,
    ) -> Option<DeltaSet> {
        let Some(log) = self.account_logs.get(account_id) else {
            return self.seed_only_delta(since);
        };
        let walked = log.transitions.iter().skip(log.window_start(since)?);
        let in_folder = |placement: Option<&Placement>, folder: Option<&str>| {
            folder.is_some_and(|id| placement.is_some_and(|p| p.in_container(id)))
        };
        let mut paged_members = HashSet::new();
        if paged_bootstrap {
            for row in walked.clone().flat_map(|t| &t.presence) {
                if row.kind == RecordKind::Contact
                    && (in_folder(row.before.as_ref(), prior_folder)
                        || in_folder(row.after.as_ref(), prior_folder))
                {
                    paged_members.insert(row.id.as_str());
                }
            }
        }
        let ends = presence_ends(walked, RecordKind::Contact);
        let mut delta = DeltaSet::default();
        for &(id, before, after) in &ends {
            classify_membership(
                &mut delta,
                id,
                in_folder(before, prior_folder) || paged_members.contains(id),
                in_folder(after, current_folder),
            );
        }
        if prior_folder != current_folder {
            let touched: HashSet<&str> = ends.into_iter().map(|(id, _, _)| id).collect();
            for contact in self.contacts_for(account_id) {
                if !touched.contains(contact.id.as_str()) {
                    let folder = Some(contact.folder_id.as_str());
                    classify_membership(
                        &mut delta,
                        &contact.id,
                        folder == prior_folder,
                        folder == current_folder,
                    );
                }
            }
        }
        Some(delta)
    }

    /// Cross-folder contact delta for one account. Returns every
    /// contact change since `since` regardless of folder. Drives the
    /// People API listener, which has no folder concept (Google
    /// flattens every account contact into one connections list).
    pub fn contact_delta_since_any(&self, since: &str, account_id: &str) -> Option<DeltaSet> {
        self.walk_account(since, account_id, RecordKind::Contact)
    }

    /// Compute the full Gmail label set for an email: mailbox roles map
    /// to system labels (`INBOX` / `SENT` / `DRAFT` / `TRASH` / `SPAM`
    /// / `IMPORTANT`; `archive` is the absence of `INBOX`, not a
    /// label), `$seen`-absence -> `UNREAD`, `$flagged` -> `STARRED`,
    /// `$draft` -> `DRAFT`, and every non-`$` keyword -> `Label_<kw>`;
    /// a roleless mailbox contributes `Label_<mailbox-id>`. Sorted +
    /// deduped for determinism. The Gmail listener's `label_ids_for`
    /// delegates here so the read projection and the `history.list`
    /// label-delta capture agree byte-for-byte.
    pub fn gmail_label_ids(&self, email: &Email) -> Vec<String> {
        gmail_labels_with(&self.mailbox_roles(), email)
    }

    /// Set the keyword bit of every user label a raw keyword of the live
    /// emails `ids` names. Retired and stale-inventory messages are not
    /// live, so they never register a label.
    pub(crate) fn gmail_register_keywords<'a>(&mut self, ids: impl Iterator<Item = &'a String>) {
        let ids: std::collections::HashSet<&str> = ids.map(String::as_str).collect();
        for e in self.emails.iter().filter(|e| ids.contains(e.id.as_str())) {
            for kw in e.keywords.iter().filter(|k| gmail_keyword_label(k)) {
                self.gmail_labels
                    .entry((e.account_id.clone(), kw.clone()))
                    .or_default()
                    .keyword = true;
            }
        }
    }

    /// Drop every label row with neither backing left; see
    /// [`GmailLabelRow`].
    fn gmail_prune_labels(&mut self) {
        let mailboxes: std::collections::HashSet<(&str, &str)> = self
            .mailboxes
            .iter()
            .filter(|m| m.role.is_none())
            .map(|m| (m.account_id.as_str(), m.id.as_str()))
            .collect();
        self.gmail_labels.retain(|(account, suffix), row| {
            row.keyword || mailboxes.contains(&(account.as_str(), suffix.as_str()))
        });
    }

    /// The user labels of `account_id` in `labels.list` order: every
    /// roleless mailbox in fixture order, then every keyword-only label
    /// by suffix. One entry per wire id.
    pub fn gmail_user_labels(&self, account_id: &str) -> Vec<GmailUserLabel> {
        let paths = crate::mailbox_tree::gmail_paths(self.mailboxes_for(account_id))
            .expect("live mailbox tree is valid");
        let row = |suffix: &str| {
            self.gmail_labels
                .get(&(account_id.to_string(), suffix.to_string()))
        };
        let mut out: Vec<GmailUserLabel> = self
            .mailboxes_for(account_id)
            .filter(|m| m.role.is_none())
            .map(|m| GmailUserLabel {
                suffix: m.id.clone(),
                name: paths[m.id.as_str()].clone(),
                color: row(&m.id).and_then(|r| r.color.clone()),
                mailbox: true,
            })
            .collect();
        for ((account, suffix), r) in &self.gmail_labels {
            if account != account_id || !r.keyword || out.iter().any(|l| &l.suffix == suffix) {
                continue;
            }
            out.push(GmailUserLabel {
                suffix: suffix.clone(),
                name: r.name.clone().unwrap_or_else(|| suffix.clone()),
                color: r.color.clone(),
                mailbox: false,
            });
        }
        out
    }

    /// The user label `Label_<suffix>` of `account_id`, if it exists.
    pub fn gmail_user_label(&self, account_id: &str, suffix: &str) -> Option<GmailUserLabel> {
        self.gmail_user_labels(account_id)
            .into_iter()
            .find(|l| l.suffix == suffix)
    }
}

/// [`Fixture::gmail_label_ids`] against a prebuilt mailbox-role map, so
/// a pass over many emails builds the map once.
fn gmail_labels_with(roles: &HashMap<String, Option<Role>>, email: &Email) -> Vec<String> {
    let mut out = Vec::new();
    for mb_id in &email.mailbox_ids {
        let Some(role) = roles.get(mb_id.as_str()) else {
            continue;
        };
        match role {
            Some(Role::Inbox) => out.push("INBOX".to_string()),
            Some(Role::Sent) => out.push("SENT".to_string()),
            Some(Role::Drafts) => out.push("DRAFT".to_string()),
            Some(Role::Trash) => out.push("TRASH".to_string()),
            Some(Role::Junk) => out.push("SPAM".to_string()),
            Some(Role::Important) => out.push("IMPORTANT".to_string()),
            Some(Role::Archive) => {}
            None => out.push(format!("Label_{mb_id}")),
        }
    }
    if !has_system_keyword(&email.keywords, "$seen") {
        out.push("UNREAD".to_string());
    }
    if has_system_keyword(&email.keywords, "$flagged") {
        out.push("STARRED".to_string());
    }
    if has_system_keyword(&email.keywords, "$draft") {
        out.push("DRAFT".to_string());
    }
    for keyword in &email.keywords {
        if gmail_keyword_label(keyword) {
            out.push(format!("Label_{keyword}"));
        }
    }
    if let Some(category) = email.gmail_category {
        out.push(category.label_id().to_string());
    }
    out.sort();
    out.dedup();
    out
}

impl EmailSeen {
    fn of(e: &Email, roles: &HashMap<String, Option<Role>>) -> Self {
        Self {
            account_id: e.account_id.clone(),
            thread_id: e.thread_id.clone(),
            visible: e.jmap_visible(),
            labels: gmail_labels_with(roles, e),
        }
    }
}

impl Fixture {
    /// Current Gmail `historyId` for `account_id`, as a `u64`. Mapped
    /// from the per-account change-log counter as `counter + 1` so a
    /// freshly-loaded fixture reports `1` (never `0`; real Gmail
    /// history ids are never zero and several tests pin the load-time
    /// value at `1`). The profile, thread and history cursor use this
    /// account head, so a mutation on one account
    /// never moves a sibling account's Gmail cursor.
    pub fn gmail_history_id(&self, account_id: &str) -> u64 {
        self.account_logs
            .get(account_id)
            .map(|l| l.counter)
            .unwrap_or(0)
            + 1
    }

    /// Message version in the account's history counter space.
    pub fn gmail_message_history_id(&self, email: &Email) -> u64 {
        self.account_logs.get(&email.account_id).map_or(1, |log| {
            log.modseq_for_email(&email.id).max(
                log.gmail_label_versions
                    .get(&email.id)
                    .map_or(1, |counter| counter + 1),
            )
        })
    }

    /// Walk `account_id`'s change log for the Gmail `history.list`
    /// projection: one [`GmailHistoryRecord`] per transition newer than
    /// `start` (the requested `startHistoryId`, in the reported
    /// `counter + 1` space). Returns [`GmailHistory::Unknown`] when
    /// the bounded ring evicted a Gmail-bearing transition newer than
    /// `start` (evicted mail-free transitions lose nothing and do not
    /// count) so the caller can 404 and trigger a full
    /// re-sync, matching real Gmail, and likewise when `start` is past
    /// the current id (never issued). `start` equal to the current id
    /// yields an empty delta paired with the current id. A transition
    /// projects one record (empty when it has no Gmail content; the
    /// `history.list` handler drops those along with its `historyTypes`
    /// filter), or several sharing its id when a message id is deleted
    /// and added again inside it (see the cut rule below).
    pub fn gmail_history_since(&self, account_id: &str, start: u64) -> GmailHistory {
        // Map the reported id back to counter space (`reported =
        // counter + 1`). `start == 0` and `start == 1` both mean "from
        // the seed" (counter 0).
        let start = start.saturating_sub(1);
        let Some(log) = self.account_logs.get(account_id) else {
            // Never mutated: the seed (counter 0) is the only known
            // point. Anything newer can't be reconstructed.
            return if start == 0 {
                GmailHistory::Delta {
                    records: Vec::new(),
                    history_id: 1,
                }
            } else {
                GmailHistory::Unknown
            };
        };
        let current = log.counter;
        if start > current {
            // A cursor ahead of the head was never issued; answering it
            // with an empty delta would hand back a LOWER watermark the
            // client then checkpoints. Same answer as a never-mutated
            // account gives any id past 1.
            return GmailHistory::Unknown;
        }
        if start == current {
            return GmailHistory::Delta {
                records: Vec::new(),
                history_id: current + 1,
            };
        }
        // `front_from` is the `from` counter of the oldest retained
        // transition. A `start` below it is answerable only if every
        // transition evicted after it was mail-free: one at or above the
        // newest evicted Gmail-bearing transition's `to` counter lost
        // nothing it would have been shown (history is exclusive of the
        // start, hence the inclusive floor).
        let front_from = current - log.transitions.len() as u64;
        if start < front_from && start < log.gmail_evicted_through {
            return GmailHistory::Unknown;
        }
        let mut records = Vec::new();
        for (j, t) in log.transitions.iter().enumerate() {
            let to_counter = front_from + 1 + j as u64;
            if to_counter <= start {
                continue;
            }
            // A Gmail client drains one record in a fixed order (every
            // add, then every delete, then label changes), so a record
            // cannot say "delete X, then add X". Lifetime events are cut
            // into a new record exactly where an add follows a delete of
            // the same id; the cut records carry the transition's one id
            // (they are one atomic commit, and the response `historyId`
            // is the only cursor boundary). Label deltas belong to
            // lifetimes spanning the transition, so they ride the last.
            let mut cut: Vec<GmailHistoryRecord> = vec![GmailHistoryRecord::empty(to_counter + 1)];
            for event in &t.gmail_events {
                let record = cut.last_mut().expect("cut starts non-empty");
                match event {
                    GmailEvent::Added(snapshot) => {
                        if record
                            .messages_deleted
                            .iter()
                            .any(|m| m.id == snapshot.email.id)
                        {
                            cut.push(GmailHistoryRecord::empty(to_counter + 1));
                        }
                        cut.last_mut()
                            .expect("cut starts non-empty")
                            .messages_added
                            .push(snapshot.clone());
                    }
                    GmailEvent::Deleted { message, .. } => {
                        record.messages_deleted.push(message.clone());
                    }
                }
            }
            let last = cut.last_mut().expect("cut starts non-empty");
            last.labels_added = t
                .email_label_changes
                .iter()
                .filter(|c| !c.added.is_empty())
                .map(|c| (c.message.id.clone(), c.added.clone()))
                .collect();
            last.labels_removed = t
                .email_label_changes
                .iter()
                .filter(|c| !c.removed.is_empty())
                .map(|c| (c.message.id.clone(), c.removed.clone()))
                .collect();
            last.label_threads = t
                .email_label_changes
                .iter()
                .map(|c| (c.message.id.clone(), c.message.thread_id.clone()))
                .collect();
            records.extend(cut);
        }
        GmailHistory::Delta {
            records,
            history_id: current + 1,
        }
    }
}

/// A subject as [`Fixture::reply_thread`] compares it: leading list tags
/// (`[...]`) and reply / forward prefixes (`Re`, `Fwd`, `Fw`, `Aw`, `Sv`,
/// `Vs`, each followed by `:`) stripped repeatedly, then every whitespace
/// character dropped and the rest lowercased. A fixed predicate, not
/// an exhaustive list of localized prefixes.
pub fn thread_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let before = s;
        if let Some(rest) = s.strip_prefix('[')
            && let Some(end) = rest.find(']')
        {
            s = rest[end + 1..].trim_start();
        }
        for prefix in ["re", "fwd", "fw", "aw", "sv", "vs"] {
            if s.len() > prefix.len()
                && s.is_char_boundary(prefix.len())
                && s[..prefix.len()].eq_ignore_ascii_case(prefix)
                && s[prefix.len()..].trim_start().starts_with(':')
            {
                s = s[prefix.len()..].trim_start()[1..].trim_start();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Compute one email's Gmail label-set delta from its before / after
/// label sets. Returns `None` when nothing moved (so a body-only
/// update records no spurious `labelsAdded` / `labelsRemoved`).
fn gmail_label_change(
    id: &str,
    thread_id: &str,
    old: &[String],
    new: &[String],
) -> Option<EmailLabelChange> {
    let added: Vec<String> = new.iter().filter(|l| !old.contains(l)).cloned().collect();
    let removed: Vec<String> = old.iter().filter(|l| !new.contains(l)).cloned().collect();
    if added.is_empty() && removed.is_empty() {
        None
    } else {
        Some(EmailLabelChange {
            message: GmailMessageRef {
                id: id.to_string(),
                thread_id: thread_id.to_string(),
            },
            watch_labels: old.iter().chain(&added).cloned().collect(),
            added,
            removed,
        })
    }
}

impl Transition {
    /// Whether this transition produces Gmail `history.list` content: a
    /// message lifetime that began or ended, or a label-set change. The
    /// predicate used for the Gmail cursor eviction floor
    /// (`ChangeLog::gmail_evicted_through`). Call it on a per-account
    /// transition because the aggregate transition mixes accounts.
    pub fn carries_gmail_history(&self) -> bool {
        !self.gmail_events.is_empty() || !self.email_label_changes.is_empty()
    }

    /// One label set per Gmail history change in this account.
    fn gmail_change_labels(&self) -> Vec<Vec<String>> {
        self.gmail_events
            .iter()
            .map(|event| match event {
                GmailEvent::Added(snapshot) => &snapshot.labels,
                GmailEvent::Deleted { labels, .. } => labels,
            })
            .chain(
                self.email_label_changes
                    .iter()
                    .map(|change| &change.watch_labels),
            )
            .cloned()
            .collect()
    }
}

/// Result of [`Fixture::gmail_history_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GmailHistory {
    /// `start` predates the retained log; the caller must 404 so the
    /// client falls back to a full re-sync.
    Unknown,
    /// Records newer than `start` (possibly empty) plus the current
    /// top-level `historyId` to echo back.
    Delta {
        records: Vec<GmailHistoryRecord>,
        history_id: u64,
    },
}

/// One Gmail `history.list` record, projected from a single change-log
/// transition. Adds carry snapshots. Deletes and label deltas carry
/// the message and thread ids observed during their lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailHistoryRecord {
    pub id: u64,
    pub messages_added: Vec<GmailMessageSnapshot>,
    pub messages_deleted: Vec<GmailMessageRef>,
    pub labels_added: Vec<(String, Vec<String>)>,
    pub labels_removed: Vec<(String, Vec<String>)>,
    pub label_threads: BTreeMap<String, String>,
}

impl GmailHistoryRecord {
    fn empty(id: u64) -> Self {
        Self {
            id,
            messages_added: Vec::new(),
            messages_deleted: Vec::new(),
            labels_added: Vec::new(),
            labels_removed: Vec::new(),
            label_threads: BTreeMap::new(),
        }
    }
}

/// One Gmail message lifetime beginning or ending inside a transition.
/// A transition keeps them in lifetime order per id, which is what lets
/// [`Fixture::gmail_history_since`] replay a reissued id correctly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GmailEvent {
    /// A lifetime began; the snapshot is the message as Gmail would list
    /// it (for a lifetime that also ended in the transition, as it was
    /// when it ended).
    Added(GmailMessageSnapshot),
    /// A lifetime ended, owned by `account_id`.
    Deleted {
        message: GmailMessageRef,
        account_id: String,
        labels: Vec<String>,
    },
}

impl GmailEvent {
    /// The account whose history the event belongs to.
    pub fn account_id(&self) -> &str {
        match self {
            Self::Added(snapshot) => &snapshot.email.account_id,
            Self::Deleted { account_id, .. } => account_id,
        }
    }
}

/// Build a [`Transition`] from a `MutationDiff` and its
/// `(from_state, to_state)` token pair, moving every id list across
/// and asserting the parallel destroyed-vectors stay aligned. Used
/// both for the per-account transitions pushed into each log and for
/// the cross-account aggregate `record_transition` returns.
fn transition_from_diff(from_state: String, to_state: String, diff: MutationDiff) -> Transition {
    let trans = Transition {
        from_state,
        to_state,
        email_created: diff.email_created,
        email_updated: diff.email_updated,
        email_destroyed: diff.email_destroyed,
        email_destroyed_accounts: diff.email_destroyed_accounts,
        email_label_changes: diff.email_label_changes,
        gmail_events: diff.gmail_events,
        email_jmap: diff.email_jmap,
        mailbox_created: diff.mailbox_created,
        mailbox_updated: diff.mailbox_updated,
        mailbox_destroyed: diff.mailbox_destroyed,
        mailbox_destroyed_accounts: diff.mailbox_destroyed_accounts,
        mailbox_counts_moved: diff.mailbox_counts_moved,
        listed_events: diff.listed_events,
        event_created: diff.event_created,
        event_updated: diff.event_updated,
        event_destroyed: diff.event_destroyed,
        event_destroyed_parents: diff.event_destroyed_parents,
        calendar_created: diff.calendar_created,
        calendar_updated: diff.calendar_updated,
        calendar_destroyed: diff.calendar_destroyed,
        calendar_destroyed_accounts: diff.calendar_destroyed_accounts,
        contact_created: diff.contact_created,
        contact_updated: diff.contact_updated,
        contact_destroyed: diff.contact_destroyed,
        contact_destroyed_parents: diff.contact_destroyed_parents,
        contact_folder_created: diff.contact_folder_created,
        contact_folder_updated: diff.contact_folder_updated,
        contact_folder_destroyed: diff.contact_folder_destroyed,
        contact_folder_destroyed_accounts: diff.contact_folder_destroyed_accounts,
        category_created: diff.category_created,
        category_updated: diff.category_updated,
        category_destroyed: diff.category_destroyed,
        category_destroyed_accounts: diff.category_destroyed_accounts,
        acl_granted: diff.acl_granted,
        acl_revoked: diff.acl_revoked,
        identity_updated: diff.identity_updated,
        presence: diff.presence,
    };
    debug_assert_eq!(
        trans.event_destroyed.len(),
        trans.event_destroyed_parents.len(),
        "event_destroyed_parents must be parallel to event_destroyed"
    );
    debug_assert_eq!(
        trans.contact_destroyed.len(),
        trans.contact_destroyed_parents.len(),
        "contact_destroyed_parents must be parallel to contact_destroyed"
    );
    debug_assert_eq!(
        trans.email_destroyed.len(),
        trans.email_destroyed_accounts.len(),
        "email_destroyed_accounts must be parallel to email_destroyed"
    );
    debug_assert_eq!(
        trans.mailbox_destroyed.len(),
        trans.mailbox_destroyed_accounts.len(),
        "mailbox_destroyed_accounts must be parallel to mailbox_destroyed"
    );
    debug_assert_eq!(
        trans.calendar_destroyed.len(),
        trans.calendar_destroyed_accounts.len(),
        "calendar_destroyed_accounts must be parallel to calendar_destroyed"
    );
    debug_assert_eq!(
        trans.contact_folder_destroyed.len(),
        trans.contact_folder_destroyed_accounts.len(),
        "contact_folder_destroyed_accounts must be parallel to contact_folder_destroyed"
    );
    debug_assert_eq!(
        trans.category_destroyed.len(),
        trans.category_destroyed_accounts.len(),
        "category_destroyed_accounts must be parallel to category_destroyed"
    );
    trans
}

/// One named entry in the incremental-sync script. Authored via
/// the Lua `change({ id = "...", ... })` builder. Steps are
/// applied atomically: the handler accumulates every op's resource
/// touch into one `MutationDiff` and routes it through a single
/// `Fixture::mutate` call, so the change_log gains exactly one
/// `Transition` per step. That keeps `Email/changes` collapse rules
/// natural - within-step create+destroy cancels, create+update
/// collapses, etc. - even when a step does several things.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStep {
    pub id: String,
    pub ops: Vec<ChangeOp>,
}

/// A single mutation in a [`ChangeStep`]. Patches use the same wire
/// shape as JMAP `Email/set` / `Mailbox/set` (`keywords` /
/// `keywords/<flag>`, `mailboxIds` / `mailboxIds/<id>`, plus the
/// mailbox metadata properties), so the step handler can route them
/// through `crate::jmap::apply_email_patch` /
/// `crate::jmap::apply_mailbox_patch` rather than reimplementing.
///
/// `EmailMove` is a convenience alias for "update the email's
/// `mailboxIds` to this exact set". It applies as a regular update
/// (the diff lands in `email_updated`) but the step handler also
/// surfaces it under `changes.emails.moved` in the response so test
/// harnesses can distinguish a move from a flag flip without
/// re-walking the resulting state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeOp {
    EmailCreate(Box<Email>),
    EmailUpdate {
        id: String,
        patch: serde_json::Value,
    },
    EmailMove {
        id: String,
        mailbox_ids: Vec<String>,
    },
    EmailDestroy {
        id: String,
    },
    /// A scripted destroy that leaves an inventory-only snapshot.
    EmailDestroyStale {
        id: String,
        transitions: u32,
    },
    /// Set or clear a message's Exchange reaction state mid-run. Does
    /// not route through `apply_email_patch`: reactions are not a JMAP
    /// `Email/set` property, they are Graph named extended properties
    /// with no JMAP equivalent, so the op writes the two fixture slots
    /// directly. Applies as a regular update (the diff lands in
    /// `email_updated`) so a consumer's delta cycle sees the message
    /// move.
    ///
    /// `clear` wipes both slots back to absent - the "reaction
    /// removed" case, which a consumer must be able to tell apart from
    /// "reaction present with count 0". Setting and clearing in one op
    /// is rejected. A `None` field with `clear = false` leaves that
    /// slot untouched, so a step can bump the count without restating
    /// the owner's reaction.
    EmailReaction {
        id: String,
        reaction_type: Option<String>,
        reaction_count: Option<i64>,
        clear: bool,
    },
    MailboxCreate(Box<Mailbox>),
    MailboxUpdate {
        id: String,
        patch: serde_json::Value,
    },
    MailboxDestroy {
        id: String,
    },
    /// Reset the mailbox's IMAP UID space as a server does after an
    /// index rebuild: a strictly greater UIDVALIDITY, and its live
    /// messages renumbered from UID 1 in their existing order (so
    /// UIDNEXT becomes count + 1). The mailbox and its messages are
    /// otherwise untouched. Lands as a `mailbox_updated` on the owner's
    /// log; the renumbering itself commits with the step (see
    /// [`MutationDiff::mailbox_uids_reset`]).
    MailboxResetUids {
        id: String,
    },
    EventCreate(Box<Event>),
    EventUpdate {
        id: String,
        patch: serde_json::Value,
        occurrence_edits: Option<Vec<RawOccurrenceEdit>>,
    },
    EventDestroy {
        id: String,
    },
    ContactFolderCreate(Box<ContactFolder>),
    ContactFolderUpdate {
        id: String,
        patch: serde_json::Value,
    },
    ContactFolderDestroy {
        id: String,
    },
    ContactCreate(Box<Contact>),
    ContactUpdate {
        id: String,
        patch: serde_json::Value,
    },
    ContactDestroy {
        id: String,
    },
    GroupCreate(Box<Group>),
    GroupUpdate {
        id: String,
        display_name: Option<String>,
        mail: Option<Option<String>>,
        group_types: Option<Vec<String>>,
        members: Option<Vec<String>>,
    },
    GroupDestroy {
        id: String,
    },
    /// Grant `identifier` (a declared account id) access to
    /// `mailbox_id` (an owned mailbox), i.e. add the `[[acl]]` row a
    /// static fixture would have declared. `rights` defaults to
    /// [`DEFAULT_SHARED_RIGHTS`]. Re-granting an existing pair with
    /// different rights re-rights it; re-granting with identical
    /// rights is rejected (a script that grants twice is a script
    /// bug, same as a duplicate create).
    AclGrant {
        mailbox_id: String,
        identifier: String,
        rights: String,
    },
    /// Withdraw the `(mailbox_id, identifier)` grant. Rejected when
    /// no such grant exists.
    AclRevoke {
        mailbox_id: String,
        identifier: String,
    },
}

/// Fixture-side OAuth configuration. Optional in TOML/Lua; defaults
/// to `enforce = false` (every credential accepted). When `enforce = true`, the JMAP /
/// Graph / Gmail HTTP listeners reject requests whose
/// `Authorization: Bearer <token>` is not in the active token set
/// (managed by `crate::oauth::TokenStore`). IMAP and SMTP have
/// their own auth surfaces and are unaffected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthConfig {
    pub enforce: bool,
    /// Issuer string echoed back in `userinfo` responses. Most
    /// fixtures don't care; the default keeps userinfo
    /// self-consistent without a fixture-side decision.
    pub issuer: String,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            enforce: false,
            issuer: "https://saehrimnir.test/oauth".to_string(),
        }
    }
}

/// A fixture-declared request trigger: apply one change-script step,
/// and announce it on the push feed, IMMEDIATELY BEFORE a nominated
/// request is served.
///
/// This is the mock's ordering affordance for cold start. A consumer
/// doing an initial backfill walks a paginated inventory while a live
/// change feed runs alongside it, and the interesting behaviour lives
/// at the seam: an object announced by the feed while the walk is
/// mid-flight may also be served by the walk. That is not reachable by
/// driving `POST /test/fixture/step` between requests - that only ever
/// interleaves BETWEEN whole request/response pairs, and the consumer
/// controls when it asks. The step has to land while the walk is in
/// flight, at a point the fixture author picked.
///
/// Firing happens in each HTTP listener's logging middleware, before
/// the handler runs, so the mutation and its push are strictly ordered
/// ahead of the response the handler then computes. `nth` picks WHICH
/// matching request to fire before: before the page that CONTAINS the
/// id (the feed and the page both offer it), or before a later page
/// (the id was already handed out when the feed changed it).
///
/// The ceiling is request granularity, and it is worth stating because
/// it bounds what any fixture built on this can honestly claim. A
/// window between two operations INSIDE a consumer, with no request
/// in between, cannot be addressed from here however the trigger is
/// keyed - there is no server interaction in that window to order
/// against. What the mock guarantees is where the change lands in the
/// request sequence; what the consumer's tasks then do with it is not
/// the mock's to schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnounceTrigger {
    /// Change-script step id to apply. Must name the step the cursor
    /// is actually at when the trigger fires - the script stays a
    /// linear sequence and the trigger only decides WHEN each step
    /// lands, never reorders them. A mismatch is recorded and the
    /// mutation is skipped rather than silently applying the wrong
    /// step.
    pub step: String,
    /// Request-line prefix to match, `"<METHOD> <path>"` with no query
    /// string (e.g. `"GET /gmail/v1/users/me/messages"`). Prefix
    /// rather than equality so a fixture does not have to spell out
    /// paging parameters that live in the path.
    pub before: String,
    /// Gmail history request-line prefix that can satisfy this hold.
    pub hold_until: Option<String>,
    /// Fire before the `nth` matching request, 1-based. Counted per
    /// trigger and process-volatile (reset by
    /// `POST /test/fixture/reset`), never part of fixture state.
    pub nth: u32,
}

/// Fixture-side CalDAV server capabilities.
///
/// Controls explicit RSVP discovery, outbox access and the outbox response.
/// It exists because a client can DERIVE a capability from discovery
/// rather than hardcoding it - the CalDAV client computes
/// whether it supports event RSVP from whether the principal PROPFIND
/// returns both a `CALDAV:schedule-outbox-URL` and a
/// `CALDAV:calendar-user-address-set`
/// (`caldav capabilities.rs::scheduling_available`). A mock that
/// always advertises them can only ever prove the TRUE branch of that
/// derivation; the FALSE branch - a plain RFC 4791 store that can hold
/// events but cannot transmit a reply to an organizer - is the case
/// the derivation exists for, and it needs a fixture that stages a
/// server without scheduling.
///
/// Defaults to `true`, so every fixture authored before this block
/// existed keeps advertising exactly what it advertised before and no
/// current gate moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDavConfig {
    /// When false, `propfind_principal` omits BOTH scheduling props
    /// even if the client asks for them, and the schedule outbox
    /// stops handling scheduling (a POST there is a 404). The id
    /// becomes available to ordinary calendars. Omitting only one of
    /// the two, or serving an empty element, would be a different and
    /// less honest scenario - a half-scheduling server - so the knob
    /// is deliberately all-or-nothing.
    pub scheduling: bool,
    /// Fixture-authored UTF-8 body served verbatim by an enabled outbox.
    pub schedule_response_xml: String,
}

impl CalDavConfig {
    pub(crate) const OUTBOX: &str = "outbox";

    /// The scheduling endpoint shares the calendar-home namespace.
    pub(crate) fn is_outbox(&self, id: &str) -> bool {
        self.scheduling && id == Self::OUTBOX
    }
}

impl Default for CalDavConfig {
    fn default() -> Self {
        Self {
            scheduling: true,
            schedule_response_xml: String::new(),
        }
    }
}

/// Fixture-side JMAP capability switches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct JmapConfig {
    #[serde(default)]
    pub stalwart_jmap: bool,
}

/// Fixture-side SMTP settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SmtpConfig {
    /// When true, every submission the SMTP listener logs (including
    /// one a `DATA_END` drop records) from an `AUTH`-ed connection is
    /// also stored byte for byte as a `$seen` email in that account's
    /// `role = "sent"` mailbox, through one `email_create` transition.
    /// An account with no Sent mailbox files nothing.
    pub file_sent: bool,
    pub implicit_tls: bool,
    pub ehlo_greeting: Option<String>,
    pub ehlo_capabilities: Option<Vec<String>>,
    pub post_auth_ehlo: Option<SmtpReplyRule>,
}

/// Replace matching command replies after successful AUTH followed by EHLO.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpReplyRule {
    pub commands: Vec<String>,
    pub replies: Vec<String>,
    #[serde(default)]
    pub disconnect: bool,
    pub before: Option<String>,
}

/// Fixture-side IMAP advertisements and LIST attributes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImapConfig {
    pub capabilities: Option<Vec<String>>,
    pub authenticated_capabilities: Option<Vec<String>>,
    pub list_children: bool,
    pub list_special_use: bool,
    pub list_suppress_flags: Vec<String>,
    pub list_unmarked_subtrees: Vec<String>,
}

/// Account-discovery surface served on the JMAP HTTP listener.
///
/// Mirrors ratatoskr's multi-stage discovery cascade: WebFinger
/// (`/.well-known/webfinger`), OIDC discovery
/// (`/.well-known/openid-configuration`), and Mozilla autoconfig
/// (`/mail/config-v1.1.xml`). Each entry is keyed by the URL
/// path-prefix the request arrives at - ratatoskr's discovery
/// rewrites `https://{domain}/.well-known/...` to
/// `${BASE}/{domain}/.well-known/...`, so the prefix is typically
/// the bare domain (`corp.test`) but may be any sub-path
/// (`idp/realms/corp`) when a WebFinger response chained the
/// client onto a sub-issuer. See
/// `docs/protocols/discovery.md`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoveryConfig {
    pub entries: Vec<DiscoveryEntry>,
    /// EWS Autodiscover redirect answers (`[[autodiscover_redirect]]`),
    /// served on the EWS mounts rather than the JMAP listener. See
    /// [`AutodiscoverRedirect`].
    pub autodiscover_redirects: Vec<AutodiscoverRedirect>,
}

impl DiscoveryConfig {
    pub fn lookup(&self, prefix: &str) -> Option<&DiscoveryEntry> {
        self.entries.iter().find(|e| e.prefix == prefix)
    }
}

/// One staged Autodiscover redirect: a request for `mailbox` arriving at
/// `endpoint` is answered with a redirect instead of settings (SOAP
/// user-level `RedirectAddress` / `RedirectUrl`, POX `redirectAddr` /
/// `redirectUrl`). `endpoint` `None` matches the canonical Autodiscover
/// paths; an exact endpoint row wins over such a default row. See
/// `docs/protocols/ews.md` "Autodiscover redirects".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutodiscoverRedirect {
    /// The asked address, compared case-insensitively.
    pub mailbox: String,
    /// The path the request must arrive at, already normalized (see
    /// [`autodiscover_path`]).
    pub endpoint: Option<String>,
    pub target: AutodiscoverTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutodiscoverTarget {
    /// Re-ask for this address.
    Address(String),
    /// Re-ask at this URL: a normalized `/autodiscover/...` path the EWS
    /// mount serves and prefixes with its own base, or an absolute URL
    /// emitted verbatim and never served (negative tests).
    Url(String),
}

/// Resource ids used as complete URI path segments must survive URL
/// normalization. DAV member IDs also occupy a bare segment in other
/// protocol projections, even when DAV appends a file suffix.
pub(crate) fn valid_collection_segment(id: &str) -> bool {
    !matches!(id, "" | "." | "..")
}

pub(crate) fn check_contact_folder_id(id: &str, is_default: bool) -> Result<(), String> {
    check_resource_id("contact_folder", id)?;
    if id == "default" && !is_default {
        return Err("contact_folder id \"default\" requires is_default = true".into());
    }
    Ok(())
}

fn check_resource_id(kind: &str, id: &str) -> Result<(), String> {
    if valid_collection_segment(id) {
        Ok(())
    } else {
        Err(format!(
            "{kind} id {id:?} must be a non-empty DAV path segment other than . or .."
        ))
    }
}

/// Validate a path-relative Autodiscover endpoint. It must survive URL
/// serialization unchanged - the client parses the emitted URL and the
/// mock routes and matches on the same string - so it is restricted to
/// `/autodiscover/` plus unreserved ASCII segments, none empty, `.` or
/// `..`.
fn autodiscover_path(context: &str, path: &str) -> Result<String, String> {
    let rest = path
        .strip_prefix("/autodiscover/")
        .ok_or_else(|| format!("{context} {path:?} must start with /autodiscover/"))?;
    let stable = rest.split('/').all(|seg| {
        valid_collection_segment(seg)
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    });
    if !stable {
        return Err(format!(
            "{context} {path:?}: segments must be non-empty, not . or .., and use only ASCII letters, digits and - . _ ~"
        ));
    }
    Ok(path.to_string())
}

fn normalize_autodiscover_redirects(
    raw: Vec<RawAutodiscoverRedirect>,
) -> Result<Vec<AutodiscoverRedirect>, String> {
    let mut out: Vec<AutodiscoverRedirect> = Vec::with_capacity(raw.len());
    for r in raw {
        if r.mailbox.trim().is_empty() {
            return Err("autodiscover_redirect: mailbox must be non-empty".to_string());
        }
        let endpoint = r
            .endpoint
            .map(|p| autodiscover_path("autodiscover_redirect endpoint", &p))
            .transpose()?;
        let target = match (r.redirect_address, r.redirect_url) {
            (Some(a), None) if !a.trim().is_empty() => AutodiscoverTarget::Address(a),
            (None, Some(u)) if u.starts_with("http://") || u.starts_with("https://") => {
                AutodiscoverTarget::Url(u)
            }
            (None, Some(u)) => AutodiscoverTarget::Url(autodiscover_path(
                "autodiscover_redirect redirect_url",
                &u,
            )?),
            _ => {
                return Err(format!(
                    "autodiscover_redirect for {:?}: set exactly one of redirect_address and redirect_url",
                    r.mailbox
                ));
            }
        };
        if out
            .iter()
            .any(|o| o.mailbox.eq_ignore_ascii_case(&r.mailbox) && o.endpoint == endpoint)
        {
            return Err(format!(
                "duplicate autodiscover_redirect for {:?} at {:?}",
                r.mailbox, endpoint
            ));
        }
        out.push(AutodiscoverRedirect {
            mailbox: r.mailbox,
            endpoint,
            target,
        });
    }
    Ok(out)
}

/// `[[autodiscover_redirect]]`, see [`AutodiscoverRedirect`].
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawAutodiscoverRedirect {
    pub(crate) mailbox: String,
    #[serde(default)]
    pub(crate) endpoint: Option<String>,
    #[serde(default)]
    pub(crate) redirect_address: Option<String>,
    #[serde(default)]
    pub(crate) redirect_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryEntry {
    /// Path prefix without surrounding slashes - the bit between
    /// the listener root and `/.well-known/...` (or the
    /// `/mail/config-v1.1.xml` suffix). Insertion-ordered.
    pub prefix: String,
    pub webfinger: Option<WebFingerDoc>,
    pub oidc: Option<OidcDoc>,
    pub autoconfig: Option<AutoconfigDoc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WebFingerDoc {
    pub links: Vec<WebFingerLink>,
    /// Escape hatch: when present, the handler serves this body
    /// verbatim and ignores `links`. Drives malformed-JRD
    /// negative tests.
    pub raw_body: Option<String>,
    /// Overrides the default `application/jrd+json` content type.
    /// Used to assert ratatoskr tolerates `application/json` and
    /// rejects `text/html`.
    pub raw_content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFingerLink {
    pub rel: String,
    /// Absolute (`http://...` / `https://...`) -> emitted verbatim;
    /// path-relative (`/idp/realms/corp`) -> the handler prefixes
    /// the live listener base URL at emit time. Path-relative is
    /// the right default; the absolute form exists for negative
    /// tests (non-HTTPS scheme check).
    pub href: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcDoc {
    /// Self-claimed issuer. Path-relative -> prefixed at emit
    /// time. Per OIDC Discovery 1.0 §4.3, must equal the request
    /// URL minus `/.well-known/openid-configuration`; the loader
    /// does NOT enforce that match so negative tests can stage
    /// the mismatch by setting the issuer to a different prefix.
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub userinfo_endpoint: Option<String>,
    pub scopes_supported: Vec<String>,
    pub code_challenge_methods_supported: Vec<String>,
    pub token_endpoint_auth_methods_supported: Vec<String>,
    pub raw_body: Option<String>,
    pub raw_content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoconfigDoc {
    /// Raw XML body. Substring `${BASE}` is replaced with the
    /// live listener base URL at emit time; other tokens are
    /// passed through verbatim. Authors supply IMAP and SMTP ports
    /// directly in the XML.
    pub raw_body: String,
    /// Defaults to `application/xml` when None.
    pub raw_content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Calendar {
    pub id: String,
    pub name: String,
    /// Echoed as `color` in Graph responses. Real Graph uses the
    /// enum names `lightBlue` / `lightGreen` / etc.; we accept any
    /// string and pass it through.
    pub color: Option<String>,
    /// The loader allows at most one marked default per account.
    pub is_default: bool,
    /// Account this calendar belongs to. See `Mailbox::account_id`.
    pub account_id: String,
    /// CalDAV empty-207 mode. When true, the CalDAV `calendar-query`
    /// REPORT returns an empty-but-successful 207 multistatus (zero
    /// `<D:response>` rows) regardless of the events the calendar
    /// holds. Exercises the consumer's empty-pull deletion guard
    /// (the CalDAV client suppresses a mass-delete when
    /// a populated previous snapshot diffs against an empty current
    /// one). Other protocols ignore it. False by default.
    pub caldav_empty_report: bool,
    /// The account's access to this calendar, in Google Calendar's
    /// vocabulary. The Google client reads `accessRole` as a capability
    /// (owner and writer may create, update and delete events), and the
    /// gcal listener refuses a write the role does not allow. Owner by
    /// default, which is also what MKCALENDAR creates.
    pub access_role: CalendarRole,
    /// The calendar's IANA zone (Google `calendarList.timeZone`): the
    /// zone whose midnights frame an all-day date on Google range reads,
    /// and on Graph ones for an all-day event that names no zone of its
    /// own ([`Event::time_zone`]), and on CalDAV range reads whose REPORT
    /// names no `C:timezone` (RFC 4791 7.3). `None` is UTC.
    pub time_zone: Option<String>,
    /// The `calendar-timezone` a CalDAV MKCALENDAR submitted (the
    /// decoded iCalendar text), served back verbatim when the property
    /// is requested. Its TZID set [`Self::time_zone`], and the bundled
    /// tzdb zone of that name is what every read computes with, not the
    /// submitted observances. Never authored: a fixture zone is a server
    /// default, not the property. `None` for every authored calendar.
    pub caldav_timezone: Option<String>,
}

impl Calendar {
    /// The resolved [`Self::time_zone`], UTC when absent.
    pub fn zone(&self) -> jiff::tz::TimeZone {
        self.time_zone
            .as_deref()
            .and_then(|z| crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana))
            .unwrap_or(jiff::tz::TimeZone::UTC)
    }
}

/// A calendar `accessRole` (Google Calendar v3 `calendarList`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalendarRole {
    #[default]
    Owner,
    Writer,
    Reader,
    FreeBusyReader,
}

impl CalendarRole {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "writer" => Some(Self::Writer),
            "reader" => Some(Self::Reader),
            "freeBusyReader" => Some(Self::FreeBusyReader),
            _ => None,
        }
    }

    pub fn as_google(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Writer => "writer",
            Self::Reader => "reader",
            Self::FreeBusyReader => "freeBusyReader",
        }
    }

    /// Whether the role may create, change and delete events. The one
    /// event-write rule every calendar listener projects (Google
    /// `accessRole`, Graph `canEdit`, the CalDAV privilege set, JMAP
    /// `myRights`) and enforces on its writes. Reads are not gated by
    /// role: the role is a write-capability simulation, not free/busy
    /// isolation.
    pub fn can_write_events(self) -> bool {
        matches!(self, Self::Owner | Self::Writer)
    }

    /// Whether the role may delete the calendar itself (JMAP
    /// `mayDelete`, a CalDAV collection DELETE): the owner only.
    pub fn can_delete_calendar(self) -> bool {
        matches!(self, Self::Owner)
    }
}

impl Fixture {
    /// The role `account_id` holds on `calendar_id`, `None` for a
    /// calendar the account does not hold.
    pub fn calendar_role(&self, account_id: &str, calendar_id: &str) -> Option<CalendarRole> {
        self.calendars_for(account_id)
            .find(|c| c.id == calendar_id)
            .map(|c| c.access_role)
    }

    /// The write-role check for events in `calendar_id`. Callers must
    /// resolve the calendar separately and report their protocol's
    /// missing-resource error. An absent calendar passes this role check.
    pub fn calendar_writes_events(&self, account_id: &str, calendar_id: &str) -> bool {
        self.calendar_role(account_id, calendar_id)
            .is_none_or(CalendarRole::can_write_events)
    }
}

/// A reminder / alarm attached to an [`Event`]. Projected as an
/// iCalendar `VALARM` on CalDAV and a JSCalendar `Alert` on JMAP;
/// Graph and Google do not carry reminders on the shared read
/// surface, so those projections omit it. Written by CalDAV PUT and
/// by JMAP master and occurrence alert writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    /// The trigger value. For a relative reminder this is an RFC 5545
    /// signed duration (`"-PT15M"` = fifteen minutes before the
    /// reference point); for an absolute reminder it is an iCalendar
    /// UTC date-time (`"20260602T110000Z"`).
    pub trigger: String,
    /// True when `trigger` is an absolute date-time; false when it is a
    /// relative duration offset. Selects `VALUE=DATE-TIME` on CalDAV
    /// and `AbsoluteTrigger` vs `OffsetTrigger` on JMAP.
    pub absolute: bool,
    /// Relative reminders only: when true the offset is measured from
    /// the event end (`RELATED=END` on CalDAV, `relativeTo: "end"` on
    /// JMAP) rather than the start. Ignored for absolute reminders.
    pub related_end: bool,
    /// Provider action (`DISPLAY` / `EMAIL` / `AUDIO`). Defaults to
    /// `DISPLAY` on emit when absent.
    pub action: Option<String>,
    /// Fixture-authored delivery fields for a synthesized EMAIL alarm.
    pub email: Option<ReminderEmail>,
    /// The alarm exactly as a CalDAV PUT wrote it: its unfolded content
    /// lines between `BEGIN:VALARM` and `END:VALARM`, in order. CalDAV
    /// serves these instead of the form synthesized from the fields above
    /// (which are derived from them), so whatever else the client put in
    /// the alarm (a DESCRIPTION, REPEAT / DURATION, ATTENDEE, an `X-`
    /// property, any parameter) is stored rather than refused or dropped.
    /// Only CalDAV can spell that content; JMAP projects the fields.
    /// `None` for an alarm authored any other way.
    pub ical: Option<Vec<String>>,
}

/// Delivery fields a fixture can supply for an EMAIL alarm.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReminderEmail {
    pub recipients: Vec<String>,
    pub subject: String,
    pub body: String,
}

impl Reminder {
    pub(crate) fn absolute_time(&self) -> Option<Timestamp> {
        if !self.absolute || self.related_end {
            return None;
        }
        let utc = self.trigger.strip_suffix('Z')?;
        let date = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", utc).ok()?;
        crate::timeutil::parse_utc_date(&date.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()).ok()
    }

    pub(crate) fn relative_time(&self) -> Option<(bool, crate::recurrence::Nominal)> {
        if self.absolute {
            return None;
        }
        let unsigned = self
            .trigger
            .strip_prefix(['-', '+'])
            .unwrap_or(&self.trigger);
        if !unsigned.starts_with('P') || unsigned.trim() != unsigned {
            return None;
        }
        let nominal = crate::recurrence::Nominal::parse(unsigned)?;
        (nominal.exact.subsec_nanos() == 0).then_some((self.trigger.starts_with('-'), nominal))
    }

    pub(crate) fn normalize_offset(offset: &str) -> Option<String> {
        let unsigned = offset.strip_prefix(['-', '+']).unwrap_or(offset);
        if !unsigned.starts_with('P') || unsigned.trim() != unsigned {
            return None;
        }
        let nominal = crate::recurrence::Nominal::parse(unsigned)?;
        if nominal.exact.subsec_nanos() != 0 {
            return None;
        }
        let mixed_week = unsigned.contains('W') && !unsigned.ends_with('W');
        let skipped_minutes =
            unsigned.contains('H') && unsigned.ends_with('S') && !unsigned.contains('M');
        if mixed_week || skipped_minutes {
            let sign = &offset[..offset.len() - unsigned.len()];
            return Some(format!("{sign}{nominal}"));
        }
        Some(offset.to_owned())
    }
}

/// Calendar availability, including distinctions that only Graph exposes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventAvailability {
    Free,
    Tentative,
    #[default]
    Busy,
    OutOfOffice,
    WorkingElsewhere,
    Unknown,
}

impl EventAvailability {
    pub(crate) fn is_free(self) -> bool {
        self == Self::Free
    }

    pub(crate) fn from_free(free: bool, prior: Option<Self>) -> Self {
        prior
            .filter(|old| old.is_free() == free)
            .unwrap_or(if free { Self::Free } else { Self::Busy })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventPrivacy {
    #[default]
    Public,
    Private,
    Secret,
    Personal,
}

/// Scheduling status of a live event. Cancellation does not retire the row
/// or exclude a recurrence slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventStatus {
    #[default]
    Confirmed,
    Tentative,
    Cancelled,
}

impl EventStatus {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "confirmed" => Some(Self::Confirmed),
            "tentative" => Some(Self::Tentative),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// A JSON read echoes the default for an unstated status. Keep the
    /// original omission when that echo is written through another API.
    pub(crate) fn apply_json(slot: &mut Option<Self>, value: Option<Self>) {
        match value {
            None => *slot = None,
            Some(status) if slot.unwrap_or_default() != status => *slot = Some(status),
            Some(_) => {}
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Tentative => "tentative",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: String,
    /// Account this event belongs to. Derived from the parent
    /// calendar's account at load time; an event whose declared
    /// `account_id` (if any) disagrees with its calendar's
    /// account is rejected.
    pub account_id: String,
    pub calendar_id: String,
    /// An absent STATUS is served as confirmed on JSON calendar surfaces.
    pub status: Option<EventStatus>,
    pub availability: Option<EventAvailability>,
    pub privacy: Option<EventPrivacy>,
    pub subject: String,
    pub body_preview: Option<String>,
    pub body_text: Option<String>,
    pub start: Timestamp,
    pub end: Timestamp,
    pub location: Option<String>,
    pub participants: Vec<EventParticipant>,
    pub is_all_day: bool,
    /// RFC 5545 RRULE value (no `RRULE:` prefix - just the body,
    /// e.g. `"FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=10"`). None means
    /// single-instance. CalDAV / gcal carry this verbatim; JMAP
    /// (JSCalendar) and Graph parse it into structured form via
    /// [`crate::recurrence::ParsedRule`].
    pub recurrence_rule: Option<String>,
    /// Per RFC 5545 EXDATE: the start instant of each excluded
    /// occurrence (midnight UTC for an all-day series). Each renders as
    /// one EXDATE line / array entry in CalDAV / gcal and as an
    /// `{"excluded": true}` `recurrenceOverrides` entry in JSCalendar;
    /// Graph models exclusions as exception events and emits none.
    /// Empty by default.
    pub recurrence_exdates: Vec<Timestamp>,
    /// Per RFC 5545 RDATE: the start of each explicitly included
    /// occurrence, in the same value domain as `recurrence_exdates`
    /// (an instant; the date label of an all-day series; the civil label
    /// of a floating one), sorted and distinct. The series is DTSTART,
    /// the rule's slots and these ([`crate::recurrence::Series`]); an
    /// event with inclusions recurs even without a rule. CalDAV and
    /// Google carry them as `RDATE` lines, JSCalendar as `{}`
    /// `recurrenceOverrides` entries; Graph serves their occurrences and
    /// no pattern when one is not a rule slot. Empty by default.
    pub recurrence_rdates: Vec<Timestamp>,
    /// The IANA zone a timed event was written in: the zone its wall
    /// clock and its recurrence are anchored to. `start` / `end` are
    /// real instants whatever this holds; the zone is what each
    /// projection renders them in (CalDAV `DTSTART;TZID=<zone>:<local>`,
    /// JMAP a bare local `start` plus `timeZone`, Graph
    /// `originalStartTimeZone` and `recurrenceTimeZone`, Google
    /// `timeZone`) and what a client expands a recurring series in, so
    /// a weekly 09:00 Oslo series stays at 09:00 across DST. Authored
    /// fixtures write a zoned event's times as the zone's wall clock;
    /// the loader converts them once (see
    /// [`authored_event_instant`]). Graph, Google and JMAP writes store
    /// the zone named in the write. `None` is a UTC event. Never `"UTC"`
    /// on a timed event (see [`crate::timeutil::stored_zone_name`]).
    ///
    /// On an ALL-DAY event, whose `start` / `end` are date labels at UTC
    /// midnight, it is the zone whose midnights a Graph write framed the
    /// dates in (`"UTC"` kept when the write named UTC), and `None` means
    /// the calendar's zone ([`Calendar::time_zone`]). Only Graph range
    /// reads frame by it; Google frames every all-day date in the calendar
    /// zone, CalDAV in the REPORT's `C:timezone` else the calendar zone,
    /// and JMAP in the query's zone.
    pub time_zone: Option<String>,
    /// The end as written when it was written as a DURATION (JMAP
    /// `duration`, CalDAV `DURATION`, fixture `duration`): every
    /// occurrence ends by it, nominal days added to that occurrence's
    /// wall clock ([`crate::recurrence::Nominal`]), and CalDAV / JMAP
    /// serve it back as written. `None` is an end written as an instant
    /// (Graph, Google, CalDAV `DTEND`, fixture `end`): every occurrence
    /// lasts the exact stored span. `end` is always the first
    /// occurrence's end either way.
    pub duration: Option<crate::recurrence::Nominal>,
    /// The wall clock a write named for a timed start, kept only when it
    /// differs from the stored instant's reading in `time_zone` (the
    /// write landed in a DST gap and resolved past it). It is the series
    /// anchor: later occurrences repeat THIS clock (an Oslo 02:30 written
    /// on the spring-forward day recurs at 02:30, not 03:30) and nominal
    /// durations count from it. Authored fixtures refuse a gap reading,
    /// so only wire writes set it; any write of the start or zone resets
    /// it.
    pub written_start: Option<jiff::civil::DateTime>,
    /// CalDAV's explicit DTSTART spelling, including a bare clock or UTC TZID.
    pub start_spelling: crate::recurrence::EndpointSpelling,
    /// CalDAV's explicit DTEND spelling, independent of the start zone.
    pub end_spelling: crate::recurrence::EndpointSpelling,
    /// Reminders / alarms. Projected as `VALARM` on CalDAV and JMAP
    /// `alerts`. Empty by default.
    pub reminders: Vec<Reminder>,
    /// Optional verbatim iCalendar body override for the CalDAV read
    /// path. When set, CalDAV `GET` / `REPORT calendar-multiget` /
    /// `REPORT calendar-query` serve this string as the resource's
    /// `text/calendar` / `<C:calendar-data>` instead of projecting the
    /// structured fields through `event_to_ical`. This is how a fixture
    /// authors shapes the canonical single-VEVENT `Event` cannot
    /// represent: a multi-VEVENT resource (master + `RECURRENCE-ID`
    /// override instances + a `STATUS:CANCELLED` instance in one
    /// `.ics`), or a deliberately malformed body that the CalDAV client fetches
    /// successfully but fails to parse (surfacing the resource in
    /// the failed set rather than deleting it). The calendar-query
    /// time-range evaluates a readable body by its own VEVENTs (the
    /// master's occurrences, minus those its `RECURRENCE-ID` overrides
    /// claim, plus each override's own interval); a body that does not
    /// parse, or uses a construct the evaluator does not model, falls
    /// back to the structured fields. Property filters always read the
    /// served body. Graph / JMAP / Google ignore this field and project
    /// structurally. None keeps the structured projection.
    pub raw_ical: Option<String>,
    /// Edited single occurrences of a recurring event, keyed by the slot
    /// each edits (see [`crate::recurrence::EventOverride`] for the
    /// inheritance rules). Graph PATCH / RSVP and Google PATCH of an
    /// instance id write them; every range read and every occurrence
    /// projection applies them. Always empty on a single event; kept
    /// consistent with the series by [`Self::settle_overrides`].
    pub overrides: BTreeMap<crate::recurrence::Stamp, crate::recurrence::EventOverride>,
}

impl Event {
    pub(crate) fn organizer(&self) -> Option<&EventParticipant> {
        self.participants.iter().find(|row| row.owner)
    }

    /// The occurrence `occ` (from [`crate::recurrence::Series::of`] on
    /// this event) as a single event: the master's fields with the slot's
    /// override applied, the effective times, no recurrence. Every
    /// occurrence projection renders this, so a field the override does
    /// not set shows the master's live value.
    pub fn materialize(&self, occ: &crate::recurrence::Occurrence) -> Event {
        let mut e = self.clone();
        e.recurrence_rule = None;
        e.recurrence_exdates.clear();
        e.recurrence_rdates.clear();
        e.overrides.clear();
        e.start = occ.start;
        e.end = occ.end;
        e.duration = None;
        e.written_start =
            occ.civil.first().copied().filter(|civil| {
                occ.start == occ.slot && !e.is_all_day && *civil != e.local(e.start)
            });
        let Some(ov) = self.overrides.get(&occ.stamp()) else {
            return e;
        };
        if let Some(end) = &ov.end {
            e.end_spelling = match end {
                crate::recurrence::OverrideEnd::Instant(_, spelling) => spelling.clone(),
                crate::recurrence::OverrideEnd::Duration(_) => Default::default(),
            };
        }
        if ov.start.is_some() {
            e.start_spelling.clone_from(&ov.start_spelling);
            e.written_start = ov
                .written_start
                .filter(|w| !e.is_all_day && *w != e.local(e.start));
        }
        if let Some(availability) = ov.availability {
            e.availability = Some(availability);
        }
        if let Some(status) = ov.status {
            e.status = Some(status);
        }
        if let Some(s) = &ov.subject {
            e.subject = s.clone();
        }
        if let Some(b) = &ov.body_text {
            e.body_text = b.clone();
            e.body_preview = b.as_ref().map(|t| t.chars().take(255).collect());
        }
        if let Some(l) = &ov.location {
            e.location = l.clone();
        }
        if let Some(a) = &ov.participants {
            e.participants = a.clone();
        }
        for att in &mut e.participants {
            if let Some(s) = ov.statuses.get(&att.address.key()) {
                att.status = *s;
            }
        }
        if let Some(r) = &ov.reminders {
            e.reminders = r.clone();
        }
        e
    }

    /// Bring the per-slot state back in line with the series after a
    /// write (`before` is the record the write started from): drop every
    /// override whose slot the series no longer generates (or now
    /// excludes, or that edits nothing), drop every exclusion of a slot
    /// `before` generated and the series no longer does (so it cannot
    /// revive when a later edit brings the slot back), drop each
    /// participant status whose address left the slot's effective list,
    /// and refuse the write when a surviving edited occurrence would end
    /// before it starts.
    pub fn settle_overrides(&mut self, before: &Event) -> Result<(), String> {
        self.settle_overrides_with_span_policy(before, false)
    }

    /// Graph and Google Calendar can allow reversed spans on both
    /// instance and master writes. All other override checks still apply.
    pub(crate) fn settle_overrides_with_span_policy(
        &mut self,
        before: &Event,
        allow_reversed: bool,
    ) -> Result<(), String> {
        self.recurrence_rdates.sort_unstable();
        self.recurrence_rdates.dedup();
        // An event that does not recur is its DTSTART alone: it keeps no
        // exclusion (none could hide its one occurrence) and no edit. So
        // removing a series' last rule and inclusion brings DTSTART back.
        if !self.recurs() {
            self.overrides.clear();
            self.recurrence_exdates.clear();
            return Ok(());
        }
        if before.recurs() {
            let old = crate::recurrence::Series::of(before).slots_only();
            let new = crate::recurrence::Series::of(self).slots_only();
            let kept: Vec<Timestamp> = self
                .recurrence_exdates
                .iter()
                .copied()
                .filter(|ex| {
                    before.is_all_day != self.is_all_day
                        || new.slot_at(&new.stamp_at(*ex)).is_some()
                        || old.slot_at(&old.stamp_at(*ex)).is_none()
                })
                .collect();
            self.recurrence_exdates = kept;
        }
        let keys: Vec<crate::recurrence::Stamp> = self.overrides.keys().copied().collect();
        for stamp in keys {
            let live = crate::recurrence::Series::of(self)
                .slots_only()
                .occurrence_at(&stamp)
                .is_some_and(|o| !o.excluded);
            if !live {
                self.overrides.remove(&stamp);
                continue;
            }
            let master = self.participants.clone();
            if let Some(ov) = self.overrides.get_mut(&stamp) {
                let list = ov.participants.as_ref().unwrap_or(&master);
                let present: BTreeSet<String> = list.iter().map(|a| a.address.key()).collect();
                ov.statuses.retain(|k, _| present.contains(k));
                if ov.is_empty() {
                    self.overrides.remove(&stamp);
                }
            }
        }
        let series = crate::recurrence::Series::of(self);
        let floating = |s: &crate::recurrence::EndpointSpelling| {
            *s == crate::recurrence::EndpointSpelling::Floating
        };
        for (stamp, edit) in &self.overrides {
            // An edited occurrence whose two ends differ in kind (a
            // floating end on a zoned start, either way round, or one
            // inherited from a mixed master) has no frame-free order:
            // its order is the range reader's, which clamps.
            let start_floating = if edit.start.is_some() {
                floating(&edit.start_spelling)
            } else {
                self.start_is_floating()
            };
            let end_floating = match &edit.end {
                Some(crate::recurrence::OverrideEnd::Instant(_, s)) => floating(s),
                Some(crate::recurrence::OverrideEnd::Duration(_)) => start_floating,
                None if self.duration.is_some() => start_floating,
                None => self.end_is_floating(),
            };
            if start_floating != end_floating {
                continue;
            }
            if let Some(slot) = series.slot_at(stamp) {
                let (start, end) = series.override_interval(&slot, edit);
                let end = end.ok_or("an edited occurrence ends out of range")?;
                if end < start && !allow_reversed {
                    return Err("an edited occurrence would end before it starts".into());
                }
            }
        }
        Ok(())
    }
    /// Whether this event is a series: a rule, or an RDATE inclusion
    /// ([`crate::recurrence::Series::recurs`]). Every "is this a series"
    /// decision asks this, never the rule alone.
    pub fn recurs(&self) -> bool {
        self.recurrence_rule.is_some() || !self.recurrence_rdates.is_empty()
    }

    /// Whether the timed start is a floating civil label (its digits
    /// held in `start` as UTC, no instant of its own; see
    /// [`crate::recurrence::Series::in_frame`]).
    pub fn start_is_floating(&self) -> bool {
        !self.is_all_day && self.start_spelling == crate::recurrence::EndpointSpelling::Floating
    }

    /// Whether the timed end is a floating label: written so, or
    /// inherited from a floating start. A DURATION end has no kind of
    /// its own (it counts from the start).
    pub fn end_is_floating(&self) -> bool {
        use crate::recurrence::EndpointSpelling::{Floating, Inherited};
        !self.is_all_day
            && self.duration.is_none()
            && match self.end_spelling {
                Floating => true,
                Inherited => self.start_is_floating(),
                _ => false,
            }
    }

    /// Whether the two endpoints differ in kind (one floating, one with
    /// an instant): its interval depends on the frame and can invert.
    pub fn mixed_endpoints(&self) -> bool {
        self.duration.is_none() && self.start_is_floating() != self.end_is_floating()
    }

    /// The resolved zone a timed event's wall clock renders in; `None`
    /// for a UTC or all-day event.
    pub fn zone(&self) -> Option<jiff::tz::TimeZone> {
        (!self.is_all_day)
            .then_some(self.time_zone.as_deref())
            .flatten()
            .and_then(|z| crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana))
    }

    /// The date labels this TIMED event becomes when a write flips it to
    /// all-day: its local start date, and the exclusive day after its
    /// local end (the end date itself when the end falls on local
    /// midnight), at least one day past the start - both at UTC midnight,
    /// the all-day storage form.
    pub fn all_day_labels(&self) -> (Timestamp, Timestamp) {
        let start = self.local(self.start);
        let end = self.local(self.end);
        let start_date = start.date();
        let mut end_date = end.date();
        if end.time() != jiff::civil::Time::midnight() {
            end_date = end_date.tomorrow().unwrap_or(end_date);
        }
        if end_date <= start_date {
            end_date = start_date.tomorrow().unwrap_or(start_date);
        }
        let label = |d| crate::timeutil::utc_midnight(d).unwrap_or(self.start);
        (label(start_date), label(end_date))
    }

    /// The wall clock this event's zone shows at `ts` (UTC digits for a
    /// UTC or all-day event).
    pub fn local(&self, ts: Timestamp) -> jiff::civil::DateTime {
        match self.zone() {
            Some(tz) => crate::timeutil::instant_to_local(ts, &tz),
            None => crate::timeutil::civil_utc(ts),
        }
    }

    /// The start's wall clock as written: [`Self::written_start`] when
    /// the write landed in a gap, else the zone's reading of `start`. The
    /// recurrence anchor and the clock every start projection shows.
    pub fn anchor_civil(&self) -> jiff::civil::DateTime {
        self.written_start
            .filter(|_| !self.is_all_day)
            .unwrap_or_else(|| self.local(self.start))
    }

    /// Store a written start: the instant, and the written clock only
    /// when it reads back differently (see [`Self::written_start`]).
    pub fn set_written_start(&mut self, at: Timestamp, written: Option<jiff::civil::DateTime>) {
        self.start = at;
        self.start_spelling = Default::default();
        self.written_start = written.filter(|w| !self.is_all_day && *w != self.local(at));
    }

    /// Re-derive `end` from a stored DURATION after the start, zone or
    /// all-day kind moved; an end written as an instant stays put.
    /// `None` when the duration reaches out of range.
    pub fn recompute_end(&mut self) -> Option<()> {
        if let Some(d) = self.duration {
            let tz = self.zone();
            self.end = d.end_from(self.start, self.anchor_civil(), tz.as_ref())?;
        }
        Some(())
    }

    /// [`crate::recurrence::check_series`] on this record's schedule: the
    /// one series check every write runs on the merged record.
    pub fn check_series(&self) -> Result<(), String> {
        crate::recurrence::check_series(&crate::recurrence::Series::of(self))
    }

    /// The checks an authored event passes (fixture load and change-script
    /// `event_create` / `event_update`, the latter on the patched record;
    /// wire writes refuse the same shapes through their own protocol
    /// errors): an id outside the
    /// reserved instance namespace, a rule the expander models
    /// ([`crate::recurrence::check_written_rule`]), a series on whole
    /// seconds ([`crate::recurrence::check_series`]), an end not before
    /// the start, and an all-day event on midnight labels spanning whole
    /// days.
    pub fn check_stored(&self) -> Result<(), String> {
        if crate::recurrence::is_reserved_instance_id(&self.id) {
            return Err(format!(
                "event id {:?} has the reserved instance-id shape {{id}}_YYYYMMDD[THHMMSSZ]",
                self.id
            ));
        }
        if let Some(rule) = &self.recurrence_rule {
            use crate::recurrence::StartKind;
            // A timed series may bound itself by a UTC or a floating
            // (local) UNTIL, the latter read in its zone (JMAP writes
            // one); an all-day series by a DATE.
            let kind = if self.is_all_day {
                StartKind::Date
            } else {
                match crate::recurrence::ParsedRule::parse(rule)
                    .until
                    .map(|u| u.kind())
                {
                    Some(StartKind::Floating) => StartKind::Floating,
                    _ => StartKind::Utc,
                }
            };
            crate::recurrence::check_written_rule(rule, kind)?;
        }
        self.check_series()?;
        if !self.recurs() && !self.recurrence_exdates.is_empty() {
            return Err("an exclusion needs a recurring series (a rule or an inclusion)".into());
        }
        // A mixed floating / zoned pair has no frame-free order (a CalDAV client
        // writes it unchecked); two labels or two instants compare as
        // stored.
        if !self.mixed_endpoints() && self.end < self.start {
            return Err("the event ends before it starts".into());
        }
        if self.is_all_day {
            let label =
                |t: Timestamp| t.as_second().rem_euclid(86_400) == 0 && t.subsec_nanosecond() == 0;
            if !label(self.start) || !label(self.end) || self.end == self.start {
                return Err("an all-day event spans whole days from a date label".into());
            }
        }
        Ok(())
    }
}

/// Convert an AUTHORED event time to the instant `Event::start` /
/// `end` store. Fixtures (TOML, Lua, change-script `event_create` and
/// `event_update`) write a zoned timed event's time as the zone's wall
/// clock, spelled through the usual offset-bearing timestamp syntax: the
/// UTC clock digits of the parsed value ARE the wall clock (so
/// `"2026-06-02T09:00:00Z"` with `time_zone = "Europe/Oslo"` is 09:00 in
/// Oslo, 07:00Z). A reading inside a DST gap is refused
/// ([`crate::timeutil::authored_local_to_instant`]). UTC and all-day
/// events pass through unchanged.
pub(crate) fn authored_event_instant(
    ts: Timestamp,
    time_zone: Option<&str>,
    is_all_day: bool,
) -> Result<Timestamp, String> {
    let Some(z) = time_zone.filter(|_| !is_all_day) else {
        return Ok(ts);
    };
    let tz = crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana)
        .ok_or_else(|| format!("time_zone {z:?} is not a known IANA time zone id"))?;
    crate::timeutil::authored_local_to_instant(crate::timeutil::civil_utc(ts), &tz)
}

/// Validate and normalise an authored `time_zone`: a known IANA id, with
/// UTC spellings collapsing to `None` (see `Event::time_zone`).
fn authored_zone(time_zone: Option<String>) -> Result<Option<String>, String> {
    let Some(z) = time_zone else { return Ok(None) };
    let tz = crate::timeutil::resolve_zone(&z, crate::timeutil::ZoneIds::Iana)
        .ok_or_else(|| format!("time_zone {z:?} is not a known IANA time zone id"))?;
    Ok(crate::timeutil::stored_zone_name(&tz).map(|_| z))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactFolder {
    pub id: String,
    /// Account this folder belongs to. See `Mailbox::account_id`.
    pub account_id: String,
    pub display_name: String,
    /// Optional parent for nested folders. Graph supports nesting via
    /// `/v1.0/me/contactFolders/{id}/childFolders`.
    pub parent_folder_id: Option<String>,
    /// At most one folder per account can be marked as the default Contacts folder.
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub id: String,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
    /// Account this contact belongs to. Derived from the parent
    /// folder's account at load time.
    pub account_id: String,
    pub folder_id: String,
    pub display_name: Option<String>,
    /// People-authored parts that the display name alone cannot recover.
    pub name_parts: Option<ContactNameParts>,
    pub emails: Vec<ContactEmail>,
    /// Phone numbers. Threaded through every provider projection
    /// (JMAP JSContact `phones`, Graph `homePhones` /
    /// `businessPhones` / `mobilePhone`, People `phoneNumbers`,
    /// CardDAV `TEL`) so the enriched contact columns populate
    /// rather than stay NULL.
    pub phones: Vec<ContactPhone>,
    /// Organizations, in order (People `organizations`, JSContact
    /// `organizations` + `titles`, vCard `ORG` / `TITLE`). Graph has one
    /// slot (`companyName` / `jobTitle` / `department`), the first.
    pub organizations: Vec<ContactOrganization>,
    /// Postal addresses, in order (People `addresses`, JSContact
    /// `addresses`, vCard `ADR`, Graph `homeAddress` /
    /// `businessAddress` / `otherAddress` by label).
    pub addresses: Vec<ContactAddress>,
    /// Freeform notes (Graph `personalNotes`, People `biographies`,
    /// JSContact `notes`, vCard `NOTE`).
    pub notes: Option<String>,
    /// The contact's picture (People `photos`, JSContact `media`, vCard
    /// `PHOTO`, Graph `contacts/{id}/photo/$value`).
    pub photo: Option<ContactPhoto>,
    /// Google People `contactGroups/*` resource names this contact
    /// is a member of. Projected into a Person's `memberships` so a
    /// group-scoped `contacts_list` filters correctly; empty for
    /// non-Google fixtures.
    pub groups: Vec<String>,
    /// CardDAV affordance: when true the CardDAV mock serves a
    /// deliberately unparseable vCard body for this resource, so
    /// the CardDAV client fetches it, fails to tokenize it, and records
    /// its id as failed rather than treating the absence
    /// as a deletion. Ignored by every non-CardDAV projection.
    pub malformed_vcard: bool,
    /// What the last CardDAV `PUT` carried that the model has no slot
    /// for. CardDAV-only: every other writer carries it untouched and
    /// the next `PUT` replaces it whole.
    pub vcard: VCardResidue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactNameParts {
    pub given: Option<String>,
    pub family: Option<String>,
}

impl ContactNameParts {
    pub(crate) fn display_name(&self) -> String {
        let given = self.given.as_deref().unwrap_or_default();
        let family = self.family.as_deref().unwrap_or_default();
        format!("{given} {family}").trim().to_owned()
    }

    /// The People projection for a contact authored with a display name alone.
    pub(crate) fn from_display_name(display: &str) -> Self {
        let mut words: Vec<_> = display.split_whitespace().collect();
        let family = if words.len() > 1 {
            words.pop().map(str::to_owned)
        } else {
            None
        };
        let given = (!words.is_empty()).then(|| words.join(" "));
        Self { given, family }
    }
}

/// The CardDAV-only remainder of a written vCard. A CardDAV server
/// stores the card it is handed; the mock instead serves its own
/// canonical interpretation (so every protocol reads the same contact)
/// and keeps here what that interpretation cannot hold, re-emitting it
/// on every read. See `docs/protocols/carddav.md`
/// "Properties the model has no slot for".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VCardResidue {
    /// Unmodelled content lines (`BDAY`, `URL`, `X-...`), in card order.
    pub lines: Vec<VCardLine>,
    /// A structured `N` the canonical one (the display name in the
    /// family slot) would lose, bound to the display name it arrived
    /// with: emitted in place of the derived `N` only while the contact
    /// still carries that name, so a rename through any protocol
    /// retires it.
    pub name: Option<VCardName>,
}

/// One unfolded, unmodelled content line. Groups are stored by their
/// zero-based order of first appearance, so a read that renames them
/// can be written back unchanged. The text after the group is verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VCardLine {
    pub group: Option<usize>,
    pub text: String,
}

/// A stored structured name: the raw `N` value and the display name it
/// belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VCardName {
    pub display_name: String,
    pub value: String,
}

/// A contact email address. `name` is the per-address display name
/// (Graph `emailAddress.name`); `label` the address's type label
/// (People `type`, JSContact `contexts` / `label`, vCard `TYPE`), which
/// Graph cannot carry. `primary` is the contact's explicit preferred
/// address (People `sourcePrimary`, JSContact `pref: 1`, vCard
/// `TYPE=PREF`); at most one entry of a list holds it
/// ([`Contact::check_preferences`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ContactEmail {
    pub address: String,
    pub name: Option<String>,
    pub label: Option<String>,
    pub primary: bool,
}

/// A contact phone number plus an optional wire kind
/// (`mobile` / `home` / `work` / ...). The kind maps per protocol:
/// Graph splits by kind into `homePhones` / `businessPhones` /
/// `mobilePhone`; People / vCard / JSContact carry it as a type
/// label. `primary` as on [`ContactEmail`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ContactPhone {
    pub number: String,
    pub kind: Option<String>,
    pub primary: bool,
}

/// One organization of a contact. `department` is People
/// `organizations[].department`, Graph `department` and the vCard `ORG`
/// unit component; JSContact has no slot for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ContactOrganization {
    pub name: Option<String>,
    pub title: Option<String>,
    pub department: Option<String>,
}

/// One postal address of a contact. `street` holds every street line,
/// newline-joined (People `streetAddress`). `formatted` is the
/// display text a writer supplied (People `formattedValue`, JSContact
/// `full`); vCard and Graph carry none, so their writers keep it only
/// while the structured parts are unchanged. A post-office box or
/// extended-address component has no slot and is refused on write.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ContactAddress {
    pub label: Option<String>,
    pub formatted: Option<String>,
    pub street: Option<String>,
    pub locality: Option<String>,
    pub region: Option<String>,
    pub postal_code: Option<String>,
    pub country: Option<String>,
    pub primary: bool,
}

impl ContactAddress {
    /// No structured component, only (at most) formatted text.
    pub fn is_formatted_only(&self) -> bool {
        self.street.is_none()
            && self.locality.is_none()
            && self.region.is_none()
            && self.postal_code.is_none()
            && self.country.is_none()
    }

    /// The structured components, the identity a vCard / Graph writer
    /// can see.
    pub fn structure(&self) -> [Option<&str>; 5] {
        [
            self.street.as_deref(),
            self.locality.as_deref(),
            self.region.as_deref(),
            self.postal_code.as_deref(),
            self.country.as_deref(),
        ]
    }
}

/// A contact picture: inline bytes (People `updateContactPhoto`,
/// vCard `PHOTO;ENCODING=b`, a base64 `data:` URI) or a URI the
/// picture lives at (vCard `PHOTO;VALUE=uri`, JSContact `media.uri`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactPhoto {
    Inline(InlineContactPhoto),
    Uri(String),
}

/// Inline bytes paired with a validated, lowercase media type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineContactPhoto {
    data: Vec<u8>,
    media_type: String,
}

impl InlineContactPhoto {
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn media_type(&self) -> &str {
        &self.media_type
    }
}

impl ContactPhoto {
    /// A parameter-free type/subtype fits the shared model and can be
    /// served both in Graph's Content-Type and in a base64 data URI.
    pub fn inline(data: Vec<u8>, media_type: &str) -> Result<Self, String> {
        // HTTP Content-Type uses a token for each side of the slash.
        let token = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&b))
        };
        if !media_type
            .split_once('/')
            .is_some_and(|(kind, subtype)| token(kind) && token(subtype))
        {
            return Err(format!(
                "photo media type {media_type:?} must be a type/subtype token"
            ));
        }
        if data.is_empty() {
            return Err("inline photo carries no bytes".into());
        }
        Ok(Self::Inline(InlineContactPhoto {
            data,
            media_type: media_type.to_ascii_lowercase(),
        }))
    }

    /// The URI form every reader that wants a URL serves: the URI, or
    /// the inline bytes as a base64 `data:` URI (deterministic, and no
    /// route is needed to serve it).
    pub fn uri(&self) -> String {
        match self {
            Self::Uri(u) => u.clone(),
            Self::Inline(photo) => {
                // These token characters carry URI syntax or need escaping.
                const ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
                    .add(b'#')
                    .add(b'%')
                    .add(b'^')
                    .add(b'`')
                    .add(b'|');
                let media_type = percent_encoding::utf8_percent_encode(photo.media_type(), ESCAPE);
                format!(
                    "data:{media_type};base64,{}",
                    crate::b64::encode(photo.data())
                )
            }
        }
    }

    /// A base64 `data:` URI is read as inline bytes with an optional
    /// type/subtype and no media-type parameters. Other URIs are opaque.
    pub fn from_uri(uri: &str) -> Result<Self, String> {
        let Some((scheme, rest)) = uri.split_once(':') else {
            return Ok(Self::Uri(uri.to_string()));
        };
        if !scheme.eq_ignore_ascii_case("data") {
            return Ok(Self::Uri(uri.to_string()));
        }
        let Some((meta, payload)) = rest.split_once(',') else {
            return Err("photo data: URI has no ',' separator".into());
        };
        let Some((media_type, encoding)) = meta.rsplit_once(';') else {
            return Ok(Self::Uri(uri.to_string()));
        };
        if !encoding.eq_ignore_ascii_case("base64") {
            return Ok(Self::Uri(uri.to_string()));
        }
        let data = crate::b64::decode(payload)
            .ok_or_else(|| "photo data: URI is not valid base64".to_string())?;
        let media_type = percent_encoding::percent_decode_str(media_type)
            .decode_utf8()
            .map_err(|_| "photo data: URI media type is not UTF-8".to_string())?;
        let media_type = if media_type.is_empty() {
            "application/octet-stream"
        } else {
            &media_type
        };
        Self::inline(data, media_type)
    }

    /// Classify uploaded image bytes by their signature: the mock's
    /// format rule for a photo upload that names no media type (People
    /// `photoBytes`). Anything not a JPEG, PNG, GIF or WebP is refused.
    pub fn sniff(data: &[u8]) -> Option<&'static str> {
        if data.starts_with(&[0xff, 0xd8, 0xff]) {
            Some("image/jpeg")
        } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some("image/png")
        } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
            Some("image/gif")
        } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
            Some("image/webp")
        } else {
            None
        }
    }
}

impl Contact {
    /// A different display ends ownership of the saved parts. Parts that
    /// reproduce the display-only projection need no storage or revision.
    pub(crate) fn normalize_name_parts(&mut self) {
        if let Some(parts) = &self.name_parts {
            let display = parts.display_name();
            if self.display_name.as_deref() != Some(display.as_str())
                || ContactNameParts::from_display_name(&display) == *parts
            {
                self.name_parts = None;
            }
        }
    }

    /// A supplied revision can set or explicitly clear the instant. An
    /// omitted or echoed revision becomes unknown when card data changes.
    /// Creation metadata and address-book placement are independent of
    /// the revision of the card data.
    pub(crate) fn settle_revision(&mut self, before: &Self, supplied: Option<Option<Timestamp>>) {
        self.normalize_name_parts();
        let revision = supplied.unwrap_or(before.updated_at);
        self.updated_at = if revision == before.updated_at && !self.same_card_data(before) {
            None
        } else {
            revision
        };
    }

    fn same_card_data(&self, other: &Self) -> bool {
        self.display_name == other.display_name
            && self.name_parts == other.name_parts
            && self.emails == other.emails
            && self.phones == other.phones
            && self.organizations == other.organizations
            && self.addresses == other.addresses
            && self.notes == other.notes
            && self.photo == other.photo
            && self.groups == other.groups
            && self.vcard == other.vcard
    }

    pub(crate) fn set_photo_without_revision(&mut self, photo: Option<ContactPhoto>) {
        if self.photo != photo {
            self.photo = photo;
            self.updated_at = None;
        }
    }

    /// The preference invariant every loader and writer holds a contact
    /// to: at most one primary email, one primary phone and one primary
    /// address. People always marks exactly one entry of a non-empty
    /// list primary on read, which needs a single stored preference to
    /// project from.
    pub fn check_preferences(&self) -> Result<(), String> {
        check_single_primary("emails", self.emails.iter().map(|e| e.primary))?;
        check_single_primary("phones", self.phones.iter().map(|p| p.primary))?;
        check_single_primary("addresses", self.addresses.iter().map(|a| a.primary))
    }
}

/// At most one `true` in a list's primary flags.
pub fn check_single_primary(field: &str, flags: impl Iterator<Item = bool>) -> Result<(), String> {
    if flags.filter(|p| *p).count() > 1 {
        return Err(format!("{field}: more than one entry is marked primary"));
    }
    Ok(())
}

/// The index a reader that must name exactly one preferred entry (People
/// `metadata.primary`) marks: the stored primary, else the first entry.
pub fn effective_primary(flags: impl Iterator<Item = bool>) -> Option<usize> {
    let flags: Vec<bool> = flags.collect();
    if flags.is_empty() {
        return None;
    }
    Some(flags.iter().position(|p| *p).unwrap_or(0))
}

/// The carry rule a protocol writer uses for the parts of a list its
/// wire cannot express. Each `incoming` entry is matched to the stored
/// entry with the same identity (`key`), one-to-one in order, and
/// `carry` copies the hidden parts across. A changed identity is a
/// removal plus an addition: nothing carries to it. When the stored
/// list holds an identity more than once with differing hidden parts,
/// which entry an incoming one continues is ambiguous, and the write is
/// refused rather than guessed.
pub fn carry_hidden<T, K: PartialEq>(
    stored: &[T],
    incoming: &mut [T],
    key: impl Fn(&T) -> K,
    hidden_eq: impl Fn(&T, &T) -> bool,
    carry: impl Fn(&T, &mut T),
    field: &str,
) -> Result<(), String> {
    let mut used = vec![false; stored.len()];
    for item in incoming.iter_mut() {
        let k = key(item);
        let candidates: Vec<usize> = (0..stored.len())
            .filter(|&i| key(&stored[i]) == k)
            .collect();
        if candidates.len() > 1
            && candidates
                .iter()
                .any(|&i| !hidden_eq(&stored[i], &stored[candidates[0]]))
        {
            return Err(format!(
                "{field}: the stored list holds this entry more than once with different values this protocol cannot see, so the write is ambiguous"
            ));
        }
        if let Some(&i) = candidates.iter().find(|&&i| !used[i]) {
            used[i] = true;
            carry(&stored[i], item);
        }
    }
    Ok(())
}

/// A Google People contact group (`contactGroups/{id}`). Surfaced by
/// `GET /v1/contactGroups`, which the Google client's address-book
/// listing fetches unconditionally - so it must exist (empty-but-200 is fine)
/// or the whole Google contact pull fails at step 1. Cross-account:
/// scoped to the owning account like every other resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactGroup {
    /// Resource name, e.g. `contactGroups/friends`.
    pub id: String,
    pub account_id: String,
    pub name: String,
}

/// A Google People `otherContacts` entry: an auto-collected address
/// harvested from mail traffic, surfaced by the Google client as a
/// synthetic `OtherAutoCollected`-corpus address book. Served by
/// `GET /v1/otherContacts` (read-mask limited to names / emails /
/// phones / metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherContact {
    /// People resource name, e.g. `otherContacts/c1`.
    pub id: String,
    pub account_id: String,
    pub display_name: Option<String>,
    pub emails: Vec<ContactEmail>,
    pub phones: Vec<ContactPhone>,
}

/// An organization's directory person, distinct from personal contacts.
/// People directory endpoints and the CardDAV gateway project the rows
/// scoped to their account. [`Fixture::directory_permitted`] gates access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryPerson {
    /// People resource name, e.g. `people/dir-1`.
    pub id: String,
    pub account_id: String,
    pub display_name: Option<String>,
    pub emails: Vec<ContactEmail>,
    pub phones: Vec<ContactPhone>,
    pub organizations: Vec<ContactOrganization>,
}

/// One entry of [`Fixture::directory_people`]: a directory person, or
/// an account's explicit `[[account]] directory = true | false`
/// declaration. The two share one list so the directory is one
/// collection; read it through [`Fixture::directory_people_for`] and
/// [`Fixture::directory_permitted`], never directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryEntry {
    Person(DirectoryPerson),
    Access { account_id: String, permitted: bool },
}

/// Outlook master category. Real Graph stores these flat on the
/// account; the mock mirrors that shape. `color` is a Graph preset
/// string ("preset0".."preset24" or "none"); the mock does not
/// validate the enum (real Graph accepts unknown presets too and
/// renders them as the default colour).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Category {
    pub id: String,
    /// Account this category belongs to. See `Mailbox::account_id`.
    pub account_id: String,
    pub display_name: String,
    pub color: Option<String>,
}

/// A sending identity, authored as a `[[send_as]]` row. The one
/// canonical record both Gmail `settings/sendAs` and JMAP `Identity`
/// project (real Gmail and real JMAP servers both model "an address
/// this account may send as"). Every account holds an implicit primary
/// row for its own address (`Account::name`) unless one is authored;
/// see `docs/fixture-format.md`. Real Gmail tracks many more
/// fields (`smtpMsa`, `verificationStatus`, etc.); the mock carries the
/// subset ratatoskr's sync code reads or writes. A change to a
/// JMAP-visible field (name, reply-to, either signature) from either
/// protocol goes through `Fixture::mutate` with `identity_updated`, so
/// the account state advances and `Identity/changes` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendAs {
    /// JMAP `Identity` id. Authored, or derived from account and
    /// address; unique across the fixture.
    pub id: String,
    /// Account this identity belongs to.
    pub account_id: String,
    /// `sendAsEmail` in the wire shape; the primary key per account
    /// (Gmail addresses a row by it in the URL path).
    pub send_as_email: String,
    pub display_name: Option<String>,
    /// JMAP `replyTo`. Gmail's `replyToAddress` is the first entry's
    /// email.
    pub reply_to: Vec<Address>,
    /// HTML signature blob (Gmail `signature`, JMAP `htmlSignature`).
    /// Real Gmail accepts inline HTML; we pass it through unchanged.
    pub signature: Option<String>,
    /// Plain-text signature (JMAP `textSignature`). Gmail has no slot.
    pub text_signature: Option<String>,
    pub is_primary: bool,
    pub is_default: bool,
    /// Real Gmail's `treatAsAlias` flag. Defaults to true for
    /// fixture-authored entries so the wire shape mirrors how real
    /// accounts present their primary identity.
    pub treat_as_alias: bool,
}

/// Microsoft Graph group. Distinct from the account-scoped
/// resources above: a group is a directory object whose `members`
/// list points at one or more declared accounts. The Graph
/// `Group` resource carries a lot of fields the mock doesn't model
/// (groupTypes, classifications, ...); the projection emits a
/// minimal `{ id, displayName, description, mail, mailEnabled,
/// securityEnabled, members[] }` shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub mail: Option<String>,
    pub mail_enabled: bool,
    pub security_enabled: bool,
    pub group_types: Vec<String>,
    /// Account ids that belong to the group. Validated at load
    /// time against the declared `[[account]]` set.
    pub members: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub name: String,
    /// Whether this is the authenticating user's own account
    /// (`true`, the common case) or a foreign / shared mailbox the
    /// user merely has access to (`false`). Projected onto the JMAP
    /// session's per-account `isPersonal` flag, which is how a
    /// client tells its own store apart from a shared one. A fixture
    /// staging a shared-mailbox scenario declares the shared account
    /// with `is_personal = false`.
    pub is_personal: bool,
    /// The account requests fall back to when they name none. Exactly
    /// one declared account is the primary; a lone account is flagged
    /// primary automatically by the loader.
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub id: String,
    /// Account this mailbox belongs to. Defaults to the primary
    /// account when the fixture omits the field.
    pub account_id: String,
    pub name: String,
    pub role: Option<Role>,
    pub parent_id: Option<String>,
    pub sort_order: Option<i64>,
    pub is_subscribed: bool,
}

impl Mailbox {
    /// RFC 8621 section 2 restricts sortOrder to 0 <= n < 2^31.
    pub(crate) const MAX_SORT_ORDER: i64 = i32::MAX as i64;
}

/// RFC 4314 rights an account holds on a mailbox it owns. The full
/// standard set: lookup, read, seen, write, insert, post, keep,
/// delete-mailbox, delete-message, expunge, administer.
pub const OWNER_RIGHTS: &str = "lrswipkxtea";

/// Default rights a shared-folder grant confers when a fixture
/// `[[acl]]` entry omits `rights`: lookup + read only (a read-only
/// shared folder).
pub const DEFAULT_SHARED_RIGHTS: &str = "lr";

/// One RFC 4314 access-control grant on a mailbox. Decoupled from
/// [`Mailbox`] (a top-level `[[acl]]` table) so adding shared-folder
/// coverage to a fixture doesn't churn every `Mailbox` construction
/// site. `mailbox_id` names the owned mailbox being shared;
/// `identifier` is the declared account id granted access; `rights`
/// is the RFC 4314 rights string that account holds on it. The
/// mailbox's owning account always holds [`OWNER_RIGHTS`] implicitly
/// and needs no grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclGrant {
    pub mailbox_id: String,
    pub identifier: String,
    pub rights: String,
}

/// Default Exchange folder class for a public folder: a mail folder.
/// A fixture staging a non-mail public folder (calendar, contacts,
/// tasks) sets `folder_class` explicitly (`IPF.Appointment`,
/// `IPF.Contact`, `IPF.Task`, ...) so a consumer can prove it keeps
/// non-mail folders out of its mail path.
pub const DEFAULT_FOLDER_CLASS: &str = "IPF.Note";

/// EWS `EffectiveRights` on a public folder - the per-folder rights
/// projection a client reads to decide whether it may write. Defaults
/// to read-only (`read` alone), which is what an org-wide public
/// folder grants an ordinary user; a fixture stages a writable folder
/// by turning on the create / modify / delete bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveRights {
    pub create_associated: bool,
    pub create_contents: bool,
    pub create_hierarchy: bool,
    pub delete: bool,
    pub modify: bool,
    pub read: bool,
    pub view_private_items: bool,
}

impl Default for EffectiveRights {
    fn default() -> Self {
        Self {
            create_associated: false,
            create_contents: false,
            create_hierarchy: false,
            delete: false,
            modify: false,
            read: true,
            view_private_items: false,
        }
    }
}

/// A public-folder node in the org-wide EWS public-folder tree. Unlike
/// [`Mailbox`], public folders are not account-scoped: they hang off a
/// synthetic `publicfoldersroot` and are visible to every EWS caller.
/// `parent_id` is `None` for a top-level folder (child of the root).
/// Served by the EWS `FindFolder` / `FindItem` surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicFolder {
    pub id: String,
    pub display_name: String,
    pub parent_id: Option<String>,
    /// Exchange folder class (`IPF.Note` for mail, `IPF.Appointment`
    /// for a calendar, ...). Defaults to [`DEFAULT_FOLDER_CLASS`].
    pub folder_class: String,
    /// Rights the calling client holds on this folder. Fixture-driven
    /// so one fixture can stage a read-only and a writable public
    /// folder side by side.
    pub effective_rights: EffectiveRights,
    pub(crate) pim_items: Vec<public_pim::PublicPim>,
}

/// One item (message) inside a [`PublicFolder`]. A deliberately small
/// projection of the message shape EWS `FindItem` / `GetItem` need:
/// subject, sender, recipients, body, attachments, polling metadata, and
/// the three fields the EWS write surface edits (read state, flag,
/// categories). Its EWS `ChangeKey` is derived from `id` + `revision`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicItem {
    pub id: String,
    pub folder_id: String,
    pub subject: String,
    pub from: Address,
    pub to: Vec<Address>,
    pub body_text: String,
    /// HTML body. When present, `GetItem` serves it as
    /// `BodyType="HTML"` in preference to `body_text` (real Exchange
    /// stores one best body per item and the client asks for the
    /// richest one it can render).
    pub body_html: Option<String>,
    /// Attachments on the item. Metadata rides the `GetItem`
    /// projection; the bytes come back from `GetAttachment`.
    pub attachments: Vec<Attachment>,
    /// The loader requires a received time or a created time.
    pub received_at: Option<Timestamp>,
    pub created_at: Option<Timestamp>,
    /// Authored EWS PR_INTERNET_ARTICLE_NUMBER (0x0E23).
    pub article_number: Option<i32>,
    /// EWS `IsRead`. One bit shared by every caller: real Exchange can
    /// keep per-user read state on a public folder, which the mock does
    /// not model.
    pub is_read: bool,
    /// EWS `Flag/FlagStatus`: `Flagged` when true, `NotFlagged` when false.
    pub flagged: bool,
    /// EWS `Categories`, in order. Empty means the property is absent.
    pub categories: Vec<String>,
    /// Write counter, not authorable: starts at 0 and advances on every
    /// EWS write that changes the item, so the `ChangeKey` moves on each
    /// effective change and never returns to an earlier value (a content
    /// hash would, after an A to B to A edit).
    pub revision: u64,
    /// A deleted item, or the source side of a move. Kept in
    /// `Fixture::public_items` with its payload dropped so its id stays
    /// reserved (see `Fixture::mint_public_item_id`); every accessor
    /// skips it.
    pub retired: bool,
    /// The whole mailbox message this item carries while it sits in a
    /// public folder, set when an EWS `MoveItem` brought it in from a
    /// mailbox. The projection fields above are filled from it; this
    /// keeps what they cannot hold (Cc, Message-ID, raw MIME, headers)
    /// so a move back to a mailbox is lossless. Never authored.
    pub message: Option<Box<Email>>,
}

/// Prefix of the EWS id handle the mock gives a mailbox message or folder
/// (see `crate::graph::exchange_ids` for the handle formats). An
/// EWS `ItemId` / `FolderId` is resolved against the public tree and the
/// mailbox store alike, so a public id may never take this shape: a later
/// mailbox record would otherwise make an unchanged public id ambiguous.
pub const EWS_HANDLE_PREFIX: &str = "ews.";

fn reserved_ews_handle(kind: &str, id: &str) -> Result<(), String> {
    if id.starts_with(EWS_HANDLE_PREFIX) {
        return Err(format!(
            "{kind} {id:?}: ids starting {EWS_HANDLE_PREFIX:?} are reserved for the EWS handles of mailbox records"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Inbox,
    Archive,
    Drafts,
    Sent,
    Trash,
    Junk,
    Important,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Archive => "archive",
            Self::Drafts => "drafts",
            Self::Sent => "sent",
            Self::Trash => "trash",
            Self::Junk => "junk",
            Self::Important => "important",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "inbox" => Ok(Self::Inbox),
            "archive" => Ok(Self::Archive),
            "drafts" => Ok(Self::Drafts),
            "sent" => Ok(Self::Sent),
            "trash" => Ok(Self::Trash),
            "junk" => Ok(Self::Junk),
            "important" => Ok(Self::Important),
            other => Err(format!("unknown role {other:?}")),
        }
    }
}

/// A Gmail inbox category. Each message can carry at most one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GmailCategory {
    Personal,
    Social,
    Promotions,
    Updates,
    Forums,
}

impl GmailCategory {
    pub(crate) const ALL: [Self; 5] = [
        Self::Personal,
        Self::Social,
        Self::Promotions,
        Self::Updates,
        Self::Forums,
    ];

    pub(crate) fn label_id(self) -> &'static str {
        match self {
            Self::Personal => "CATEGORY_PERSONAL",
            Self::Social => "CATEGORY_SOCIAL",
            Self::Promotions => "CATEGORY_PROMOTIONS",
            Self::Updates => "CATEGORY_UPDATES",
            Self::Forums => "CATEGORY_FORUMS",
        }
    }

    pub(crate) fn from_label_id(id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.label_id() == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Email {
    pub id: String,
    /// Account this email belongs to. See `Mailbox::account_id`.
    pub account_id: String,
    pub thread_id: String,
    pub mailbox_ids: Vec<String>,
    pub keywords: Vec<String>,
    pub gmail_category: Option<GmailCategory>,
    pub received_at: Timestamp,
    pub sent_at: Timestamp,
    pub from: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: Option<String>,
    pub preview: Option<String>,
    pub message_id: Vec<String>,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub has_attachment: bool,
    pub body: Body,
    pub attachments: Vec<Attachment>,
    /// The whole RFC 822 message, verbatim, replacing the one composed
    /// from the canonical headers + `body` + `attachments` wherever a
    /// protocol serves message bytes. Parsed deliveries and `body_path`
    /// also populate the MIME tree. The `body_raw_bytes` fixture override
    /// leaves it opaque. See `docs/fixture-format.md`.
    pub raw_bytes: Option<Vec<u8>>,
    /// Parsed MIME for deliveries and body_path. The opaque fixture
    /// override body_raw_bytes intentionally has no parsed tree.
    pub(crate) raw_mime: Option<std::sync::Arc<crate::mime::Entity>>,
    /// An unchanged JMAP import keeps the account's upload blob id.
    pub(crate) import_blob_id: Option<String>,
    /// Header fields with no canonical slot, as ordered `(name, raw
    /// value)` field instances, rendered verbatim (`name:` then the raw
    /// value, which carries its own leading whitespace and folds) after
    /// the canonical block. Filled by a JMAP `Email/set` create's
    /// `header:*` properties and its `sender`; ignored when
    /// `raw_bytes` is set, whose block is the raw block itself.
    pub extra_headers: Vec<(String, String)>,
    /// The signed-in user's own Exchange reaction on this message
    /// (`"like"`, `"heart"`, ...). Projected on the Graph
    /// `singleValueExtendedProperties` read as the named property
    /// `String {41F28F13-83F4-4114-A584-EEDB5A6B0BFF} Name
    /// OwnerReactionType`. `None` means the property is absent from
    /// the item - which is NOT the same as present-but-empty: a
    /// consumer reconciling reaction state distinguishes "no reaction
    /// stored" from "reaction cleared to the empty string", so the
    /// mock omits the whole property entry rather than emitting an
    /// empty value. See [`Email::reaction_count`] and
    /// `docs/protocols/graph.md`.
    pub reaction_type: Option<String>,
    /// Total number of reactions on the message across all reactors.
    /// Projected as `Integer {41F28F13-83F4-4114-A584-EEDB5A6B0BFF}
    /// Name ReactionsCount`. Independent of [`Email::reaction_type`]:
    /// a message others reacted to but the owner did not carries a
    /// count with no owner type. `None` omits the property.
    pub reaction_count: Option<i64>,
    /// Graph message metadata. Does not affect the rendered MIME.
    pub graph_read_receipt_requested: bool,
    pub graph_importance: GraphImportance,
    /// PidTagLastVerbExecuted, set or cleared through Graph message writes.
    pub(crate) graph_last_verb_executed: Option<i32>,
    /// Opaque recovery pairs supplied on Graph JSON draft create.
    pub(crate) graph_extended_properties: Vec<(String, String)>,
    /// The Graph item id this row answers to when it differs from `id`:
    /// set on the row a Graph content edit put in place of an earlier one
    /// (see [`Fixture::replace_email_content`]), carrying the first row's
    /// id forward. Never authored. See [`Email::graph_id`].
    pub(crate) graph_id: Option<String>,
}

/// Graph's exclusive message importance, independent of MIME content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GraphImportance {
    Low,
    #[default]
    Normal,
    High,
}

impl GraphImportance {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

/// An explicit thread hint must name a non-empty id.
#[derive(Debug)]
pub struct ThreadId(String);

impl ThreadId {
    pub fn new(id: String) -> Result<Self, &'static str> {
        check_thread_id(&id)?;
        Ok(Self(id))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    fn or_email_id(thread: Option<Self>, email_id: &str) -> String {
        thread.map_or_else(|| email_id.to_owned(), |Self(id)| id)
    }
}

impl Email {
    /// The id Microsoft Graph (and the EWS mailbox handle derived from
    /// it) addresses this message by. Exchange edits a draft in place
    /// under one item id, while JMAP (RFC 8621 section 4: only
    /// `keywords` and `mailboxIds` may change) and Gmail (a message id
    /// names fixed content) must see a content edit as a new message. So
    /// a Graph content edit replaces the row with a freshly minted
    /// `id` and keeps the Graph handle here.
    pub fn graph_id(&self) -> &str {
        self.graph_id.as_deref().unwrap_or(&self.id)
    }

    fn graph_placement(&self) -> Placement {
        Placement {
            account_id: self.account_id.clone(),
            containers: self.mailbox_ids.clone(),
        }
    }

    /// Whether `other` carries the same message content: every field
    /// the Graph draft writers (content PATCH, threading write or clear)
    /// can change that JMAP or Gmail serves as fixed under one id - the
    /// header fields, the stored body strings (JMAP serves them as
    /// `blob-<id>-text` / `-html` even where the assembled message
    /// normalizes them), attachments and raw bytes. Flags, mailboxes,
    /// reactions and Graph-only metadata are not content. The list is
    /// for those writers: `thread_id` is absent because they keep it,
    /// which is no licence for a future writer to move it under one id.
    pub fn same_content(&self, other: &Self) -> bool {
        self.sent_at == other.sent_at
            && self.from == other.from
            && self.to == other.to
            && self.cc == other.cc
            && self.bcc == other.bcc
            && self.reply_to == other.reply_to
            && self.subject == other.subject
            && self.preview == other.preview
            && self.message_id == other.message_id
            && self.in_reply_to == other.in_reply_to
            && self.references == other.references
            && self.has_attachment == other.has_attachment
            && self.body == other.body
            && self.attachments == other.attachments
            && self.raw_bytes == other.raw_bytes
            && self.extra_headers == other.extra_headers
    }

    /// Whether JMAP may see this email: not when it carries IMAP
    /// `\Deleted` (RFC 8621 section 4.1.1). Keywords compare
    /// case-insensitively.
    pub fn jmap_visible(&self) -> bool {
        !self
            .keywords
            .iter()
            .any(|k| k.eq_ignore_ascii_case(IMAP_DELETED_KEYWORD))
    }

    /// The one projection of a delivered RFC 822 message into a fixture
    /// `Email`, shared by every raw delivery path (JMAP `Email/import`,
    /// Graph raw-MIME draft create, Gmail `messages.send`,
    /// `POST /test/email`, and the SMTP Sent filing under
    /// `[smtp] file_sent`). The stored message and parsed MIME tree
    /// serve the raw and part-oriented protocol surfaces respectively.
    /// `thread_id` defaults to the id; a server that owns threading can
    /// follow up with [`Fixture::reply_thread`].
    #[allow(clippy::too_many_arguments)]
    pub fn from_raw_rfc822(
        id: String,
        account_id: String,
        thread_id: Option<ThreadId>,
        mailbox_ids: Vec<String>,
        keywords: Vec<String>,
        received_at: Timestamp,
        raw: &[u8],
    ) -> Self {
        let message = mail_parser::MessageParser::default().parse(raw);
        let parsed = message
            .as_ref()
            .map(|message| parse_message_headers(message.root()))
            .unwrap_or_default();
        let (raw_mime, body, attachments) = message.as_ref().map_or_else(
            || (None, Body::text(String::new()), Vec::new()),
            |message| {
                let (tree, body, attachments) = crate::mime::parse_delivery(message, &id);
                (Some(std::sync::Arc::new(tree)), body, attachments)
            },
        );
        Self {
            thread_id: ThreadId::or_email_id(thread_id, &id),
            id,
            account_id,
            mailbox_ids,
            keywords,
            gmail_category: None,
            received_at,
            sent_at: parsed.sent_at.unwrap_or(received_at),
            from: parsed.from,
            to: parsed.to,
            cc: parsed.cc,
            bcc: parsed.bcc,
            reply_to: parsed.reply_to,
            subject: parsed.subject,
            preview: None,
            message_id: parsed.message_id,
            in_reply_to: parsed.in_reply_to,
            references: parsed.references,
            has_attachment: !attachments.is_empty(),
            body,
            attachments,
            raw_bytes: Some(raw.to_vec()),
            raw_mime,
            import_blob_id: None,
            extra_headers: Vec::new(),
            reaction_type: None,
            graph_importance: Default::default(),
            graph_read_receipt_requested: false,
            graph_last_verb_executed: None,
            graph_extended_properties: Vec::new(),
            graph_id: None,
            reaction_count: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Stable opaque blob identifier referenced from the JMAP
    /// `attachments[]` `blobId` field, the Gmail `attachmentId`, and
    /// the Graph `id` of an attachment resource.
    pub blob_id: String,
    pub name: String,
    pub content_type: String,
    /// Defaults to `data.len()` if the fixture omits it. Wire layers
    /// emit this value verbatim - the determinism contract requires
    /// it match what each protocol decodes.
    pub size: i64,
    pub disposition: Disposition,
    /// Content-ID for inline parts (without angle brackets - those
    /// are added per protocol on emit).
    pub cid: Option<String>,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Attachment,
    Inline,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Attachment => "attachment",
            Self::Inline => "inline",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "attachment" => Ok(Self::Attachment),
            "inline" => Ok(Self::Inline),
            other => Err(format!("unknown disposition {other:?}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub name: Option<String>,
    pub email: String,
}

/// An event attendee's RSVP participation status. This is the single
/// canonical slot every calendar protocol projects its own RSVP
/// spelling from (Graph `responseStatus.response`, Google
/// `responseStatus`, JMAP JSCalendar `participationStatus`, CalDAV
/// iCalendar `PARTSTAT`), and the observable each provider's RSVP
/// write mutates and reads back. `NeedsAction` is the default an
/// attendee carries until it responds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParticipationStatus {
    #[default]
    NeedsAction,
    Accepted,
    Declined,
    Tentative,
    Delegated,
}

impl ParticipationStatus {
    /// Canonical authoring spelling (also the JSCalendar RFC 8984
    /// `participationStatus` value). This is the string a fixture
    /// authors in the `status` field of an event attendee.
    pub fn as_jscalendar(self) -> &'static str {
        match self {
            Self::NeedsAction => "needs-action",
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Tentative => "tentative",
            Self::Delegated => "delegated",
        }
    }

    /// Google Calendar v3 `attendees[].responseStatus` value.
    pub fn as_google(self) -> &'static str {
        match self {
            Self::NeedsAction | Self::Delegated => "needsAction",
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Tentative => "tentative",
        }
    }

    /// Microsoft Graph `attendees[].status.response` value. Graph
    /// spells "needs action" as `notResponded` and "tentative" as
    /// `tentativelyAccepted`.
    pub fn as_graph(self) -> &'static str {
        match self {
            Self::NeedsAction | Self::Delegated => "notResponded",
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Tentative => "tentativelyAccepted",
        }
    }

    /// iCalendar (RFC 5545) `ATTENDEE;PARTSTAT=` value.
    pub fn as_partstat(self) -> &'static str {
        match self {
            Self::NeedsAction => "NEEDS-ACTION",
            Self::Accepted => "ACCEPTED",
            Self::Declined => "DECLINED",
            Self::Tentative => "TENTATIVE",
            Self::Delegated => "DELEGATED",
        }
    }

    /// Parse any of the provider spellings (case-insensitive):
    /// JSCalendar `needs-action` / `accepted` / `declined` /
    /// `tentative`, Google `needsAction`, Graph `notResponded` /
    /// `tentativelyAccepted` / `none` / `organizer`, and iCalendar
    /// `NEEDS-ACTION` / ... Unknown values return `None` so callers
    /// can keep the existing status rather than silently resetting.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().replace(['_', '-'], "").as_str() {
            "needsaction" | "notresponded" | "none" | "organizer" => Some(Self::NeedsAction),
            "delegated" => Some(Self::Delegated),
            "accepted" => Some(Self::Accepted),
            "declined" => Some(Self::Declined),
            "tentative" | "tentativelyaccepted" => Some(Self::Tentative),
            _ => None,
        }
    }
}

/// One participant. The organizer can also have attendee roles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventParticipant {
    pub address: CalendarAddress,
    pub status: ParticipationStatus,
    pub owner: bool,
    pub roles: BTreeSet<String>,
    pub kind: Option<String>,
    pub expect_reply: Option<bool>,
    pub(crate) dav_organizer: Option<CalendarAddress>,
}

impl EventParticipant {
    pub fn new(address: CalendarAddress) -> Self {
        Self {
            address,
            status: ParticipationStatus::default(),
            owner: false,
            roles: BTreeSet::from(["attendee".into()]),
            kind: None,
            expect_reply: None,
            dav_organizer: None,
        }
    }

    pub(crate) fn is_role(role: &str) -> bool {
        matches!(
            role,
            "attendee" | "optional" | "informational" | "chair" | "contact" | "resource"
        )
    }

    pub(crate) fn is_kind(kind: &str) -> bool {
        matches!(kind, "individual" | "group" | "resource" | "location")
    }

    pub(crate) fn organizer(address: CalendarAddress) -> Self {
        Self {
            owner: true,
            roles: BTreeSet::new(),
            status: ParticipationStatus::Accepted,
            ..Self::new(address)
        }
    }

    pub(crate) fn attends(&self) -> bool {
        self.roles.iter().any(|role| role != "contact")
    }

    pub(crate) fn graph_type(&self) -> &'static str {
        if self.kind.as_deref() == Some("resource") || self.roles.contains("resource") {
            "resource"
        } else if self.roles.contains("optional") || self.roles.contains("informational") {
            "optional"
        } else {
            "required"
        }
    }

    pub(crate) fn dav_role(&self) -> &'static str {
        if self.roles.contains("chair") {
            "CHAIR"
        } else if self.roles.contains("informational") {
            "NON-PARTICIPANT"
        } else if self.roles.contains("optional") {
            "OPT-PARTICIPANT"
        } else {
            "REQ-PARTICIPANT"
        }
    }

    pub(crate) fn dav_kind(&self) -> Option<&'static str> {
        match self.kind.as_deref() {
            Some("individual") => Some("INDIVIDUAL"),
            Some("group") => Some("GROUP"),
            Some("resource") => Some("RESOURCE"),
            Some("location") => Some("ROOM"),
            _ => None,
        }
    }
}

pub(crate) fn join_organizer(
    mut participants: Vec<EventParticipant>,
    organizer: Option<EventParticipant>,
) -> Vec<EventParticipant> {
    let Some(mut owner) = organizer else {
        return participants;
    };
    let key = owner.address.key();
    let mut matches = participants
        .iter_mut()
        .filter(|row| !row.owner && row.address.key() == key);
    if let Some(row) = matches.next().filter(|_| matches.next().is_none()) {
        row.owner = true;
        row.dav_organizer = Some(owner.dav_organizer.unwrap_or(owner.address));
        owner.roles.append(&mut row.roles);
        row.roles = owner.roles;
    } else {
        participants.push(owner);
    }
    participants
}

pub(crate) fn carry_dav_spelling(incoming: &mut [EventParticipant], prior: &[EventParticipant]) {
    let keys: Vec<_> = incoming.iter().map(|row| row.address.key()).collect();
    for (row, key) in incoming.iter_mut().zip(&keys) {
        let mut previously = prior.iter().filter(|old| old.address.key() == *key);
        if keys.iter().filter(|other| *other == key).count() == 1
            && let Some(old) = previously.next().filter(|_| previously.next().is_none())
        {
            row.address.carry_dav_spelling(&old.address);
            if row.owner
                && old.owner
                && row.address.name == old.address.name
                && row.dav_organizer.is_none()
            {
                row.dav_organizer.clone_from(&old.dav_organizer);
            }
        }
    }
}

pub(crate) fn replace_mailbox_attendees(
    mut incoming: Vec<EventParticipant>,
    prior: &[EventParticipant],
    same_role: impl Fn(&EventParticipant, &EventParticipant) -> bool,
    same_status: impl Fn(ParticipationStatus, ParticipationStatus) -> bool,
) -> Vec<EventParticipant> {
    let keys: Vec<_> = incoming.iter().map(|row| row.address.key()).collect();
    for (idx, attendee) in incoming.iter_mut().enumerate() {
        let key = &keys[idx];
        if keys.iter().filter(|other| *other == key).count() > 1 {
            continue;
        }
        let mut matches = prior.iter().filter(|old| old.address.key() == *key);
        if let Some(old) = matches.next().filter(|_| matches.next().is_none()) {
            attendee.address.carry_dav_spelling(&old.address);
            if same_role(attendee, old) {
                if old.attends() {
                    attendee.roles.clone_from(&old.roles);
                }
                attendee.kind.clone_from(&old.kind);
            }
            if same_status(attendee.status, old.status) {
                attendee.status = old.status;
            }
            attendee.expect_reply = old.expect_reply;
        }
    }
    incoming.extend(
        prior
            .iter()
            .filter(|old| old.address.mailbox().is_none() && !old.owner)
            .cloned(),
    );
    let owner = prior.iter().find(|row| row.owner).cloned().map(|mut row| {
        if row.address.mailbox().is_some() {
            row.roles.clear();
        }
        row
    });
    join_organizer(incoming, owner)
}

/// The body representations a structured email stores: a plain-text
/// and / or an HTML version of the same content. Every protocol renders
/// the pair through the one MIME tree in `src/mime.rs` (plain alone,
/// HTML alone, or `multipart/alternative` of plain then HTML when both
/// are present). Authored mail declares at least one; a raw delivery
/// stores the parsed plain text only (its bytes are served verbatim).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Body {
    pub text: Option<String>,
    pub html: Option<String>,
}

impl Body {
    /// A plain-text-only body.
    pub fn text(text: String) -> Self {
        Self {
            text: Some(text),
            html: None,
        }
    }

    /// The plain text, or the empty string when only HTML is stored.
    pub fn plain(&self) -> &str {
        self.text.as_deref().unwrap_or("")
    }

    /// The text a preview / snippet is cut from: the plain text when
    /// stored, else the HTML source.
    pub fn display(&self) -> &str {
        self.text.as_deref().or(self.html.as_deref()).unwrap_or("")
    }
}

/// Structured fields projected from an uploaded / sent RFC 822 message.
/// Shared by the JMAP `Email/import` and Gmail `messages.send` delivery
/// paths so a client send lands in the fixture with real metadata.
#[derive(Debug, Clone, Default)]
pub struct ParsedRfc822 {
    pub subject: Option<String>,
    pub from: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub sent_at: Option<Timestamp>,
    pub message_id: Vec<String>,
    /// `In-Reply-To` / `References` msg-ids, bracketed.
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub body_text: Option<String>,
}

/// Project an RFC 822 message into [`ParsedRfc822`]. Best-effort:
/// anything `mail-parser` can't read is left empty, so a delivery path
/// stays total (a malformed message still lands, just sparser).
/// Address lists retain their mailbox entries in header order.
pub fn parse_rfc822_email(raw: &[u8]) -> ParsedRfc822 {
    let parser = mail_parser::MessageParser::default();
    let Some(msg) = parser.parse(raw) else {
        return ParsedRfc822::default();
    };
    let mut parsed = parse_message_headers(msg.root());
    parsed.body_text = msg.body_text(0).map(std::borrow::Cow::into_owned);
    parsed
}

pub(crate) fn parse_message_headers(msg: mail_parser::MessageRef<'_>) -> ParsedRfc822 {
    let address_of = |addr: mail_parser::Mailbox| Address {
        name: addr.name().map(str::to_string),
        email: addr.address().map(str::to_string).unwrap_or_default(),
    };
    let headers = msg.headers();
    let all_mailboxes = |name| {
        headers
            .all(name)
            .filter_map(|header| header.value().as_address())
            .flat_map(|list| list.mailboxes())
            .map(address_of)
            .collect()
    };
    let address_list = |list: Option<mail_parser::AddressList<'_>>| {
        list.map(|addresses| addresses.mailboxes().map(address_of).collect())
            .unwrap_or_default()
    };
    let sent_at = msg
        .date()
        .and_then(|date| crate::timeutil::parse_wire_instant(&date.to_rfc3339()).ok());
    // Msg-ids are stored bracketed, the spelling authored fixtures and
    // `Email/set` create store (mail-parser hands them back bare).
    let message_id = msg
        .message_id()
        .map(|m| vec![format!("<{m}>")])
        .unwrap_or_default();
    let msg_ids = |v: Option<mail_parser::TextList<'_>>| -> Vec<String> {
        v.map(|ids| ids.iter().map(|id| format!("<{id}>")).collect())
            .unwrap_or_default()
    };
    ParsedRfc822 {
        subject: msg.subject().map(std::string::ToString::to_string),
        from: all_mailboxes(mail_parser::HeaderName::From),
        to: all_mailboxes(mail_parser::HeaderName::To),
        cc: address_list(msg.cc()),
        bcc: address_list(msg.bcc()),
        reply_to: address_list(msg.reply_to()),
        sent_at,
        message_id,
        in_reply_to: msg_ids(msg.in_reply_to()),
        references: msg_ids(msg.references()),
        body_text: None,
    }
}

// ── Raw types for serde deserialization ─────────────────────────────
//
// These also serve as the in-memory shape the Lua loader builds up
// before handing off to `normalize` for cross-reference validation.

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawFixture {
    #[serde(default)]
    pub(crate) quirks: RawQuirks,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) imap: ImapConfig,
    #[serde(default)]
    pub(crate) state: Option<String>,
    /// `[[account]]` repeated. At least one entry; exactly one
    /// flagged `primary = true` (or, when none is flagged, the
    /// first entry is taken as primary so single-account fixtures
    /// don't have to bother). `is_personal = false` is accepted and
    /// surfaces as the JMAP session's per-account `isPersonal` flag,
    /// so a fixture can stage a foreign / shared mailbox.
    #[serde(default, rename = "account")]
    pub(crate) accounts: Vec<RawAccount>,
    #[serde(default, rename = "mailbox")]
    pub(crate) mailboxes: Vec<RawMailbox>,
    #[serde(default, rename = "email")]
    pub(crate) emails: Vec<RawEmail>,
    #[serde(default)]
    pub(crate) oauth: Option<RawOAuth>,
    #[serde(default)]
    pub(crate) jmap: JmapConfig,
    #[serde(default)]
    pub(crate) caldav: Option<RawCalDav>,
    #[serde(default)]
    pub(crate) smtp: Option<SmtpConfig>,
    #[serde(default, rename = "announce")]
    pub(crate) announce: Vec<RawAnnounce>,
    /// `[discovery."prefix"]` table. Iteration order matters
    /// (preserved insertion order via `toml::Table`) so the
    /// emitted fixture is byte-deterministic; the runtime is
    /// keyed by prefix anyway, so the order only affects
    /// debug-print ordering and the lua-vs-toml equivalence
    /// check.
    #[serde(default)]
    pub(crate) discovery: std::collections::BTreeMap<String, RawDiscoveryEntry>,
    #[serde(default, rename = "autodiscover_redirect")]
    pub(crate) autodiscover_redirects: Vec<RawAutodiscoverRedirect>,
    #[serde(default, rename = "download")]
    pub(crate) downloads: Vec<crate::downloads::RawDownload>,
    #[serde(default, rename = "calendar")]
    pub(crate) calendars: Vec<RawCalendar>,
    #[serde(default, rename = "event")]
    pub(crate) events: Vec<RawEvent>,
    #[serde(default, rename = "contact_folder")]
    pub(crate) contact_folders: Vec<RawContactFolder>,
    #[serde(default, rename = "contact")]
    pub(crate) contacts: Vec<RawContact>,
    #[serde(default, rename = "contact_group")]
    pub(crate) contact_groups: Vec<RawContactGroup>,
    #[serde(default, rename = "other_contact")]
    pub(crate) other_contacts: Vec<RawOtherContact>,
    #[serde(default, rename = "directory_person")]
    pub(crate) directory_people: Vec<RawDirectoryPerson>,
    #[serde(default, rename = "category")]
    pub(crate) categories: Vec<RawCategory>,
    #[serde(default, rename = "group")]
    pub(crate) groups: Vec<RawGroup>,
    #[serde(default, rename = "acl")]
    pub(crate) acls: Vec<RawAcl>,
    #[serde(default, rename = "public_folder")]
    pub(crate) public_folders: Vec<RawPublicFolder>,
    #[serde(default, rename = "public_item")]
    pub(crate) public_items: Vec<RawPublicItem>,
    #[serde(default, rename = "public_event")]
    pub(crate) public_events: Vec<public_pim::RawPublicEvent>,
    #[serde(default, rename = "public_contact")]
    pub(crate) public_contacts: Vec<public_pim::RawPublicContact>,
    #[serde(default, rename = "send_as")]
    pub(crate) send_as: Vec<RawSendAs>,
    #[serde(default, rename = "change")]
    pub(crate) change_script: Vec<RawChangeStep>,
}

/// One named step in the TOML projection of the change-script
/// surface. Each bucket mirrors the Lua `change({...})` field with
/// the same name; every bucket is optional so a step that names just
/// one op kind is valid TOML.
///
/// The op order inside the resulting [`ChangeStep`] matches the Lua
/// reader: email_create / email_update / email_reaction / email_move /
/// email_destroy,
/// then mailbox, then event, then contact_folder, then contact. The
/// step handler walks ops in the produced order, so this also fixes
/// the apply order: an email_create runs before the step's
/// mailbox_create, while contact_folder_create runs before
/// contact_create.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawChangeStep {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) stale_inventory_transitions: u32,
    #[serde(default)]
    pub(crate) email_create: Vec<RawEmail>,
    #[serde(default)]
    pub(crate) email_update: Vec<RawEmailUpdate>,
    #[serde(default)]
    pub(crate) email_reaction: Vec<RawEmailReaction>,
    #[serde(default)]
    pub(crate) email_move: Vec<RawEmailMove>,
    #[serde(default)]
    pub(crate) email_destroy: Vec<String>,
    #[serde(default)]
    pub(crate) mailbox_create: Vec<RawMailbox>,
    #[serde(default)]
    pub(crate) mailbox_update: Vec<RawMailboxUpdate>,
    #[serde(default)]
    pub(crate) mailbox_destroy: Vec<String>,
    /// `mailbox_reset_uids = ["<mailbox id>", ...]`.
    #[serde(default)]
    pub(crate) mailbox_reset_uids: Vec<String>,
    #[serde(default)]
    pub(crate) event_create: Vec<RawEvent>,
    #[serde(default)]
    pub(crate) event_update: Vec<RawEventUpdate>,
    #[serde(default)]
    pub(crate) event_destroy: Vec<String>,
    #[serde(default)]
    pub(crate) contact_folder_create: Vec<RawContactFolder>,
    #[serde(default)]
    pub(crate) contact_folder_update: Vec<RawContactFolderUpdate>,
    #[serde(default)]
    pub(crate) contact_folder_destroy: Vec<String>,
    #[serde(default)]
    pub(crate) contact_create: Vec<RawContact>,
    #[serde(default)]
    pub(crate) contact_update: Vec<RawContactUpdate>,
    #[serde(default)]
    pub(crate) contact_destroy: Vec<String>,
    #[serde(default)]
    pub(crate) group_create: Vec<RawGroup>,
    #[serde(default)]
    pub(crate) group_update: Vec<RawGroupUpdate>,
    #[serde(default)]
    pub(crate) group_destroy: Vec<String>,
    /// `[[change.acl_grant]]` - same fields as a static `[[acl]]`
    /// row (`mailbox_id`, `identifier`, optional `rights`).
    #[serde(default)]
    pub(crate) acl_grant: Vec<RawAcl>,
    /// `[[change.acl_revoke]]` - `{ mailbox_id, identifier }`.
    #[serde(default)]
    pub(crate) acl_revoke: Vec<RawAclRevoke>,
}

/// TOML / Lua projection of one `acl_revoke` change-script entry. No
/// `rights`: a revoke drops the whole grant.
#[derive(Debug, Deserialize)]
pub(crate) struct RawAclRevoke {
    pub(crate) mailbox_id: String,
    pub(crate) identifier: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEmailUpdate {
    pub(crate) id: String,
    /// Full-replace keyword set; `Some(vec![])` clears all flags.
    /// Absent leaves keywords untouched.
    #[serde(default)]
    pub(crate) keywords: Option<Vec<String>>,
    /// Full-replace mailbox membership.
    #[serde(default)]
    pub(crate) mailbox_ids: Option<Vec<String>>,
}

/// TOML / Lua projection of one `email_reaction` change-script entry.
/// `[[change.email_reaction]]` with `{ id, reaction_type?,
/// reaction_count?, clear? }`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEmailReaction {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) reaction_type: Option<String>,
    #[serde(default)]
    pub(crate) reaction_count: Option<i64>,
    /// Clear both slots. Mutually exclusive with the value fields.
    #[serde(default)]
    pub(crate) clear: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEmailMove {
    pub(crate) id: String,
    pub(crate) mailbox_ids: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawMailboxUpdate {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) parent_id: Option<String>,
    #[serde(default)]
    pub(crate) sort_order: Option<i64>,
    #[serde(default)]
    pub(crate) role: Option<String>,
    #[serde(default)]
    pub(crate) is_subscribed: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEventUpdate {
    pub(crate) id: String,
    pub(crate) status: Option<EventStatus>,
    #[serde(default)]
    pub(crate) subject: Option<String>,
    #[serde(default)]
    pub(crate) start: Option<String>,
    #[serde(default)]
    pub(crate) end: Option<String>,
    #[serde(default)]
    pub(crate) location: Option<String>,
    #[serde(default)]
    pub(crate) body_text: Option<String>,
    #[serde(default)]
    pub(crate) occurrence_edits: Option<Vec<RawOccurrenceEdit>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawContactFolderUpdate {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) parent_folder_id: Option<String>,
    #[serde(default)]
    pub(crate) clear_parent_folder_id: bool,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawContactUpdate {
    pub(crate) id: String,
    pub(crate) updated_at: Option<String>,
    #[serde(default)]
    pub(crate) clear_updated_at: bool,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) folder_id: Option<String>,
    /// Full-replace email list when present.
    #[serde(default)]
    pub(crate) emails: Option<Vec<RawContactEmail>>,
    /// Full-replace phone list when present.
    #[serde(default)]
    pub(crate) phones: Option<Vec<RawContactPhone>>,
    /// Full-replace organization list when present (an empty list
    /// clears). The `company` / `job_title` / `department` sugar sets
    /// the fields of the FIRST organization, creating it if none.
    #[serde(default)]
    pub(crate) organizations: Option<Vec<ContactOrganization>>,
    #[serde(default)]
    pub(crate) company: Option<String>,
    #[serde(default)]
    pub(crate) job_title: Option<String>,
    #[serde(default)]
    pub(crate) department: Option<String>,
    /// Full-replace address list when present.
    #[serde(default)]
    pub(crate) addresses: Option<Vec<ContactAddress>>,
    #[serde(default)]
    pub(crate) notes: Option<String>,
    #[serde(default)]
    pub(crate) photo: Option<RawContactPhoto>,
    /// `true` removes the photo; refused together with `photo`.
    #[serde(default)]
    pub(crate) clear_photo: bool,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawContactFolder {
    pub(crate) id: String,
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) parent_folder_id: Option<String>,
    #[serde(default)]
    pub(crate) is_default: bool,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawContact {
    pub(crate) id: String,
    pub(crate) created_at: Option<String>,
    pub(crate) updated_at: Option<String>,
    pub(crate) folder_id: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) emails: Vec<RawContactEmail>,
    #[serde(default)]
    pub(crate) phones: Vec<RawContactPhone>,
    #[serde(default)]
    pub(crate) organizations: Option<Vec<ContactOrganization>>,
    #[serde(default)]
    pub(crate) company: Option<String>,
    #[serde(default)]
    pub(crate) job_title: Option<String>,
    #[serde(default)]
    pub(crate) department: Option<String>,
    #[serde(default)]
    pub(crate) addresses: Vec<ContactAddress>,
    #[serde(default)]
    pub(crate) notes: Option<String>,
    #[serde(default)]
    pub(crate) photo: Option<RawContactPhoto>,
    /// Google `contactGroups/*` resource names this contact joins.
    #[serde(default)]
    pub(crate) groups: Vec<String>,
    /// When true the CardDAV mock serves an unparseable vCard body
    /// for this resource (drives the failed-resource gate).
    #[serde(default)]
    pub(crate) malformed_vcard: bool,
    /// Optional override; defaults to the parent folder's
    /// `account_id` and must match it when both are present.
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawContactGroup {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawOtherContact {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) emails: Vec<RawContactEmail>,
    #[serde(default)]
    pub(crate) phones: Vec<RawContactPhone>,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawDirectoryPerson {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) emails: Vec<RawContactEmail>,
    #[serde(default)]
    pub(crate) phones: Vec<RawContactPhone>,
    #[serde(default)]
    pub(crate) organizations: Option<Vec<ContactOrganization>>,
    #[serde(default)]
    pub(crate) company: Option<String>,
    #[serde(default)]
    pub(crate) job_title: Option<String>,
    #[serde(default)]
    pub(crate) department: Option<String>,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawCategory {
    pub(crate) id: String,
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) color: Option<String>,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawSendAs {
    pub(crate) send_as_email: String,
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) text_signature: Option<String>,
    /// Full JMAP `replyTo` list (bare strings or `{ name, email }`).
    /// Mutually exclusive with the one-address `reply_to_address`.
    #[serde(default)]
    pub(crate) reply_to: Option<Vec<RawAddress>>,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) reply_to_address: Option<String>,
    #[serde(default)]
    pub(crate) signature: Option<String>,
    #[serde(default)]
    pub(crate) is_primary: Option<bool>,
    #[serde(default)]
    pub(crate) is_default: Option<bool>,
    #[serde(default)]
    pub(crate) treat_as_alias: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawGroup {
    pub(crate) id: String,
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) mail: Option<String>,
    #[serde(default)]
    pub(crate) mail_enabled: Option<bool>,
    #[serde(default)]
    pub(crate) security_enabled: Option<bool>,
    #[serde(default)]
    pub(crate) group_types: Vec<String>,
    #[serde(default)]
    pub(crate) members: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawGroupUpdate {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_group_mail_patch")]
    pub(crate) mail: Option<Option<String>>,
    #[serde(default)]
    pub(crate) group_types: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) members: Option<Vec<String>>,
}

fn deserialize_group_mail_patch<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MailPatch {
        Address(String),
        Clear(bool),
    }

    match MailPatch::deserialize(deserializer)? {
        MailPatch::Address(address) => Ok(Some(Some(address))),
        MailPatch::Clear(false) => Ok(Some(None)),
        MailPatch::Clear(true) => Err(serde::de::Error::custom("mail must be a string or false")),
    }
}

/// TOML / Lua projection of one `[[acl]]` grant. `rights` is optional;
/// when omitted the grant confers [`DEFAULT_SHARED_RIGHTS`].
#[derive(Debug, Deserialize)]
pub(crate) struct RawAcl {
    pub(crate) mailbox_id: String,
    pub(crate) identifier: String,
    #[serde(default)]
    pub(crate) rights: Option<String>,
}

/// TOML projection of one `[[public_folder]]` node.
#[derive(Debug, Deserialize)]
pub(crate) struct RawPublicFolder {
    pub(crate) id: String,
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) parent_id: Option<String>,
    /// Exchange folder class; defaults to [`DEFAULT_FOLDER_CLASS`].
    #[serde(default)]
    pub(crate) folder_class: Option<String>,
    #[serde(default)]
    pub(crate) effective_rights: Option<RawEffectiveRights>,
}

/// TOML projection of a public folder's `effective_rights` table.
/// Every field is optional; omitted bits take the
/// [`EffectiveRights::default`] value (read-only).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEffectiveRights {
    #[serde(default)]
    pub(crate) create_associated: Option<bool>,
    #[serde(default)]
    pub(crate) create_contents: Option<bool>,
    #[serde(default)]
    pub(crate) create_hierarchy: Option<bool>,
    #[serde(default)]
    pub(crate) delete: Option<bool>,
    #[serde(default)]
    pub(crate) modify: Option<bool>,
    #[serde(default)]
    pub(crate) read: Option<bool>,
    #[serde(default)]
    pub(crate) view_private_items: Option<bool>,
}

impl From<RawEffectiveRights> for EffectiveRights {
    fn from(raw: RawEffectiveRights) -> Self {
        let d = EffectiveRights::default();
        Self {
            create_associated: raw.create_associated.unwrap_or(d.create_associated),
            create_contents: raw.create_contents.unwrap_or(d.create_contents),
            create_hierarchy: raw.create_hierarchy.unwrap_or(d.create_hierarchy),
            delete: raw.delete.unwrap_or(d.delete),
            modify: raw.modify.unwrap_or(d.modify),
            read: raw.read.unwrap_or(d.read),
            view_private_items: raw.view_private_items.unwrap_or(d.view_private_items),
        }
    }
}

/// TOML projection of one `[[public_item]]` message. `body_html` and
/// `[[public_item.attachment]]` are optional; without them the item is
/// the plain-text, attachment-free shape.
#[derive(Debug, Deserialize)]
pub(crate) struct RawPublicItem {
    pub(crate) id: String,
    pub(crate) folder_id: String,
    pub(crate) subject: String,
    pub(crate) from: RawAddress,
    #[serde(default)]
    pub(crate) to: Vec<RawAddress>,
    #[serde(default)]
    pub(crate) body_text: String,
    #[serde(default)]
    pub(crate) body_html: Option<String>,
    #[serde(default, rename = "attachment")]
    pub(crate) attachments: Vec<RawAttachment>,
    pub(crate) received_at: Option<String>,
    pub(crate) created_at: Option<String>,
    pub(crate) article_number: Option<i64>,
    #[serde(default)]
    pub(crate) is_read: bool,
    #[serde(default)]
    pub(crate) flagged: bool,
    #[serde(default)]
    pub(crate) categories: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawContactEmail {
    /// Bare address string. Identical sugar to the `email` field on
    /// emails / events: keeps simple fixtures terse.
    Bare(String),
    Full {
        address: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        primary: bool,
    },
}

impl From<RawContactEmail> for ContactEmail {
    fn from(raw: RawContactEmail) -> Self {
        match raw {
            RawContactEmail::Bare(address) => Self {
                address,
                ..Self::default()
            },
            RawContactEmail::Full {
                address,
                name,
                label,
                primary,
            } => Self {
                address,
                name,
                label,
                primary,
            },
        }
    }
}

/// Authoring form for [`ContactPhoto`]: a `uri` (a base64 `data:` URI
/// is inline bytes, see [`ContactPhoto::from_uri`]), or standard-base64
/// `data` with its `media_type`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawContactPhoto {
    #[serde(default)]
    pub(crate) uri: Option<String>,
    #[serde(default)]
    pub(crate) data: Option<String>,
    #[serde(default)]
    pub(crate) media_type: Option<String>,
}

impl RawContactPhoto {
    pub(crate) fn resolve(self) -> Result<ContactPhoto, String> {
        match (self.uri, self.data, self.media_type) {
            (Some(uri), None, None) => ContactPhoto::from_uri(&uri),
            (None, Some(data), Some(media_type)) => {
                let data = crate::b64::decode(&data)
                    .filter(|d| !d.is_empty())
                    .ok_or("photo.data is not non-empty standard base64")?;
                ContactPhoto::inline(data, &media_type)
            }
            _ => Err("photo takes either `uri`, or `data` with `media_type`".into()),
        }
    }
}

/// The organization list a contact authors: the `organizations` list,
/// or the one-organization `company` / `job_title` / `department`
/// sugar. Both at once is ambiguous and refused.
pub(crate) fn resolve_organizations(
    list: Option<Vec<ContactOrganization>>,
    company: Option<String>,
    job_title: Option<String>,
    department: Option<String>,
) -> Result<Option<Vec<ContactOrganization>>, String> {
    let sugar = company.is_some() || job_title.is_some() || department.is_some();
    match (list, sugar) {
        (Some(_), true) => Err(
            "give either `organizations` or `company` / `job_title` / `department`, not both"
                .into(),
        ),
        (Some(list), false) => Ok(Some(list)),
        (None, true) => Ok(Some(vec![ContactOrganization {
            name: company,
            title: job_title,
            department,
        }])),
        (None, false) => Ok(None),
    }
}

/// Authoring form for [`ContactPhone`]: a bare number string, or a
/// `{ number, kind }` table. Mirrors [`RawContactEmail`]'s sugar.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawContactPhone {
    Bare(String),
    Full {
        number: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        primary: bool,
    },
}

impl From<RawContactPhone> for ContactPhone {
    fn from(raw: RawContactPhone) -> Self {
        match raw {
            RawContactPhone::Bare(number) => Self {
                number,
                ..Self::default()
            },
            RawContactPhone::Full {
                number,
                kind,
                primary,
            } => Self {
                number,
                kind,
                primary,
            },
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawCalendar {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) color: Option<String>,
    #[serde(default)]
    pub(crate) is_default: bool,
    #[serde(default)]
    pub(crate) account_id: Option<String>,
    /// CalDAV empty-207 mode. See [`Calendar::caldav_empty_report`].
    #[serde(default)]
    pub(crate) caldav_empty_report: bool,
    /// See [`Calendar::access_role`]: `owner` (default), `writer`,
    /// `reader` or `freeBusyReader`.
    #[serde(default)]
    pub(crate) access_role: Option<String>,
    /// See [`Calendar::time_zone`]: an IANA zone id.
    #[serde(default)]
    pub(crate) time_zone: Option<String>,
}

/// Authoring form for [`Reminder`]. `trigger` is required; the rest
/// default (relative offset, related-to-start, `DISPLAY` action).
#[derive(Debug, Default, Deserialize, Clone, PartialEq, Eq)]
pub(crate) struct RawReminder {
    pub(crate) trigger: String,
    #[serde(default)]
    pub(crate) absolute: bool,
    #[serde(default)]
    pub(crate) related_end: bool,
    #[serde(default)]
    pub(crate) action: Option<String>,
    #[serde(default)]
    pub(crate) email: Option<ReminderEmail>,
}

impl TryFrom<RawReminder> for Reminder {
    type Error = String;

    fn try_from(raw: RawReminder) -> Result<Self, String> {
        let mut reminder = Self {
            trigger: raw.trigger,
            absolute: raw.absolute,
            related_end: raw.related_end,
            action: raw.action,
            email: raw.email,
            ical: None,
        };
        if reminder.absolute {
            if reminder.absolute_time().is_none() {
                return Err(format!(
                    "invalid absolute reminder trigger {:?}",
                    reminder.trigger
                ));
            }
        } else {
            reminder.trigger = Reminder::normalize_offset(&reminder.trigger).ok_or_else(|| {
                format!("invalid relative reminder trigger {:?}", reminder.trigger)
            })?;
        }
        if reminder.action.as_deref().is_some_and(|action| {
            action.is_empty()
                || !action
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) {
            return Err("reminder action must be an iCalendar token".into());
        }
        if let Some(email) = &reminder.email {
            if !reminder
                .action
                .as_deref()
                .is_some_and(|action| action.eq_ignore_ascii_case("EMAIL"))
            {
                return Err("reminder email fields require action EMAIL".into());
            }
            if email.recipients.is_empty()
                || email
                    .recipients
                    .iter()
                    .any(|address| crate::addr_spec::AddrSpec::parse(address).is_none())
            {
                return Err(
                    "reminder email recipients must contain at least one bare mailbox address"
                        .into(),
                );
            }
            if [&email.subject, &email.body].into_iter().any(|text| {
                text.bytes()
                    .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\r' | b'\n' | b'\t'))
            }) {
                return Err(
                    "reminder email subject and body contain an invalid control character".into(),
                );
            }
        }
        Ok(reminder)
    }
}

/// Authored sparse edit of one generated occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOccurrenceEdit {
    pub(crate) slot: String,
    pub(crate) status: Option<EventStatus>,
    pub(crate) start: Option<String>,
    pub(crate) end: Option<String>,
    pub(crate) duration: Option<String>,
    pub(crate) subject: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) body_text: Option<String>,
    #[serde(default)]
    pub(crate) clear_location: bool,
    #[serde(default)]
    pub(crate) clear_body_text: bool,
    pub(crate) attendees: Option<Vec<RawEventAttendee>>,
    pub(crate) reminders: Option<Vec<RawReminder>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEvent {
    pub(crate) id: String,
    pub(crate) calendar_id: String,
    #[serde(default)]
    pub(crate) status: Option<EventStatus>,
    pub(crate) availability: Option<EventAvailability>,
    pub(crate) privacy: Option<EventPrivacy>,
    pub(crate) subject: String,
    #[serde(default)]
    pub(crate) body_preview: Option<String>,
    #[serde(default)]
    pub(crate) body_text: Option<String>,
    pub(crate) start: String,
    /// The end as an instant; exactly one of `end` and `duration`.
    #[serde(default)]
    pub(crate) end: Option<String>,
    /// The end as an RFC 5545 / ISO 8601 duration (`P1D`, `PT1H30M`).
    /// See [`Event::duration`].
    #[serde(default)]
    pub(crate) duration: Option<String>,
    #[serde(default)]
    pub(crate) location: Option<String>,
    #[serde(default)]
    pub(crate) organizer: Option<RawEventAttendee>,
    #[serde(default)]
    pub(crate) attendees: Vec<RawEventAttendee>,
    #[serde(default)]
    pub(crate) is_all_day: bool,
    /// Raw RRULE value (no `RRULE:` prefix). Optional.
    #[serde(default)]
    pub(crate) recurrence_rule: Option<String>,
    /// Excluded recurrence dates. Each entry is an RFC 3339
    /// timestamp; parsed via `parse_ts` at normalize time.
    #[serde(default)]
    pub(crate) recurrence_exdates: Vec<String>,
    /// RDATE inclusions, in the form `recurrence_exdates` takes (each
    /// an RFC 3339 instant, a UTC midnight date label on an all-day
    /// event). See [`Event::recurrence_rdates`].
    #[serde(default)]
    pub(crate) recurrence_rdates: Vec<String>,
    #[serde(default)]
    pub(crate) occurrence_edits: Vec<RawOccurrenceEdit>,
    /// Optional named timezone for timed values. See
    /// [`Event::time_zone`].
    #[serde(default)]
    pub(crate) time_zone: Option<String>,
    /// Reminders / alarms. See [`Event::reminders`].
    #[serde(default)]
    pub(crate) reminders: Vec<RawReminder>,
    /// Optional verbatim CalDAV iCalendar body. See
    /// [`Event::raw_ical`].
    #[serde(default)]
    pub(crate) raw_ical: Option<String>,
    /// Optional override. If absent the event inherits its parent
    /// calendar's `account_id`; if present it must match the
    /// parent's account or the loader rejects the cross-account
    /// pairing.
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawOAuth {
    #[serde(default)]
    pub(crate) enforce: bool,
    #[serde(default)]
    pub(crate) issuer: Option<String>,
}

/// TOML form: `[[announce]] step = "..." before = "GET /path" nth = 2`.
/// See [`AnnounceTrigger`].
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawAnnounce {
    pub(crate) step: String,
    pub(crate) before: String,
    pub(crate) hold_until: Option<String>,
    #[serde(default)]
    pub(crate) nth: Option<u32>,
}

/// TOML form: `[caldav] scheduling = false`. `Option<bool>` rather
/// than `bool` so an omitted key inherits [`CalDavConfig::default`]
/// (scheduling ON) instead of `bool::default()` (which would be OFF
/// and would silently flip every fixture that declares the block for
/// some future unrelated key).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawCalDav {
    #[serde(default)]
    pub(crate) scheduling: Option<bool>,
    #[serde(default)]
    pub(crate) schedule_response_xml: String,
}

/// TOML form: `[discovery."prefix"]` map. The bare table is the
/// path-prefix key; nested `webfinger` / `oidc` / `autoconfig`
/// are the per-shape docs. Authoring shape mirrors the user-
/// proposal:
/// ```toml
/// [discovery."corp.test"]
/// webfinger.links = [
///   { rel = "...", href = "/idp/realms/corp" },
/// ]
///
/// [discovery."idp/realms/corp".oidc]
/// issuer = "/idp/realms/corp"
/// authorization_endpoint = "/oauth/authorize"
/// token_endpoint = "/oauth/token"
/// scopes_supported = ["openid", "email"]
/// code_challenge_methods_supported = ["S256"]
/// token_endpoint_auth_methods_supported = ["none"]
/// ```
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawDiscoveryEntry {
    #[serde(default)]
    pub(crate) webfinger: Option<RawWebFinger>,
    #[serde(default)]
    pub(crate) oidc: Option<RawOidc>,
    #[serde(default)]
    pub(crate) autoconfig: Option<RawAutoconfig>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawWebFinger {
    #[serde(default)]
    pub(crate) links: Vec<RawWebFingerLink>,
    #[serde(default)]
    pub(crate) raw_body: Option<String>,
    #[serde(default)]
    pub(crate) raw_content_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawWebFingerLink {
    pub(crate) rel: String,
    pub(crate) href: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawOidc {
    pub(crate) issuer: String,
    pub(crate) authorization_endpoint: String,
    pub(crate) token_endpoint: String,
    #[serde(default)]
    pub(crate) userinfo_endpoint: Option<String>,
    #[serde(default)]
    pub(crate) scopes_supported: Vec<String>,
    #[serde(default)]
    pub(crate) code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub(crate) token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    pub(crate) raw_body: Option<String>,
    #[serde(default)]
    pub(crate) raw_content_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawAutoconfig {
    pub(crate) raw_body: String,
    #[serde(default)]
    pub(crate) raw_content_type: Option<String>,
}

fn default_is_personal() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawAccount {
    pub(crate) id: String,
    pub(crate) name: String,
    /// Optional, defaulting to `true` (the Lua builder's default).
    #[serde(default = "default_is_personal")]
    pub(crate) is_personal: bool,
    /// Marks this entry as the primary account when the fixture
    /// declares more than one. Optional; for single-account
    /// fixtures the loader flags the lone entry primary
    /// automatically. Exactly one declared account may be primary.
    #[serde(default)]
    pub(crate) primary: bool,
    /// Google directory (GAL) access: `true` = permitted (an account
    /// with no `[[directory_person]]` rows then answers an empty page),
    /// `false` = refused (403; declaring rows too is a load error),
    /// absent = inferred from whether the account has rows.
    #[serde(default)]
    pub(crate) directory: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawMailbox {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) role: Option<String>,
    #[serde(default)]
    pub(crate) parent_id: Option<String>,
    #[serde(default)]
    pub(crate) sort_order: Option<i64>,
    #[serde(default)]
    pub(crate) is_subscribed: Option<bool>,
    /// Account this mailbox belongs to. Defaults to the primary
    /// account at normalize time when absent.
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawEmail {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
    pub(crate) mailbox_ids: Vec<String>,
    #[serde(default)]
    pub(crate) keywords: Vec<String>,
    pub(crate) gmail_category: Option<String>,
    #[serde(default)]
    pub(crate) graph_read_receipt_requested: bool,
    #[serde(default)]
    pub(crate) size: Option<i64>,
    pub(crate) received_at: String,
    #[serde(default)]
    pub(crate) sent_at: Option<String>,
    #[serde(default)]
    pub(crate) from: RawFrom,
    #[serde(default)]
    pub(crate) to: Vec<RawAddress>,
    #[serde(default)]
    pub(crate) cc: Vec<RawAddress>,
    #[serde(default)]
    pub(crate) bcc: Vec<RawAddress>,
    #[serde(default)]
    pub(crate) reply_to: Vec<RawAddress>,
    #[serde(default)]
    pub(crate) subject: Option<String>,
    #[serde(default)]
    pub(crate) preview: Option<String>,
    #[serde(default)]
    pub(crate) message_id: Vec<String>,
    #[serde(default)]
    pub(crate) in_reply_to: Vec<String>,
    #[serde(default)]
    pub(crate) references: Vec<String>,
    #[serde(default)]
    pub(crate) has_attachment: Option<bool>,
    #[serde(default)]
    pub(crate) body_text: Option<String>,
    /// HTML version of the body. See [`Body`].
    #[serde(default)]
    pub(crate) body_html: Option<String>,
    /// Fixture-relative path to a complete RFC 822 message.
    #[serde(default)]
    pub(crate) body_path: Option<PathBuf>,
    /// IMAP-wire raw-bytes override. See [`Email::raw_bytes`].
    #[serde(default)]
    pub(crate) body_raw_bytes: Option<String>,
    /// Owner's Exchange reaction. See [`Email::reaction_type`].
    #[serde(default)]
    pub(crate) reaction_type: Option<String>,
    /// Total reaction count. See [`Email::reaction_count`].
    #[serde(default)]
    pub(crate) reaction_count: Option<i64>,
    #[serde(default, rename = "attachment")]
    pub(crate) attachments: Vec<RawAttachment>,
    /// Account this email belongs to. Defaults to primary when
    /// absent. Must agree with the account of every mailbox
    /// listed in `mailbox_ids`; the loader rejects cross-account
    /// references.
    #[serde(default)]
    pub(crate) account_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawAttachment {
    pub(crate) blob_id: String,
    pub(crate) name: String,
    pub(crate) content_type: String,
    #[serde(default)]
    pub(crate) size: Option<i64>,
    #[serde(default)]
    pub(crate) disposition: Option<String>,
    #[serde(default)]
    pub(crate) cid: Option<String>,
    /// Path to the blob bytes, resolved relative to the fixture file's
    /// parent directory.
    pub(crate) data_path: String,
}

/// The authored From field accepts the legacy single address or a list.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawFrom {
    One(RawAddress),
    Many(Vec<RawAddress>),
}

impl Default for RawFrom {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl RawFrom {
    fn into_addresses(self) -> Vec<Address> {
        match self {
            Self::One(address) => vec![address.into()],
            Self::Many(addresses) => addresses.into_iter().map(Address::from).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawAddress {
    Bare(String),
    Full {
        #[serde(default)]
        name: Option<String>,
        email: String,
    },
}

impl From<RawAddress> for Address {
    fn from(raw: RawAddress) -> Self {
        match raw {
            RawAddress::Bare(email) => Self { name: None, email },
            RawAddress::Full { name, email } => Self { name, email },
        }
    }
}

/// Authoring form for an event attendee. Accepts the same bare-string
/// / `{ name, email }` sugar as [`RawAddress`], plus an optional
/// `status` field carrying the RSVP participation status
/// (`needs-action` / `accepted` / `declined` / `tentative`,
/// case-insensitive; other provider spellings are accepted too). A
/// bare string or a table without `status` defaults to `needs-action`.
///
/// TOML:
/// ```toml
/// attendees = [
///     "carol@example.com",
///     { name = "Bob", email = "bob@example.com", status = "accepted" },
/// ]
/// ```
/// Lua: `attendees = { "carol@example.com", { name = "Bob", email =
/// "bob@example.com", status = "accepted" } }`.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum RawEventAttendee {
    Bare(String),
    Full {
        name: Option<String>,
        email: Option<String>,
        uri: Option<String>,
        status: Option<String>,
        roles: Option<Vec<String>>,
        kind: Option<String>,
        expect_reply: Option<bool>,
    },
}

impl RawEventAttendee {
    fn into_participant(self, owner: bool) -> Result<EventParticipant, String> {
        let (mut row, status, roles, kind, expect_reply) = match self {
            Self::Bare(email) => {
                let address =
                    CalendarAddress::from_mailbox(email, None).ok_or("invalid calendar mailbox")?;
                (EventParticipant::new(address), None, None, None, None)
            }
            Self::Full {
                name,
                email,
                uri,
                status,
                roles,
                kind,
                expect_reply,
            } => {
                let address = match (email, uri) {
                    (Some(email), None) => CalendarAddress::from_mailbox(email, name),
                    (None, Some(uri)) => CalendarAddress::from_uri(&uri, name),
                    _ => {
                        return Err(
                            "calendar participant requires exactly one of email or uri".into()
                        );
                    }
                }
                .ok_or("invalid calendar participant address")?;
                (
                    EventParticipant::new(address),
                    status,
                    roles,
                    kind,
                    expect_reply,
                )
            }
        };
        row.owner = owner;
        if owner {
            row.roles.clear();
            row.status = ParticipationStatus::Accepted;
        }
        if let Some(status) = status {
            row.status = ParticipationStatus::parse(&status).ok_or("invalid participant status")?;
        }
        if let Some(roles) = roles {
            if roles.iter().any(|role| !EventParticipant::is_role(role))
                || (!owner && roles.is_empty())
            {
                return Err("invalid participant roles".into());
            }
            row.roles = roles.into_iter().collect();
        }
        if kind
            .as_deref()
            .is_some_and(|kind| !EventParticipant::is_kind(kind))
        {
            return Err("invalid participant kind".into());
        }
        row.kind = kind;
        row.expect_reply = expect_reply;
        Ok(row)
    }
}

impl TryFrom<RawEventAttendee> for EventParticipant {
    type Error = String;

    fn try_from(raw: RawEventAttendee) -> Result<Self, String> {
        raw.into_participant(false)
    }
}

// ── Loader ──────────────────────────────────────────────────────────

/// Public entry point. Dispatches by extension: `.lua` files go through
/// the dellingr-backed scenario loader; everything else is parsed as
/// TOML. Attachment `data_path` references resolve relative to the
/// fixture file's parent directory.
pub fn load(path: &Path) -> Result<Fixture, String> {
    if path.extension().is_some_and(|e| e == "lua") {
        crate::lua::load(path)
    } else {
        load_toml(path, &mut FixtureFiles::for_source(path))
    }
}

pub(crate) fn load_toml(path: &Path, files: &mut FixtureFiles) -> Result<Fixture, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let raw: RawFixture =
        toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let mut fixture = normalize_with_files(raw, files)?;
    fixture.identity = FixtureIdentity::of_source(text.as_bytes()).with_path(path);
    validate_script(&fixture)?;
    Ok(fixture)
}

/// Validate scripted mailbox orders and cross-check every [`AnnounceTrigger`].
///
/// Deliberately NOT inside `normalize_with_files`: the Lua loader
/// normalises before it attaches `change_script` (the script is
/// accumulated on the Lua `Builder`, not on `RawFixture`), so a check
/// living in normalize would reject every Lua-authored trigger. Both
/// entry points call this once the script is final instead.
///
/// A trigger naming a step that does not exist is a load error, not a
/// runtime no-op. The failure it prevents is the quiet one: a race
/// gate whose trigger never fires still runs the backfill, still
/// passes, and proves nothing about the race it was written for.
pub(crate) fn validate_script(fixture: &Fixture) -> Result<(), String> {
    // Lua can declare quirks after change(), so check only once all
    // builders have run. Updates still go through the patcher at step time.
    for step in &fixture.change_script {
        for op in &step.ops {
            if let ChangeOp::MailboxCreate(mb) = op {
                fixture
                    .quirks
                    .fixture
                    .check_sort_order(&mb.id, mb.sort_order)
                    .map_err(|e| format!("change step {:?}: {e}", step.id))?;
            }
        }
    }
    for trigger in &fixture.announce {
        if !fixture.change_script.iter().any(|s| s.id == trigger.step) {
            return Err(format!(
                "announce trigger references step {:?}, which no `change` step declares",
                trigger.step
            ));
        }
    }
    Ok(())
}

/// Convenience wrapper for unit tests that build a `RawFixture` from
/// inline strings without a fixture file on disk. Resolves any
/// `data_path` references relative to the current working directory;
/// fixture-file loading goes through [`normalize_with_files`].
#[cfg(test)]
pub(crate) fn normalize(raw: RawFixture) -> Result<Fixture, String> {
    let fixture = normalize_with_files(raw, &mut FixtureFiles::new("."))?;
    validate_script(&fixture)?;
    Ok(fixture)
}

/// Track file references at the point of use. Lua normalizes scripted
/// creates before the baseline, so both passes share this collector.
/// Keep the spelling used for the read, including any symlink entries.
#[derive(Debug, Default)]
pub(crate) struct FixtureFiles {
    dir: PathBuf,
    pub(crate) paths: BTreeSet<PathBuf>,
}

impl FixtureFiles {
    pub(crate) fn for_source(path: &Path) -> Self {
        Self::new(path.parent().unwrap_or(Path::new(".")))
    }

    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            paths: BTreeSet::new(),
        }
    }

    pub(crate) fn resolve(&mut self, path: impl AsRef<Path>) -> PathBuf {
        let path = self.dir.join(path);
        self.paths.insert(path.clone());
        path
    }
}

pub(crate) fn normalize_with_files(
    raw: RawFixture,
    files: &mut FixtureFiles,
) -> Result<Fixture, String> {
    let quirks = Quirks::deserialize(raw.quirks.into_deserializer())
        .map_err(|e: serde::de::value::Error| format!("quirks: {e}"))?;
    if raw.accounts.is_empty() {
        return Err("fixture must declare at least one `[[account]]`".into());
    }
    // Reject duplicate account ids before resolving any references so
    // the error message is consistent regardless of which other
    // invariants the fixture violates.
    {
        let mut seen: HashMap<&str, ()> = HashMap::new();
        for a in &raw.accounts {
            if seen.insert(a.id.as_str(), ()).is_some() {
                return Err(format!("duplicate account id {:?}", a.id));
            }
        }
        // Names are lookup keys too, matched case-insensitively: IMAP
        // LOGIN and SMTP AUTH bind by name, EWS Autodiscover and the Graph
        // `/users/{segment}` resolver look accounts up by it, and IMAP's
        // other-users namespace spells a shared mailbox
        // `#user/<owner name>/<path>`. Two accounts sharing a name would
        // make every one of those silently pick the first.
        let mut names: HashMap<String, &str> = HashMap::new();
        for a in &raw.accounts {
            if let Some(first) = names.insert(a.name.to_ascii_lowercase(), a.id.as_str()) {
                return Err(format!(
                    "duplicate account name {:?} (accounts {first:?} and {:?}; names are compared case-insensitively)",
                    a.name, a.id
                ));
            }
        }
        // Graph `users/{user}` takes an account id OR a name, so one
        // account's id spelling another's name would make that segment
        // name two accounts (ids may be email-shaped, as a shared
        // mailbox's is). An id equal to its own account's name is one
        // account and fine.
        for a in &raw.accounts {
            if let Some(other) = names.get(&a.id.to_ascii_lowercase())
                && *other != a.id
            {
                return Err(format!(
                    "account id {:?} equals the name of account {other:?} (names are compared case-insensitively); a Graph users/{{user}} segment could not tell them apart",
                    a.id
                ));
            }
        }
    }
    // Promote the lone account in single-account fixtures to primary
    // automatically so authors don't have to write `primary = true`
    // boilerplate. Multi-account fixtures must mark one explicitly;
    // ambiguity gets a clear error rather than a silent first-wins.
    let primary_flags = raw.accounts.iter().filter(|a| a.primary).count();
    let mut accounts_raw = raw.accounts;
    if primary_flags == 0 {
        if accounts_raw.len() == 1 {
            accounts_raw[0].primary = true;
        } else {
            return Err("fixture declares multiple accounts but none is `primary = true`".into());
        }
    } else if primary_flags > 1 {
        return Err(format!(
            "fixture declares {primary_flags} primary accounts; exactly one may be primary"
        ));
    }
    // Every account must have an email-shaped name (OAuth userinfo
    // serves `account.name` as the `email` / `name` claims).
    //
    // `is_personal = false` is accepted and carried through to the
    // JMAP session's per-account `isPersonal` flag, which is what lets a
    // fixture stage a foreign / shared mailbox. Nothing else in the mock
    // branches on the flag: a non-personal account is served exactly
    // like a personal one.
    let mut accounts: Vec<Account> = Vec::with_capacity(accounts_raw.len());
    // Explicit `[[account]] directory = ...` declarations; joined with
    // the `[[directory_person]]` rows below.
    let mut directory_access: Vec<DirectoryEntry> = Vec::new();
    for raw_acct in accounts_raw {
        check_resource_id("account", &raw_acct.id)?;
        if !is_email_shaped(&raw_acct.name) {
            return Err(format!(
                "account {:?}: name must be email-shaped (got {:?}); the OAuth userinfo endpoint exposes it as the `email` claim",
                raw_acct.id, raw_acct.name
            ));
        }
        if let Some(permitted) = raw_acct.directory {
            directory_access.push(DirectoryEntry::Access {
                account_id: raw_acct.id.clone(),
                permitted,
            });
        }
        accounts.push(Account {
            id: raw_acct.id,
            name: raw_acct.name,
            is_personal: raw_acct.is_personal,
            primary: raw_acct.primary,
        });
    }

    let primary_id = accounts
        .iter()
        .find(|a| a.primary)
        .map(|a| a.id.clone())
        .expect("primary guaranteed by primary_flags check above");
    let account_ids: HashMap<String, ()> = accounts.iter().map(|a| (a.id.clone(), ())).collect();
    let resolve_account = |raw: Option<&String>,
                           resource: &str,
                           id: &str|
     -> Result<String, String> {
        match raw {
            Some(a) => {
                if !account_ids.contains_key(a) {
                    return Err(format!(
                        "{resource} {id:?}: account_id {a:?} does not match any declared account"
                    ));
                }
                Ok(a.clone())
            }
            None => Ok(primary_id.clone()),
        }
    };

    let mut mb_ids: HashMap<String, ()> = HashMap::new();
    for mb in &raw.mailboxes {
        check_mailbox_id(mb)?;
        quirks.fixture.check_sort_order(&mb.id, mb.sort_order)?;
        if mb_ids.insert(mb.id.clone(), ()).is_some() {
            return Err(format!("duplicate mailbox id {:?}", mb.id));
        }
    }

    // mailbox id -> account_id, used downstream to validate that
    // every email's listed mailboxes share its account and to seed
    // each Email's `account_id` from its primary mailbox.
    let mut mb_accounts: HashMap<String, String> = HashMap::new();
    let mut mailboxes = Vec::with_capacity(raw.mailboxes.len());
    for mb in raw.mailboxes {
        let role = mb.role.as_deref().map(Role::parse).transpose()?;
        if let Some(parent) = &mb.parent_id
            && !mb_ids.contains_key(parent)
        {
            return Err(format!(
                "mailbox {:?}: parent_id {parent:?} does not exist",
                mb.id
            ));
        }
        let acct = resolve_account(mb.account_id.as_ref(), "mailbox", &mb.id)?;
        mb_accounts.insert(mb.id.clone(), acct.clone());
        mailboxes.push(Mailbox {
            is_subscribed: mb.is_subscribed.unwrap_or(true),
            id: mb.id,
            account_id: acct,
            name: mb.name,
            role,
            parent_id: mb.parent_id,
            sort_order: mb.sort_order,
        });
    }
    crate::mailbox_tree::validate(&mailboxes)?;

    let mut email_ids: HashMap<String, ()> = HashMap::new();
    for em in &raw.emails {
        if email_ids.insert(em.id.clone(), ()).is_some() {
            return Err(format!("duplicate email id {:?}", em.id));
        }
    }

    let mut emails = Vec::with_capacity(raw.emails.len());
    for em in raw.emails {
        let email = normalize_email(em, &mb_ids, Some(&mb_accounts), Some(&account_ids), files)?;
        emails.push(email);
    }
    if let Some(why) = blob_ids::load_alias(&emails, quirks.fixture) {
        return Err(why);
    }

    let oauth = match raw.oauth {
        Some(raw_oauth) => {
            let default = OAuthConfig::default();
            OAuthConfig {
                enforce: raw_oauth.enforce,
                issuer: raw_oauth.issuer.unwrap_or(default.issuer),
            }
        }
        None => OAuthConfig::default(),
    };

    let caldav = match raw.caldav {
        Some(raw_caldav) => CalDavConfig {
            scheduling: raw_caldav
                .scheduling
                .unwrap_or(CalDavConfig::default().scheduling),
            schedule_response_xml: raw_caldav.schedule_response_xml,
        },
        None => CalDavConfig::default(),
    };
    if !caldav.scheduling && !caldav.schedule_response_xml.is_empty() {
        return Err("caldav.schedule_response_xml requires scheduling to be enabled".into());
    }
    let mut smtp = raw.smtp.unwrap_or_default();
    let valid_line = |line: &str| !line.is_empty() && !line.contains(['\r', '\n', '\0']);
    if !smtp
        .ehlo_greeting
        .iter()
        .chain(smtp.ehlo_capabilities.iter().flatten())
        .all(|line| valid_line(line))
    {
        return Err("smtp EHLO fields must contain nonempty single lines".into());
    }
    if let Some(rule) = &mut smtp.post_auth_ehlo {
        if rule.commands.is_empty()
            || rule.replies.is_empty()
            || !rule
                .commands
                .iter()
                .all(|verb| !verb.is_empty() && verb.bytes().all(|b| b.is_ascii_alphabetic()))
            || !rule.replies.iter().chain(rule.before.iter()).all(|line| {
                valid_line(line)
                    && line.split_once(' ').is_some_and(|(code, _)| {
                        code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit())
                    })
            })
        {
            return Err(
                "smtp.post_auth_ehlo requires command verbs and complete reply lines".into(),
            );
        }
        for verb in &mut rule.commands {
            verb.make_ascii_uppercase();
        }
    }
    if !raw
        .imap
        .capabilities
        .iter()
        .flatten()
        .chain(raw.imap.authenticated_capabilities.iter().flatten())
        .chain(&raw.imap.list_suppress_flags)
        .all(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err("imap capabilities and LIST flags must be nonempty ASCII tokens".into());
    }

    for tokens in raw
        .imap
        .capabilities
        .iter()
        .chain(&raw.imap.authenticated_capabilities)
    {
        if !quirks.imap.conflicting_literals
            && tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case("LITERAL+"))
            && tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case("LITERAL-"))
        {
            return Err("an imap capability list cannot contain both LITERAL+ and LITERAL-".into());
        }
    }

    let mut announce = Vec::with_capacity(raw.announce.len());
    for raw_trigger in raw.announce {
        if raw_trigger.step.is_empty() {
            return Err("announce trigger: `step` must be a non-empty step id".into());
        }
        if raw_trigger.before.is_empty() {
            return Err(format!(
                "announce trigger {:?}: `before` must be a non-empty \"<METHOD> <path>\" prefix",
                raw_trigger.step
            ));
        }
        // 1-based, so 0 is an authoring mistake rather than "never
        // fires" - a trigger that silently never fires would let a
        // race gate pass without ever staging the race.
        let nth = raw_trigger.nth.unwrap_or(1);
        if nth == 0 {
            return Err(format!(
                "announce trigger {:?}: `nth` is 1-based; 0 would never fire",
                raw_trigger.step
            ));
        }
        if let Some(hold) = &raw_trigger.hold_until
            && (!hold.starts_with("GET /")
                || hold.contains('?')
                || hold.chars().skip(4).any(char::is_whitespace)
                || hold.starts_with(&raw_trigger.before)
                || raw_trigger.before.starts_with(hold))
        {
            return Err(format!(
                "announce trigger {:?}: `hold_until` must be a query-free GET path prefix that does not overlap `before`",
                raw_trigger.step
            ));
        }
        announce.push(AnnounceTrigger {
            step: raw_trigger.step,
            before: raw_trigger.before,
            hold_until: raw_trigger.hold_until,
            nth,
        });
    }

    let downloads = crate::downloads::normalize(raw.downloads, files, quirks.downloads)?;
    let mut discovery = normalize_discovery(raw.discovery)?;
    discovery.autodiscover_redirects =
        normalize_autodiscover_redirects(raw.autodiscover_redirects)?;

    // Calendars and events. Validate that every event references a
    // declared calendar - same shape as the email -> mailbox check.
    let mut calendar_ids: HashMap<String, ()> = HashMap::new();
    let mut calendar_accounts: HashMap<String, String> = HashMap::new();
    let mut calendars = Vec::with_capacity(raw.calendars.len());
    let mut default_calendars_by_account = HashMap::new();
    for cal in raw.calendars {
        check_resource_id("calendar", &cal.id)?;
        if caldav.is_outbox(&cal.id) {
            return Err(format!(
                "calendar id {:?} is reserved while CalDAV scheduling is enabled",
                cal.id
            ));
        }
        if calendar_ids.insert(cal.id.clone(), ()).is_some() {
            return Err(format!("duplicate calendar id {:?}", cal.id));
        }
        let acct = resolve_account(cal.account_id.as_ref(), "calendar", &cal.id)?;
        if cal.is_default
            && let Some(prev) = default_calendars_by_account.insert(acct.clone(), cal.id.clone())
        {
            return Err(format!(
                "account {acct:?} has two default calendars: {prev:?} and {:?}",
                cal.id
            ));
        }
        calendar_accounts.insert(cal.id.clone(), acct.clone());
        let access_role = match cal.access_role.as_deref() {
            None => CalendarRole::Owner,
            Some(r) => CalendarRole::parse(r).ok_or_else(|| {
                format!(
                    "calendar {:?}: access_role {r:?} is not owner, writer, reader or freeBusyReader",
                    cal.id
                )
            })?,
        };
        if let Some(z) = &cal.time_zone
            && crate::timeutil::resolve_zone(z, crate::timeutil::ZoneIds::Iana).is_none()
        {
            return Err(format!(
                "calendar {:?}: time_zone {z:?} is not a known IANA time zone id",
                cal.id
            ));
        }
        calendars.push(Calendar {
            id: cal.id,
            account_id: acct,
            name: cal.name,
            color: cal.color,
            is_default: cal.is_default,
            caldav_empty_report: cal.caldav_empty_report,
            access_role,
            time_zone: cal.time_zone,
            caldav_timezone: None,
        });
    }
    let mut event_ids: HashMap<String, ()> = HashMap::new();
    let mut events = Vec::with_capacity(raw.events.len());
    for ev in raw.events {
        if event_ids.insert(ev.id.clone(), ()).is_some() {
            return Err(format!("duplicate event id {:?}", ev.id));
        }
        if !calendar_ids.contains_key(&ev.calendar_id) {
            return Err(format!(
                "event {:?} references unknown calendar {:?}",
                ev.id, ev.calendar_id
            ));
        }
        let parent_acct = calendar_accounts
            .get(&ev.calendar_id)
            .expect("calendar existence checked above")
            .clone();
        if let Some(declared) = &ev.account_id {
            if !account_ids.contains_key(declared) {
                return Err(format!(
                    "event {:?}: account_id {declared:?} does not match any declared account",
                    ev.id
                ));
            }
            if declared != &parent_acct {
                return Err(format!(
                    "event {:?}: declared account_id {declared:?} disagrees with calendar's account {parent_acct:?}",
                    ev.id
                ));
            }
        }
        let id = ev.id.clone();
        events.push(authored_event(ev, parent_acct).map_err(|e| format!("event {id:?}: {e}"))?);
    }

    // Contact folders + contacts. Same shape as calendars + events:
    // every contact references a declared folder, ids are unique
    // within their kind.
    let mut contact_folder_accounts: HashMap<String, String> = HashMap::new();
    let mut contact_folders = Vec::with_capacity(raw.contact_folders.len());
    let mut default_contact_folders_by_account = HashMap::new();
    for cf in raw.contact_folders {
        check_contact_folder_id(&cf.id, cf.is_default)?;
        if contact_folder_accounts.contains_key(&cf.id) {
            return Err(format!("duplicate contact_folder id {:?}", cf.id));
        }
        let acct = resolve_account(cf.account_id.as_ref(), "contact_folder", &cf.id)?;
        if let Some(parent) = &cf.parent_folder_id {
            let Some(parent_acct) = contact_folder_accounts.get(parent) else {
                return Err(format!(
                    "contact_folder {:?}: parent_folder_id {parent:?} must name a previously-declared folder",
                    cf.id
                ));
            };
            if parent_acct != &acct {
                return Err(format!(
                    "contact_folder {:?}: account {acct:?} disagrees with parent {parent:?} on account {parent_acct:?}",
                    cf.id
                ));
            }
        }
        if cf.is_default
            && let Some(prev) =
                default_contact_folders_by_account.insert(acct.clone(), cf.id.clone())
        {
            return Err(format!(
                "account {acct:?} has two default contact folders: {prev:?} and {:?}",
                cf.id
            ));
        }
        contact_folder_accounts.insert(cf.id.clone(), acct.clone());
        contact_folders.push(ContactFolder {
            id: cf.id,
            account_id: acct,
            display_name: cf.display_name,
            parent_folder_id: cf.parent_folder_id,
            is_default: cf.is_default,
        });
    }
    let mut contact_ids: HashMap<String, ()> = HashMap::new();
    let mut contacts = Vec::with_capacity(raw.contacts.len());
    for c in raw.contacts {
        if contact_ids.insert(c.id.clone(), ()).is_some() {
            return Err(format!("duplicate contact id {:?}", c.id));
        }
        let parent_acct = contact_folder_accounts
            .get(&c.folder_id)
            .ok_or_else(|| {
                format!(
                    "contact {:?} references unknown folder {:?}",
                    c.id, c.folder_id
                )
            })?
            .clone();
        if let Some(declared) = &c.account_id {
            if !account_ids.contains_key(declared) {
                return Err(format!(
                    "contact {:?}: account_id {declared:?} does not match any declared account",
                    c.id
                ));
            }
            if declared != &parent_acct {
                return Err(format!(
                    "contact {:?}: declared account_id {declared:?} disagrees with folder's account {parent_acct:?}",
                    c.id
                ));
            }
        }
        let id = c.id.clone();
        contacts.push(build_contact(c, parent_acct).map_err(|e| format!("contact {id:?}: {e}"))?);
    }

    // Google People contact groups (`contactGroups/*`). Cross-account
    // like every other resource; the id namespace is the People
    // resource name, distinct from contact folders.
    let mut contact_group_ids: HashMap<String, ()> = HashMap::new();
    let mut contact_groups = Vec::with_capacity(raw.contact_groups.len());
    for g in raw.contact_groups {
        if contact_group_ids.insert(g.id.clone(), ()).is_some() {
            return Err(format!("duplicate contact_group id {:?}", g.id));
        }
        let acct = resolve_account(g.account_id.as_ref(), "contact_group", &g.id)?;
        contact_groups.push(ContactGroup {
            id: g.id,
            account_id: acct,
            name: g.name,
        });
    }

    // Google `otherContacts` (auto-collected addresses). Own id
    // namespace (`otherContacts/*` resource names).
    let mut other_contact_ids: HashMap<String, ()> = HashMap::new();
    let mut other_contacts = Vec::with_capacity(raw.other_contacts.len());
    for c in raw.other_contacts {
        if other_contact_ids.insert(c.id.clone(), ()).is_some() {
            return Err(format!("duplicate other_contact id {:?}", c.id));
        }
        let acct = resolve_account(c.account_id.as_ref(), "other_contact", &c.id)?;
        let emails: Vec<ContactEmail> = c.emails.into_iter().map(ContactEmail::from).collect();
        let phones: Vec<ContactPhone> = c.phones.into_iter().map(ContactPhone::from).collect();
        check_single_primary("emails", emails.iter().map(|e| e.primary))
            .and_then(|()| check_single_primary("phones", phones.iter().map(|p| p.primary)))
            .map_err(|e| format!("other_contact {:?}: {e}", c.id))?;
        other_contacts.push(OtherContact {
            id: c.id,
            account_id: acct,
            display_name: c.display_name,
            emails,
            phones,
        });
    }

    // Google directory (GAL) people. Own id namespace
    // (`people/*` resource names).
    let mut directory_person_ids: HashMap<String, ()> = HashMap::new();
    let mut directory_people = directory_access;
    for p in raw.directory_people {
        if directory_person_ids.insert(p.id.clone(), ()).is_some() {
            return Err(format!("duplicate directory_person id {:?}", p.id));
        }
        let acct = resolve_account(p.account_id.as_ref(), "directory_person", &p.id)?;
        let refused = directory_people.iter().any(|d| {
            matches!(d, DirectoryEntry::Access { account_id, permitted: false } if *account_id == acct)
        });
        if refused {
            return Err(format!(
                "directory_person {:?}: account {acct:?} declares directory = false, so it can hold no directory people",
                p.id
            ));
        }
        let emails: Vec<ContactEmail> = p.emails.into_iter().map(ContactEmail::from).collect();
        let phones: Vec<ContactPhone> = p.phones.into_iter().map(ContactPhone::from).collect();
        let organizations =
            resolve_organizations(p.organizations, p.company, p.job_title, p.department)
                .and_then(|o| {
                    check_single_primary("emails", emails.iter().map(|e| e.primary))?;
                    check_single_primary("phones", phones.iter().map(|p| p.primary))?;
                    Ok(o.unwrap_or_default())
                })
                .map_err(|e| format!("directory_person {:?}: {e}", p.id))?;
        directory_people.push(DirectoryEntry::Person(DirectoryPerson {
            id: p.id,
            account_id: acct,
            display_name: p.display_name,
            emails,
            phones,
            organizations,
        }));
    }

    // Microsoft Graph groups. Cross-account: members reference
    // declared `[[account]]` ids. Distinct id namespace from
    // every other resource type.
    let mut group_ids: HashMap<String, ()> = HashMap::new();
    let mut groups = Vec::with_capacity(raw.groups.len());
    for grp in raw.groups {
        if group_ids.insert(grp.id.clone(), ()).is_some() {
            return Err(format!("duplicate group id {:?}", grp.id));
        }
        // Member ids must each match a declared account; duplicates
        // within one group are rejected so the wire projection of
        // /groups/{id}/members stays a set.
        let mut seen: HashMap<&str, ()> = HashMap::new();
        for m in &grp.members {
            if !account_ids.contains_key(m) {
                return Err(format!(
                    "group {:?}: member {m:?} does not match any declared account",
                    grp.id
                ));
            }
            if seen.insert(m.as_str(), ()).is_some() {
                return Err(format!("group {:?}: duplicate member {m:?}", grp.id));
            }
        }
        groups.push(Group {
            id: grp.id,
            display_name: grp.display_name,
            description: grp.description,
            mail: grp.mail,
            mail_enabled: grp.mail_enabled.unwrap_or(false),
            security_enabled: grp.security_enabled.unwrap_or(false),
            group_types: grp.group_types,
            members: grp.members,
        });
    }

    // IMAP shared-folder ACL grants. Each references an owned mailbox
    // (`mailbox_id`) and a declared account it is shared with
    // (`identifier`). A grant to the mailbox's own account is rejected
    // (the owner holds OWNER_RIGHTS implicitly, so a self-grant is a
    // fixture-authoring mistake); duplicate (mailbox, identifier)
    // pairs are rejected so the GETACL listing stays a set.
    let mailbox_ids: HashMap<&str, &str> = mailboxes
        .iter()
        .map(|m| (m.id.as_str(), m.account_id.as_str()))
        .collect();
    let mut acl_keys: HashMap<(String, String), ()> = HashMap::new();
    let mut acls = Vec::with_capacity(raw.acls.len());
    for a in raw.acls {
        let Some(&owner) = mailbox_ids.get(a.mailbox_id.as_str()) else {
            return Err(format!(
                "acl: mailbox_id {:?} does not match any declared mailbox",
                a.mailbox_id
            ));
        };
        if !account_ids.contains_key(&a.identifier) {
            return Err(format!(
                "acl on {:?}: identifier {:?} does not match any declared account",
                a.mailbox_id, a.identifier
            ));
        }
        if owner == a.identifier {
            return Err(format!(
                "acl on {:?}: identifier {:?} owns the mailbox (owner rights are implicit)",
                a.mailbox_id, a.identifier
            ));
        }
        if acl_keys
            .insert((a.mailbox_id.clone(), a.identifier.clone()), ())
            .is_some()
        {
            return Err(format!(
                "duplicate acl grant on {:?} for {:?}",
                a.mailbox_id, a.identifier
            ));
        }
        let rights = acl_rights(a.rights)
            .map_err(|e| format!("acl on {:?} for {:?}: {e}", a.mailbox_id, a.identifier))?;
        acls.push(AclGrant {
            mailbox_id: a.mailbox_id,
            identifier: a.identifier,
            rights,
        });
    }

    // EWS public folders. Org-wide (no account scope). Own id
    // namespace; `parent_id` (when present) must reference another
    // declared public folder, and a folder cannot parent itself.
    let mut public_folder_ids: HashMap<String, ()> = HashMap::new();
    let mut public_folders = Vec::with_capacity(raw.public_folders.len());
    for pf in raw.public_folders {
        if public_folder_ids.insert(pf.id.clone(), ()).is_some() {
            return Err(format!("duplicate public_folder id {:?}", pf.id));
        }
        reserved_ews_handle("public_folder", &pf.id)?;
        let folder_class = pf
            .folder_class
            .unwrap_or_else(|| DEFAULT_FOLDER_CLASS.to_string());
        if folder_class.trim().is_empty() {
            return Err(format!(
                "public_folder {:?}: folder_class must be non-empty (omit the field for the {DEFAULT_FOLDER_CLASS} default)",
                pf.id
            ));
        }
        public_folders.push(PublicFolder {
            pim_items: Vec::new(),
            id: pf.id,
            display_name: pf.display_name,
            parent_id: pf.parent_id,
            folder_class,
            effective_rights: pf
                .effective_rights
                .map(EffectiveRights::from)
                .unwrap_or_default(),
        });
    }
    for pf in &public_folders {
        if let Some(parent) = &pf.parent_id {
            if parent == &pf.id {
                return Err(format!("public_folder {:?} is its own parent", pf.id));
            }
            if !public_folder_ids.contains_key(parent) {
                return Err(format!(
                    "public_folder {:?}: parent_id {parent:?} does not match any declared public_folder",
                    pf.id
                ));
            }
        }
    }

    // Public-folder items. `folder_id` must reference a declared
    // public folder; own id namespace.
    let mut public_item_ids: HashMap<String, ()> = HashMap::new();
    let mut public_attachment_ids: HashMap<String, ()> = HashMap::new();
    let mut public_items = Vec::with_capacity(raw.public_items.len());
    for it in raw.public_items {
        if public_item_ids.insert(it.id.clone(), ()).is_some() {
            return Err(format!("duplicate public_item id {:?}", it.id));
        }
        reserved_ews_handle("public_item", &it.id)?;
        if !public_folder_ids.contains_key(&it.folder_id) {
            return Err(format!(
                "public_item {:?}: folder_id {:?} does not match any declared public_folder",
                it.id, it.folder_id
            ));
        }
        let date = |name, value: Option<&str>| {
            value
                .map(parse_ts)
                .transpose()
                .map_err(|e| format!("public_item {:?} {name}: {e}", it.id))
        };
        let received_at = date("received_at", it.received_at.as_deref())?;
        let created_at = date("created_at", it.created_at.as_deref())?;
        if received_at.is_none() && created_at.is_none() {
            return Err(format!(
                "public_item {:?}: requires received_at or created_at",
                it.id
            ));
        }
        let article_number = it
            .article_number
            .map(i32::try_from)
            .transpose()
            .map_err(|_| {
                format!(
                    "public_item {:?}: article_number is outside the signed 32-bit range",
                    it.id
                )
            })?;
        let attachments =
            normalize_attachments(it.attachments, files, &format!("public_item {:?}", it.id))?;
        // Attachment blob ids are the EWS `AttachmentId`s, and
        // `GetAttachment` resolves one by id across the whole public
        // tree (a client hands back the id it read, with no folder or
        // item context). So they have to be unique org-wide, not just
        // within their item.
        for att in &attachments {
            if public_attachment_ids
                .insert(att.blob_id.clone(), ())
                .is_some()
            {
                return Err(format!(
                    "public_item {:?}: attachment blob_id {:?} is already used by another public item (EWS AttachmentIds are resolved without item context, so they must be unique across the public tree)",
                    it.id, att.blob_id
                ));
            }
        }
        public_items.push(PublicItem {
            id: it.id,
            folder_id: it.folder_id,
            subject: it.subject,
            from: it.from.into(),
            to: it.to.into_iter().map(Address::from).collect(),
            body_text: it.body_text,
            body_html: it.body_html,
            attachments,
            received_at,
            created_at,
            article_number,
            is_read: it.is_read,
            flagged: it.flagged,
            categories: it.categories,
            revision: 0,
            retired: false,
            message: None,
        });
    }

    public_pim::normalize(
        raw.public_events,
        raw.public_contacts,
        &mut public_folders,
        &public_items,
        &mut public_item_ids,
    )?;

    let send_as_entries = normalize_send_as(raw.send_as, &accounts, &resolve_account)?;

    // Master categories. Flat list per account, ids unique.
    let mut category_ids: HashMap<String, ()> = HashMap::new();
    let mut categories = Vec::with_capacity(raw.categories.len());
    for cat in raw.categories {
        if category_ids.insert(cat.id.clone(), ()).is_some() {
            return Err(format!("duplicate category id {:?}", cat.id));
        }
        let acct = resolve_account(cat.account_id.as_ref(), "category", &cat.id)?;
        categories.push(Category {
            id: cat.id,
            account_id: acct,
            display_name: cat.display_name,
            color: cat.color,
        });
    }

    // Change-script projection. Normalised against the *baseline*
    // mailbox set declared in the same fixture; mailboxes that a
    // later step's `mailbox_create` op introduces are not visible
    // here (matching the Lua loader's snapshot semantics, see
    // `src/lua.rs::read_email_create`).
    let mut change_script: Vec<ChangeStep> = Vec::with_capacity(raw.change_script.len());
    for raw_step in raw.change_script {
        change_script.push(normalize_change_step(
            raw_step,
            &mb_ids,
            &mb_accounts,
            &account_ids,
            files,
        )?);
    }

    // Load-time IMAP UID assignment: each declared email gets its
    // mailbox UIDs in fixture declaration order. The Nth email
    // membership in a given mailbox lands at uid N + 1, matching
    // what the pre-fix filter-then-enumerate path produced for an
    // unmutated fixture (so existing fixtures, tests, and on-the-
    // wire UID values are unchanged at load).
    let mut mailbox_uid_history: std::collections::HashMap<String, Vec<Option<String>>> =
        std::collections::HashMap::new();
    for email in &emails {
        for mb in &email.mailbox_ids {
            mailbox_uid_history
                .entry(mb.clone())
                .or_default()
                .push(Some(email.id.clone()));
        }
    }

    let state_seed = raw.state.unwrap_or_else(|| "fixture-state".to_string());
    // Seed the counter to the larger of (a) the highest declared
    // `mock-X-N` suffix and (b) the loaded resource count. (a) is
    // the strict collision-avoidance guarantee. (b) preserves the
    // pre-fix wire shape: a fixture with two `email-001` /
    // `email-002` declared emails (no `mock-email-` ids) used to
    // mint `mock-email-3` because the old code did `len() + 1`.
    // Tests pin that value, so the counter starts at len when no
    // mock-prefixed declarations beat it.
    let synthetic_event_seq =
        max_mock_seq(events.iter().map(|e| e.id.as_str()), "mock-event-").max(events.len() as u64);
    let synthetic_email_seq =
        max_mock_seq(emails.iter().map(|e| e.id.as_str()), "mock-email-").max(emails.len() as u64);
    let synthetic_category_seq =
        max_mock_seq(categories.iter().map(|c| c.id.as_str()), "mock-category-")
            .max(categories.len() as u64);
    let synthetic_contact_seq =
        max_mock_seq(contacts.iter().map(|c| c.id.as_str()), "mock-contact-")
            .max(contacts.len() as u64);
    let synthetic_mailbox_seq =
        max_mock_seq(mailboxes.iter().map(|m| m.id.as_str()), "mock-mailbox-")
            .max(mailboxes.len() as u64);
    let mut fixture = Fixture {
        observed: Observed::default(),
        name: raw.name,
        quirks,
        imap: raw.imap,
        // Stamped by the loader that owns the source bytes; normalize
        // only ever sees the parsed `RawFixture`.
        identity: FixtureIdentity::default(),
        reset_epoch: 0,
        calendar_delta: crate::delta_rounds::DeltaStore::default(),
        state_seed,
        accounts,
        mailboxes,
        emails,
        oauth,
        jmap: raw.jmap,
        caldav,
        smtp,
        announce,
        discovery,
        downloads,
        calendars,
        events,
        contact_folders,
        contacts,
        contact_groups,
        other_contacts,
        directory_people,
        categories,
        groups,
        acls,
        public_folders,
        public_items,
        send_as: send_as_entries,
        account_logs: AccountLogs::default(),
        change_script,
        mailbox_uid_history,
        synthetic_event_seq,
        synthetic_email_seq,
        synthetic_category_seq,
        synthetic_contact_seq,
        synthetic_mailbox_seq,
        uploaded_blobs: BTreeMap::new(),
        gmail_labels: BTreeMap::new(),
        replaced_email_ids: BTreeSet::new(),
    };
    let ids: Vec<String> = fixture.emails.iter().map(|e| e.id.clone()).collect();
    fixture.gmail_register_keywords(ids.iter());
    // Record where every loaded mailbox lives so a later delete (or
    // rename away) knows which path it vacated. See
    // `MailboxIncarnations`.
    fixture.observe_mailbox_paths();
    fixture.observe_all();
    Ok(fixture)
}

/// Normalise the raw `[discovery."prefix"]` map into the typed
/// `DiscoveryConfig`. Validation is intentionally light: prefixes
/// must be non-empty and free of surrounding slashes (so the
/// runtime lookup against the URL-derived prefix is a plain
/// string compare); per-doc shape is otherwise pass-through
/// since negative tests rely on staging deliberately-broken
/// docs (issuer mismatch, http:// href, malformed JRD).
fn normalize_discovery(
    raw: std::collections::BTreeMap<String, RawDiscoveryEntry>,
) -> Result<DiscoveryConfig, String> {
    let mut entries = Vec::with_capacity(raw.len());
    for (prefix, entry) in raw {
        if prefix.is_empty() {
            return Err("discovery prefix must be non-empty".to_string());
        }
        if prefix.starts_with('/') || prefix.ends_with('/') {
            return Err(format!(
                "discovery prefix {prefix:?} must not start or end with '/'"
            ));
        }
        let webfinger = entry.webfinger.map(|w| WebFingerDoc {
            links: w
                .links
                .into_iter()
                .map(|l| WebFingerLink {
                    rel: l.rel,
                    href: l.href,
                })
                .collect(),
            raw_body: w.raw_body,
            raw_content_type: w.raw_content_type,
        });
        let oidc = entry.oidc.map(|o| OidcDoc {
            issuer: o.issuer,
            authorization_endpoint: o.authorization_endpoint,
            token_endpoint: o.token_endpoint,
            userinfo_endpoint: o.userinfo_endpoint,
            scopes_supported: o.scopes_supported,
            code_challenge_methods_supported: o.code_challenge_methods_supported,
            token_endpoint_auth_methods_supported: o.token_endpoint_auth_methods_supported,
            raw_body: o.raw_body,
            raw_content_type: o.raw_content_type,
        });
        let autoconfig = entry.autoconfig.map(|a| AutoconfigDoc {
            raw_body: a.raw_body,
            raw_content_type: a.raw_content_type,
        });
        entries.push(DiscoveryEntry {
            prefix,
            webfinger,
            oidc,
            autoconfig,
        });
    }
    Ok(DiscoveryConfig {
        entries,
        autodiscover_redirects: Vec::new(),
    })
}

/// Highest `<prefix>N` suffix value seen across `ids`. Used at
/// load time to seed `synthetic_event_seq` / `synthetic_email_seq`
/// so the first synthesized id is strictly greater than any
/// pre-declared one. Ids that don't match the prefix or have a
/// non-numeric suffix are ignored.
fn max_mock_seq<'a, I: Iterator<Item = &'a str>>(ids: I, prefix: &str) -> u64 {
    ids.filter_map(|id| id.strip_prefix(prefix))
        .filter_map(|n| n.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

/// Build an `EmailUpdate` op from the (id, keywords?, mailbox_ids?)
/// tuple both authoring paths produce. Centralises the JMAP patch
/// shape (`keywords` / `mailboxIds` as `{flag-or-id: true}` maps);
/// callers that need a per-entry error context wrap the returned
/// error with their own framing.
pub(crate) fn email_update_op(
    id: String,
    keywords: Option<Vec<String>>,
    mailbox_ids: Option<Vec<String>>,
) -> Result<ChangeOp, &'static str> {
    let mut patch = serde_json::Map::new();
    if let Some(kw) = keywords {
        patch.insert("keywords".into(), bool_map(kw));
    }
    if let Some(mids) = mailbox_ids {
        patch.insert("mailboxIds".into(), bool_map(mids));
    }
    if patch.is_empty() {
        return Err("at least one of keywords / mailbox_ids must be set");
    }
    Ok(ChangeOp::EmailUpdate {
        id,
        patch: serde_json::Value::Object(patch),
    })
}

/// Build an `EmailReaction` op from the `{ id, reaction_type?,
/// reaction_count?, clear? }` tuple both authoring paths produce.
/// Rejects the two shapes that would be author confusion rather than
/// intent: a clear that also names values, and an entry that names
/// nothing at all (a no-op step is a script bug).
pub(crate) fn email_reaction_op(
    id: String,
    reaction_type: Option<String>,
    reaction_count: Option<i64>,
    clear: bool,
) -> Result<ChangeOp, &'static str> {
    if clear && (reaction_type.is_some() || reaction_count.is_some()) {
        return Err("clear is mutually exclusive with reaction_type / reaction_count");
    }
    if !clear && reaction_type.is_none() && reaction_count.is_none() {
        return Err("at least one of reaction_type / reaction_count / clear must be set");
    }
    if let Some(t) = &reaction_type
        && t.is_empty()
    {
        return Err("reaction_type must be non-empty (use clear = true to remove it)");
    }
    if let Some(c) = reaction_count
        && c < 0
    {
        return Err("reaction_count must be >= 0");
    }
    Ok(ChangeOp::EmailReaction {
        id,
        reaction_type,
        reaction_count,
        clear,
    })
}

/// Whether `ids` names any entry twice.
fn has_duplicate(ids: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    !ids.iter().all(|id| seen.insert(id.as_str()))
}

/// Build an `EmailMove` op. Empty `mailbox_ids` is rejected (a move
/// to nowhere would orphan the email), and so is a repeated entry
/// (one email would hold two UID slots in that mailbox).
pub(crate) fn email_move_op(
    id: String,
    mailbox_ids: Vec<String>,
) -> Result<ChangeOp, &'static str> {
    if mailbox_ids.is_empty() {
        return Err("mailbox_ids must be non-empty");
    }
    if has_duplicate(&mailbox_ids) {
        return Err("mailbox_ids must not repeat a mailbox");
    }
    Ok(ChangeOp::EmailMove { id, mailbox_ids })
}

fn check_mailbox_id(mailbox: &RawMailbox) -> Result<(), String> {
    // A mailbox id occupies a Graph path segment and must also be usable
    // as a JMAP id and as the payload of an Exchange handle.
    if mailbox.id.is_empty() {
        return Err("mailbox id must be non-empty".into());
    }
    Ok(())
}

impl FixtureQuirks {
    fn check_sort_order(self, id: &str, order: Option<i64>) -> Result<(), String> {
        let max = Mailbox::MAX_SORT_ORDER;
        if !self.out_of_range_sort_order
            && let Some(order) = order
            && !(0..=max).contains(&order)
        {
            return Err(format!(
                "mailbox {id:?}: sort_order must be between 0 and {max}, got {order}"
            ));
        }
        Ok(())
    }
}

/// Build a `MailboxCreate` op. Role string is parsed into the
/// canonical [`Role`] enum if present.
pub(crate) fn mailbox_create_op(raw: RawMailbox) -> Result<ChangeOp, String> {
    check_mailbox_id(&raw)?;
    if raw.account_id.as_deref() == Some("") {
        return Err(format!(
            "mailbox {:?}: account_id must be non-empty",
            raw.id
        ));
    }
    let role = raw.role.as_deref().map(Role::parse).transpose()?;
    Ok(ChangeOp::MailboxCreate(Box::new(Mailbox {
        id: raw.id,
        // Resolve an omitted owner at apply time, when the parent
        // (possibly created earlier in the same step) is known.
        account_id: raw.account_id.unwrap_or_default(),
        name: raw.name,
        role,
        parent_id: raw.parent_id,
        sort_order: raw.sort_order,
        is_subscribed: raw.is_subscribed.unwrap_or(true),
    })))
}

/// Build a `MailboxUpdate` op from the JMAP-shape patch fields.
/// Field names follow `Mailbox/set` wire convention (camelCase) so
/// the produced patch routes through the same `apply_mailbox_patch`
/// the JMAP `Mailbox/set` mutator uses.
pub(crate) fn mailbox_update_op(
    id: String,
    name: Option<String>,
    parent_id: Option<String>,
    sort_order: Option<i64>,
    role: Option<String>,
    is_subscribed: Option<bool>,
) -> Result<ChangeOp, &'static str> {
    let mut patch = serde_json::Map::new();
    if let Some(name) = name {
        patch.insert("name".into(), serde_json::Value::String(name));
    }
    if let Some(p) = parent_id {
        patch.insert("parentId".into(), serde_json::Value::String(p));
    }
    if let Some(s) = sort_order {
        patch.insert(
            "sortOrder".into(),
            serde_json::Value::Number(serde_json::Number::from(s)),
        );
    }
    if let Some(r) = role {
        patch.insert("role".into(), serde_json::Value::String(r));
    }
    if let Some(b) = is_subscribed {
        patch.insert("isSubscribed".into(), serde_json::Value::Bool(b));
    }
    if patch.is_empty() {
        return Err("at least one field must be set");
    }
    Ok(ChangeOp::MailboxUpdate {
        id,
        patch: serde_json::Value::Object(patch),
    })
}

/// Build an `EventCreate` op. Parses RFC 3339 start / end timestamps;
/// the resulting `Event` carries the live fixture's organizer /
/// attendee / location semantics.
pub(crate) fn event_create_op(raw: RawEvent) -> Result<ChangeOp, String> {
    let id_for_msg = raw.id.clone();
    // See `mailbox_create_op` for the empty-string account semantics.
    let account_id = raw.account_id.clone().unwrap_or_default();
    let event = authored_event(raw, account_id).map_err(|e| format!("{id_for_msg:?}: {e}"))?;
    Ok(ChangeOp::EventCreate(Box::new(event)))
}

/// Whether an authored timestamp's seconds carry a nonzero fraction, read
/// from the written digits (every one of them: the parser keeps only
/// nine, so `.0000000001` would otherwise pass as a whole second).
fn authored_fraction(s: &str) -> bool {
    let Some((_, time)) = s.split_once('T') else {
        return false;
    };
    let Some((_, fraction)) = time.split_once('.') else {
        return false;
    };
    fraction
        .bytes()
        .take_while(u8::is_ascii_digit)
        .any(|b| b != b'0')
}

/// Build one AUTHORED event (a static `[[event]]` or a change-script
/// `event_create`): the zone anchors every projection and the authored
/// times are its wall clock, converted once here
/// ([`authored_event_instant`]); exactly one of `end` and `duration`; a
/// recurring start and every exclusion written on a whole second BEFORE
/// the authored parser drops the fraction (a dropped fraction would
/// silently exclude a real whole-second occurrence); then
/// [`Event::check_stored`].
fn authored_event(raw: RawEvent, account_id: String) -> Result<Event, String> {
    check_resource_id("event", &raw.id)?;
    let time_zone = if raw.is_all_day {
        // An all-day event's zone frames its dates for Graph
        // (`Event::time_zone`); an explicit UTC is kept as written.
        match raw.time_zone {
            Some(z) => {
                crate::timeutil::resolve_zone(&z, crate::timeutil::ZoneIds::Iana)
                    .ok_or_else(|| format!("time_zone {z:?} is not a known IANA time zone id"))?;
                Some(z)
            }
            None => None,
        }
    } else {
        authored_zone(raw.time_zone)?
    };
    // Authored parsing drops fractions, so they are judged lexically.
    let recurs = raw.recurrence_rule.is_some() || !raw.recurrence_rdates.is_empty();
    if recurs && authored_fraction(&raw.start) {
        return Err("a recurring event must start on a whole second".into());
    }
    if raw.recurrence_exdates.iter().any(|s| authored_fraction(s)) {
        return Err("an exclusion must name a whole second".into());
    }
    if raw.recurrence_rdates.iter().any(|s| authored_fraction(s)) {
        return Err("an inclusion must name a whole second".into());
    }
    let instant = |s: &str, what: &str| {
        parse_ts(s)
            .and_then(|ts| authored_event_instant(ts, time_zone.as_deref(), raw.is_all_day))
            .map_err(|e| format!("{what}: {e}"))
    };
    let start = instant(&raw.start, "start")?;
    let mut recurrence_exdates: Vec<Timestamp> = Vec::with_capacity(raw.recurrence_exdates.len());
    for s in &raw.recurrence_exdates {
        recurrence_exdates.push(parse_ts(s).map_err(|e| format!("recurrence_exdates: {e}"))?);
    }
    let mut recurrence_rdates: Vec<Timestamp> = Vec::with_capacity(raw.recurrence_rdates.len());
    for s in &raw.recurrence_rdates {
        recurrence_rdates.push(parse_ts(s).map_err(|e| format!("recurrence_rdates: {e}"))?);
    }
    recurrence_rdates.sort_unstable();
    recurrence_rdates.dedup();
    let mut event = Event {
        id: raw.id,
        account_id,
        calendar_id: raw.calendar_id,
        status: raw.status,
        availability: raw.availability,
        privacy: raw.privacy,
        subject: raw.subject,
        body_preview: raw.body_preview,
        body_text: raw.body_text,
        start,
        end: start,
        location: raw.location,
        participants: join_organizer(
            raw.attendees
                .into_iter()
                .map(EventParticipant::try_from)
                .collect::<Result<_, _>>()?,
            raw.organizer
                .map(|row| row.into_participant(true))
                .transpose()?,
        ),
        is_all_day: raw.is_all_day,
        recurrence_rule: raw.recurrence_rule,
        recurrence_exdates,
        recurrence_rdates,
        time_zone: time_zone.clone(),
        duration: None,
        written_start: None,
        start_spelling: Default::default(),
        end_spelling: Default::default(),
        reminders: raw
            .reminders
            .into_iter()
            .map(Reminder::try_from)
            .collect::<Result<_, _>>()?,
        raw_ical: raw.raw_ical,
        overrides: BTreeMap::new(),
    };
    match (raw.end, raw.duration) {
        (Some(end), None) => event.end = instant(&end, "end")?,
        (None, Some(d)) => {
            let d = crate::recurrence::Nominal::parse(&d)
                .ok_or_else(|| format!("duration {d:?} is not an RFC 5545 duration"))?;
            if event.is_all_day && !d.is_whole_days() {
                return Err("an all-day event's duration must be whole days".into());
            }
            event.duration = Some(d);
            event
                .recompute_end()
                .ok_or("duration reaches out of range")?;
        }
        (Some(_), Some(_)) => return Err("give either end or duration, not both".into()),
        (None, None) => return Err("missing end (or duration)".into()),
    }
    event.check_stored()?;
    replace_authored_occurrence_edits(&mut event, &raw.occurrence_edits)?;
    Ok(event)
}

/// A supplied list replaces the authored edits. Existing exclusions
/// remain unless the series itself changes.
pub(crate) fn replace_authored_occurrence_edits(
    event: &mut Event,
    edits: &[RawOccurrenceEdit],
) -> Result<(), String> {
    use crate::recurrence::{EventOverride, Nominal, OverrideEnd, Series, Stamp};
    let series = Series::of(event).slots_only();
    let mut overrides = BTreeMap::new();
    let nullable = |value: &Option<String>, clear: bool, field: &str| match (value, clear) {
        (Some(_), true) => Err(format!(
            "cannot set and clear {field} in one occurrence edit"
        )),
        (_, true) => Ok(Some(None)),
        _ => Ok(value.clone().map(Some)),
    };
    for raw in edits {
        if !series.recurs() || authored_fraction(&raw.slot) {
            return Err(format!(
                "occurrence edit slot {:?} needs a recurring event and a whole second",
                raw.slot
            ));
        }
        let at = parse_ts(&raw.slot)?;
        let stamp = if event.is_all_day
            && crate::timeutil::civil_utc(at).time() == jiff::civil::Time::midnight()
        {
            Stamp::Date(crate::timeutil::civil_utc(at).date())
        } else {
            Stamp::Utc(at)
        };
        if !series.slot_at(&stamp).is_some_and(|slot| !slot.excluded) {
            return Err(format!(
                "occurrence edit slot {:?} is absent or excluded",
                raw.slot
            ));
        }
        let instant = |value: &str| -> Result<Timestamp, String> {
            let at = authored_event_instant(
                parse_ts(value)?,
                event.time_zone.as_deref(),
                event.is_all_day,
            )?;
            if event.is_all_day && at.as_second().rem_euclid(86_400) != 0 {
                return Err("all-day occurrence times must be midnight labels".into());
            }
            Ok(at)
        };
        let end = match (&raw.end, &raw.duration) {
            (Some(_), Some(_)) => {
                return Err("give either end or duration for the occurrence edit".into());
            }
            (Some(value), None) => Some(OverrideEnd::Instant(instant(value)?, Default::default())),
            (None, Some(value)) => Some(OverrideEnd::Duration(
                Nominal::parse(value)
                    .filter(|d| !event.is_all_day || d.is_whole_days())
                    .ok_or("invalid occurrence edit duration")?,
            )),
            (None, None) => None,
        };
        let edit = EventOverride {
            start: raw.start.as_deref().map(instant).transpose()?,
            end,
            status: raw.status,
            subject: raw.subject.clone(),
            location: nullable(&raw.location, raw.clear_location, "location")?,
            body_text: nullable(&raw.body_text, raw.clear_body_text, "body_text")?,
            participants: raw
                .attendees
                .clone()
                .map(|rows| {
                    let attendees = rows
                        .into_iter()
                        .map(EventParticipant::try_from)
                        .collect::<Result<_, _>>()?;
                    Ok::<_, String>(join_organizer(attendees, event.organizer().cloned()))
                })
                .transpose()?,
            reminders: raw
                .reminders
                .clone()
                .map(|rows| {
                    rows.into_iter()
                        .map(Reminder::try_from)
                        .collect::<Result<_, _>>()
                })
                .transpose()?,
            ..Default::default()
        };
        if edit.is_empty() || overrides.insert(stamp, edit).is_some() {
            return Err(format!(
                "empty or duplicate occurrence edit for {:?}",
                raw.slot
            ));
        }
    }
    event.overrides = overrides;
    let before = event.clone();
    event.settle_overrides(&before)
}

/// Build an `EventUpdate` op. Field names follow the change-script
/// projection (snake_case `body_text`, plain RFC 3339 `start` / `end`
/// strings rather than the Graph nested `start.dateTime` form).
pub(crate) fn event_update_op(update: RawEventUpdate) -> Result<ChangeOp, &'static str> {
    let mut patch = serde_json::Map::new();
    if let Some(s) = update.subject {
        patch.insert("subject".into(), serde_json::Value::String(s));
    }
    if let Some(s) = update.start {
        patch.insert("start".into(), serde_json::Value::String(s));
    }
    if let Some(s) = update.end {
        patch.insert("end".into(), serde_json::Value::String(s));
    }
    if let Some(s) = update.location {
        patch.insert("location".into(), serde_json::Value::String(s));
    }
    if let Some(s) = update.body_text {
        patch.insert("body_text".into(), serde_json::Value::String(s));
    }
    if let Some(status) = update.status {
        patch.insert(
            "status".into(),
            serde_json::Value::String(status.as_str().into()),
        );
    }
    if patch.is_empty() && update.occurrence_edits.is_none() {
        return Err("at least one field must be set");
    }
    Ok(ChangeOp::EventUpdate {
        id: update.id,
        patch: serde_json::Value::Object(patch),
        occurrence_edits: update.occurrence_edits,
    })
}

/// Build an `AclGrant` op. `rights` defaults to
/// [`DEFAULT_SHARED_RIGHTS`], matching the static `[[acl]]` loader.
/// Cross-reference validation (mailbox exists, identifier is a
/// declared account, identifier is not the owner) happens at apply
/// time, not load time, so a step can share a mailbox an earlier op
/// in the same step created.
pub(crate) fn acl_grant_op(raw: RawAcl) -> Result<ChangeOp, &'static str> {
    if raw.mailbox_id.is_empty() {
        return Err("mailbox_id must be non-empty");
    }
    if raw.identifier.is_empty() {
        return Err("identifier must be non-empty");
    }
    let rights = acl_rights(raw.rights)?;
    Ok(ChangeOp::AclGrant {
        mailbox_id: raw.mailbox_id,
        identifier: raw.identifier,
        rights,
    })
}

fn acl_rights(rights: Option<String>) -> Result<String, &'static str> {
    let rights = rights.unwrap_or_else(|| DEFAULT_SHARED_RIGHTS.to_string());
    if rights.is_empty() || !rights.chars().all(|right| OWNER_RIGHTS.contains(right)) {
        return Err("rights must be non-empty and contain only lrswipkxtea");
    }
    Ok(rights)
}

/// Build an `AclRevoke` op.
pub(crate) fn acl_revoke_op(raw: RawAclRevoke) -> Result<ChangeOp, &'static str> {
    if raw.mailbox_id.is_empty() {
        return Err("mailbox_id must be non-empty");
    }
    if raw.identifier.is_empty() {
        return Err("identifier must be non-empty");
    }
    Ok(ChangeOp::AclRevoke {
        mailbox_id: raw.mailbox_id,
        identifier: raw.identifier,
    })
}

/// Build a `ContactFolderCreate` op.
pub(crate) fn contact_folder_create_op(raw: RawContactFolder) -> ChangeOp {
    ChangeOp::ContactFolderCreate(Box::new(ContactFolder {
        id: raw.id,
        account_id: raw.account_id.unwrap_or_default(),
        display_name: raw.display_name,
        parent_folder_id: raw.parent_folder_id,
        is_default: raw.is_default,
    }))
}

/// Build a `ContactFolderUpdate` op. Field names are snake_case
/// (no JMAP wire equivalent).
pub(crate) fn contact_folder_update_op(
    id: String,
    display_name: Option<String>,
    parent_folder_id: Option<String>,
    clear_parent_folder_id: bool,
) -> Result<ChangeOp, &'static str> {
    let mut patch = serde_json::Map::new();
    if let Some(n) = display_name {
        patch.insert("display_name".into(), serde_json::Value::String(n));
    }
    match (parent_folder_id, clear_parent_folder_id) {
        (Some(_), true) => return Err("give either parent_folder_id or clear_parent_folder_id"),
        (Some(parent), false) => {
            patch.insert("parent_folder_id".into(), serde_json::Value::String(parent));
        }
        (None, true) => {
            patch.insert("parent_folder_id".into(), serde_json::Value::Null);
        }
        (None, false) => {}
    }
    if patch.is_empty() {
        return Err("at least one field must be set");
    }
    Ok(ChangeOp::ContactFolderUpdate {
        id,
        patch: serde_json::Value::Object(patch),
    })
}

/// Build a canonical [`Contact`] from its authoring form: the
/// organization sugar resolved, the photo decoded, the preference
/// invariant checked. Shared by the fixture loader and the change-script
/// `contact_create` op, so both accept and refuse the same contacts.
pub(crate) fn build_contact(raw: RawContact, account_id: String) -> Result<Contact, String> {
    check_resource_id("contact", &raw.id)?;
    let organizations = resolve_organizations(
        raw.organizations,
        raw.company,
        raw.job_title,
        raw.department,
    )?
    .unwrap_or_default();
    let photo = raw.photo.map(RawContactPhoto::resolve).transpose()?;
    let contact = Contact {
        id: raw.id,
        created_at: raw
            .created_at
            .as_deref()
            .map(crate::timeutil::parse_authored)
            .transpose()
            .map_err(|err| format!("created_at: {err}"))?,
        updated_at: raw
            .updated_at
            .as_deref()
            .map(crate::timeutil::parse_authored)
            .transpose()
            .map_err(|err| format!("updated_at: {err}"))?,
        account_id,
        folder_id: raw.folder_id,
        display_name: raw.display_name,
        name_parts: None,
        emails: raw.emails.into_iter().map(ContactEmail::from).collect(),
        phones: raw.phones.into_iter().map(ContactPhone::from).collect(),
        organizations,
        addresses: raw.addresses,
        notes: raw.notes,
        photo,
        groups: raw.groups,
        malformed_vcard: raw.malformed_vcard,
        vcard: VCardResidue::default(),
    };
    contact.check_preferences()?;
    Ok(contact)
}

/// Build a `ContactCreate` op. The account stays empty (resolved from
/// the folder at apply time) unless the script names one.
pub(crate) fn contact_create_op(raw: RawContact) -> Result<ChangeOp, String> {
    let account = raw.account_id.clone().unwrap_or_default();
    let id = raw.id.clone();
    build_contact(raw, account)
        .map(|c| ChangeOp::ContactCreate(Box::new(c)))
        .map_err(|e| format!("contact_create {id:?}: {e}"))
}

/// Full-replace / set fields for a change-script `contact_update`.
/// Every field is optional: `None` leaves the target untouched;
/// `Some` sets (or replaces) it. `company` / `job_title` /
/// `department` set the first organization's fields (creating it when
/// the contact has none) and may not ride with `organizations`.
#[derive(Debug, Default)]
pub(crate) struct ContactUpdateFields {
    pub updated_at: Option<Option<Timestamp>>,
    pub display_name: Option<String>,
    pub folder_id: Option<String>,
    pub emails: Option<Vec<ContactEmail>>,
    pub phones: Option<Vec<ContactPhone>>,
    pub organizations: Option<Vec<ContactOrganization>>,
    pub company: Option<String>,
    pub job_title: Option<String>,
    pub department: Option<String>,
    pub addresses: Option<Vec<ContactAddress>>,
    pub notes: Option<String>,
    /// `Some(None)` removes the photo.
    pub photo: Option<Option<ContactPhoto>>,
}

impl ContactUpdateFields {
    /// Lift the authoring form (TOML `contact_update`, Lua) into the
    /// typed update.
    pub(crate) fn from_raw(u: RawContactUpdate) -> Result<Self, String> {
        let photo = match (u.photo, u.clear_photo) {
            (Some(_), true) => return Err("give either `photo` or `clear_photo`, not both".into()),
            (Some(p), false) => Some(Some(p.resolve()?)),
            (None, true) => Some(None),
            (None, false) => None,
        };
        let updated_at = match (u.updated_at, u.clear_updated_at) {
            (Some(_), true) => {
                return Err("give either updated_at or clear_updated_at, not both".into());
            }
            (Some(date), false) => Some(Some(
                crate::timeutil::parse_authored(&date)
                    .map_err(|err| format!("updated_at: {err}"))?,
            )),
            (None, true) => Some(None),
            (None, false) => None,
        };
        Ok(Self {
            updated_at,
            display_name: u.display_name,
            folder_id: u.folder_id,
            emails: u
                .emails
                .map(|v| v.into_iter().map(ContactEmail::from).collect()),
            phones: u
                .phones
                .map(|v| v.into_iter().map(ContactPhone::from).collect()),
            organizations: u.organizations,
            company: u.company,
            job_title: u.job_title,
            department: u.department,
            addresses: u.addresses,
            notes: u.notes,
            photo,
        })
    }
}

/// Build a `ContactUpdate` op. Each `Some` field is a full-replace /
/// set projection carried in the snake_case patch shape
/// [`apply_contact_patch`] consumes.
pub(crate) fn contact_update_op(id: String, f: ContactUpdateFields) -> Result<ChangeOp, String> {
    use serde_json::{Value, json};
    if f.organizations.is_some()
        && (f.company.is_some() || f.job_title.is_some() || f.department.is_some())
    {
        return Err(
            "give either `organizations` or `company` / `job_title` / `department`, not both"
                .into(),
        );
    }
    let mut patch = serde_json::Map::new();
    let mut put = |k: &str, v: Value| {
        patch.insert(k.into(), v);
    };
    if let Some(v) = f.display_name {
        put("display_name", Value::String(v));
    }
    if let Some(v) = f.folder_id {
        put("folder_id", Value::String(v));
    }
    if let Some(date) = f.updated_at {
        put(
            "updated_at",
            date.map_or(Value::Null, |date| Value::String(date.to_string())),
        );
    }
    if let Some(v) = f.emails {
        put("emails", json!(v));
    }
    if let Some(v) = f.phones {
        put("phones", json!(v));
    }
    if let Some(v) = f.organizations {
        put("organizations", json!(v));
    }
    for (k, v) in [
        ("company", f.company),
        ("job_title", f.job_title),
        ("department", f.department),
        ("notes", f.notes),
    ] {
        if let Some(v) = v {
            put(k, Value::String(v));
        }
    }
    if let Some(v) = f.addresses {
        put("addresses", json!(v));
    }
    if let Some(p) = f.photo {
        put(
            "photo",
            p.map_or(Value::Null, |p| json!({ "uri": p.uri() })),
        );
    }
    if patch.is_empty() {
        return Err("at least one field must be set".into());
    }
    Ok(ChangeOp::ContactUpdate {
        id,
        patch: Value::Object(patch),
    })
}

/// JMAP-shape `{key: true}` map for a `Vec<String>` of keywords or
/// mailbox ids. Both `Email/set` (apply layer) and the change-script
/// patch builders consume this shape.
fn bool_map(keys: Vec<String>) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for k in keys {
        m.insert(k, serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(m)
}

// ── Patch appliers (change-script side) ─────────────────────────────
//
// These operate on canonical fixture types (`Contact`,
// `ContactFolder`, `Event`) using the snake_case patch shape the
// change-script projection emits. The JMAP wire-shape patches
// (`apply_email_patch`, `apply_mailbox_patch`) live in `src/jmap.rs`
// next to `Email/set` / `Mailbox/set`; the Graph wire-shape event
// patch (`graph::calendar::apply_event_patch`) decodes Graph's
// nested `start.dateTime` / `end.dateTime` form. The change-script
// path keeps its own helper here because flat RFC3339 strings are
// the projection ratatoskr's harness drives via TOML / Lua.

/// Apply a snake_case patch (`display_name`, `parent_folder_id`)
/// to a [`ContactFolder`]. Used by change-script
/// `contact_folder_update` ops.
pub(crate) fn apply_contact_folder_patch(
    folder: &mut ContactFolder,
    patch: &serde_json::Value,
) -> Result<(), String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "patch must be an object".to_string())?;
    for (k, v) in obj {
        match k.as_str() {
            "display_name" => {
                folder.display_name = v
                    .as_str()
                    .ok_or_else(|| "display_name must be a string".to_string())?
                    .to_string();
            }
            "parent_folder_id" => {
                folder.parent_folder_id = match v {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.clone()),
                    _ => return Err("parent_folder_id must be a string or null".to_string()),
                };
            }
            other => return Err(format!("unknown patch field {other:?}")),
        }
    }
    Ok(())
}

/// Apply a snake_case patch (`display_name`, `folder_id`, `emails`)
/// to a [`Contact`]. `folder_id` updates that change the value are
/// rejected: cross-folder moves can't be expressed as a single
/// update because the source-folder `contacts/delta` walk filters
/// by current `folder_id` and would never see the moved contact.
/// Real Microsoft Graph doesn't expose `folder_id` as a writable
/// property either; clients destroy + create.
/// Decode a snake_case scalar patch value: a JSON string sets the
/// field, `null` clears it to `None`, anything else is an error.
fn string_or_null(v: &serde_json::Value, field: &str) -> Result<Option<String>, String> {
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => Ok(Some(s.clone())),
        _ => Err(format!("{field} must be a string or null")),
    }
}

pub(crate) fn apply_contact_patch(
    before: &Contact,
    patch: &serde_json::Value,
    folders: &[ContactFolder],
) -> Result<Contact, String> {
    fn list<T: serde::de::DeserializeOwned>(
        v: &serde_json::Value,
        field: &str,
    ) -> Result<T, String> {
        serde_json::from_value(v.clone()).map_err(|e| format!("{field}: {e}"))
    }
    let obj = patch
        .as_object()
        .ok_or_else(|| "patch must be an object".to_string())?;
    let mut contact = before.clone();
    let mut revision = None;
    for (k, v) in obj {
        match k.as_str() {
            "updated_at" => {
                revision = Some(
                    string_or_null(v, k)?
                        .as_deref()
                        .map(crate::timeutil::parse_utc_date)
                        .transpose()
                        .map_err(|err| format!("updated_at: {err}"))?,
                );
            }
            "display_name" => contact.display_name = string_or_null(v, "display_name")?,
            "folder_id" => {
                let id = v
                    .as_str()
                    .ok_or_else(|| "folder_id must be a string".to_string())?;
                if !folders.iter().any(|f| f.id == id) {
                    return Err(format!("folder_id {id:?} not in fixture"));
                }
                if id != contact.folder_id {
                    return Err(format!(
                        "folder_id update from {old:?} to {new:?} not supported - issue contact_destroy + contact_create instead",
                        old = contact.folder_id,
                        new = id,
                    ));
                }
            }
            "emails" => contact.emails = list(v, "emails")?,
            "phones" => contact.phones = list(v, "phones")?,
            "organizations" => contact.organizations = list(v, "organizations")?,
            "addresses" => contact.addresses = list(v, "addresses")?,
            "company" | "job_title" | "department" => {
                let value = string_or_null(v, k)?;
                if contact.organizations.is_empty() {
                    contact.organizations.push(ContactOrganization::default());
                }
                let org = &mut contact.organizations[0];
                match k.as_str() {
                    "company" => org.name = value,
                    "job_title" => org.title = value,
                    _ => org.department = value,
                }
            }
            "notes" => contact.notes = string_or_null(v, "notes")?,
            "photo" => {
                contact.photo = match v {
                    serde_json::Value::Null => None,
                    _ => Some(ContactPhoto::from_uri(
                        v.get("uri")
                            .and_then(serde_json::Value::as_str)
                            .ok_or("photo must be { uri } or null")?,
                    )?),
                };
            }
            other => return Err(format!("unknown patch field {other:?}")),
        }
    }
    contact.settle_revision(before, revision);
    contact.check_preferences()?;
    Ok(contact)
}

/// Apply a flat-RFC3339 patch (`subject`, `start`, `end`,
/// `location`, `body_text`) to an [`Event`]. Mirrors the keys the
/// change-script `event_update` builder emits. Distinct from
/// `graph::calendar::apply_event_patch` which decodes Graph's
/// nested `start.dateTime` shape.
pub(crate) fn apply_change_event_patch(
    event: &mut Event,
    patch: &serde_json::Value,
) -> Result<(), String> {
    let obj = patch
        .as_object()
        .ok_or_else(|| "patch must be an object".to_string())?;
    let before = event.clone();
    let mut start_moved = false;
    let mut end_written = false;
    for (k, v) in obj {
        match k.as_str() {
            "status" => {
                event.status = Some(
                    v.as_str()
                        .and_then(EventStatus::parse)
                        .ok_or("status must be confirmed, tentative or cancelled")?,
                );
            }
            "subject" => {
                event.subject = v
                    .as_str()
                    .ok_or_else(|| "subject must be a string".to_string())?
                    .to_string();
            }
            "start" => {
                let s = v
                    .as_str()
                    .ok_or_else(|| "start must be an RFC3339 string".to_string())?;
                if event.recurs() && authored_fraction(s) {
                    return Err("a recurring event must start on a whole second".into());
                }
                // Authored in the LIVE event's zone, read at apply time;
                // an authored clock is never a gap, so no written clock.
                let at = authored_event_instant(
                    parse_ts(s)?,
                    event.time_zone.as_deref(),
                    event.is_all_day,
                )?;
                event.set_written_start(at, None);
                start_moved = true;
            }
            "end" => {
                let s = v
                    .as_str()
                    .ok_or_else(|| "end must be an RFC3339 string".to_string())?;
                event.end = authored_event_instant(
                    parse_ts(s)?,
                    event.time_zone.as_deref(),
                    event.is_all_day,
                )?;
                // An end written as an instant replaces a written duration.
                event.duration = None;
                event.end_spelling = Default::default();
                end_written = true;
            }
            "location" => {
                event.location = match v {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.clone()),
                    _ => return Err("location must be a string or null".to_string()),
                };
            }
            "body_text" => {
                event.body_text = match v {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s.clone()),
                    _ => return Err("body_text must be a string or null".to_string()),
                };
            }
            other => return Err(format!("unknown patch field {other:?}")),
        }
    }
    // A moved start keeps a written duration (the end follows it); an
    // end in the same patch already replaced it.
    if start_moved && !end_written {
        event
            .recompute_end()
            .ok_or("duration reaches out of range")?;
    }
    event.settle_overrides(&before)?;
    // Judged on the record the patch leaves behind.
    event.check_stored()
}

pub(crate) fn email_destroy_op(id: String, stale_inventory_transitions: u32) -> ChangeOp {
    if stale_inventory_transitions == 0 {
        ChangeOp::EmailDestroy { id }
    } else {
        ChangeOp::EmailDestroyStale {
            id,
            transitions: stale_inventory_transitions,
        }
    }
}

/// Project one [`RawChangeStep`] into a [`ChangeStep`]. Op order in
/// the produced `Vec<ChangeOp>` matches the Lua change builder
/// (`src/lua.rs::builder_change`); patches are constructed via the
/// per-op helper functions above so a TOML and Lua change step
/// that name the same fields produce byte-identical `ChangeStep`s.
/// Used by both the TOML loader and (transitively) by the Lua
/// loader; the email_create path here additionally validates
/// against the fixture's baseline mailbox set, matching what the
/// Lua side does.
fn normalize_change_step(
    raw: RawChangeStep,
    mb_ids: &HashMap<String, ()>,
    mb_accounts: &HashMap<String, String>,
    account_ids: &HashMap<String, ()>,
    files: &mut FixtureFiles,
) -> Result<ChangeStep, String> {
    let id = raw.id;
    let mut ops: Vec<ChangeOp> = Vec::new();

    for em in raw.email_create {
        // Attachments go through the same `normalize_email` rules as a
        // baseline `[[email]]` (paths relative to the fixture, sizes,
        // dispositions, the raw-bytes exclusion).
        let email_id = em.id.clone();
        let email = normalize_email(em, mb_ids, Some(mb_accounts), Some(account_ids), files)
            .map_err(|e| format!("change step {id:?}: email_create entry {email_id:?}: {e}"))?;
        ops.push(ChangeOp::EmailCreate(Box::new(email)));
    }
    for u in raw.email_update {
        let entry_id = u.id.clone();
        ops.push(
            email_update_op(u.id, u.keywords, u.mailbox_ids)
                .map_err(|e| format!("change step {id:?}: email_update entry {entry_id:?}: {e}"))?,
        );
    }
    for r in raw.email_reaction {
        let entry_id = r.id.clone();
        ops.push(
            email_reaction_op(
                r.id,
                r.reaction_type,
                r.reaction_count,
                r.clear.unwrap_or(false),
            )
            .map_err(|e| format!("change step {id:?}: email_reaction entry {entry_id:?}: {e}"))?,
        );
    }
    for m in raw.email_move {
        let entry_id = m.id.clone();
        ops.push(
            email_move_op(m.id, m.mailbox_ids)
                .map_err(|e| format!("change step {id:?}: email_move entry {entry_id:?}: {e}"))?,
        );
    }
    for d in raw.email_destroy {
        ops.push(email_destroy_op(d, raw.stale_inventory_transitions));
    }

    for mb in raw.mailbox_create {
        let entry_id = mb.id.clone();
        ops.push(
            mailbox_create_op(mb)
                .map_err(|e| format!("change step {id:?}: mailbox_create {entry_id:?}: {e}"))?,
        );
    }
    for u in raw.mailbox_update {
        let entry_id = u.id.clone();
        ops.push(
            mailbox_update_op(
                u.id,
                u.name,
                u.parent_id,
                u.sort_order,
                u.role,
                u.is_subscribed,
            )
            .map_err(|e| format!("change step {id:?}: mailbox_update entry {entry_id:?}: {e}"))?,
        );
    }
    for d in raw.mailbox_destroy {
        ops.push(ChangeOp::MailboxDestroy { id: d });
    }
    for r in raw.mailbox_reset_uids {
        ops.push(ChangeOp::MailboxResetUids { id: r });
    }

    for ev in raw.event_create {
        ops.push(event_create_op(ev).map_err(|e| format!("change step {id:?}: event_create {e}"))?);
    }
    for u in raw.event_update {
        let entry_id = u.id.clone();
        ops.push(
            event_update_op(u)
                .map_err(|e| format!("change step {id:?}: event_update entry {entry_id:?}: {e}"))?,
        );
    }
    for d in raw.event_destroy {
        ops.push(ChangeOp::EventDestroy { id: d });
    }

    for cf in raw.contact_folder_create {
        ops.push(contact_folder_create_op(cf));
    }
    for u in raw.contact_folder_update {
        let entry_id = u.id.clone();
        ops.push(
            contact_folder_update_op(
                u.id,
                u.display_name,
                u.parent_folder_id,
                u.clear_parent_folder_id,
            )
            .map_err(|e| {
                format!("change step {id:?}: contact_folder_update entry {entry_id:?}: {e}")
            })?,
        );
    }
    for d in raw.contact_folder_destroy {
        ops.push(ChangeOp::ContactFolderDestroy { id: d });
    }

    for c in raw.contact_create {
        ops.push(contact_create_op(c).map_err(|e| format!("change step {id:?}: {e}"))?);
    }
    for u in raw.contact_update {
        let entry_id = u.id.clone();
        let target = u.id.clone();
        let op = ContactUpdateFields::from_raw(u)
            .and_then(|fields| contact_update_op(target, fields))
            .map_err(|e| format!("change step {id:?}: contact_update entry {entry_id:?}: {e}"))?;
        ops.push(op);
    }
    for d in raw.contact_destroy {
        ops.push(ChangeOp::ContactDestroy { id: d });
    }
    for group in raw.group_create {
        ops.push(ChangeOp::GroupCreate(Box::new(Group {
            id: group.id,
            display_name: group.display_name,
            description: group.description,
            mail: group.mail,
            mail_enabled: group.mail_enabled.unwrap_or(false),
            security_enabled: group.security_enabled.unwrap_or(false),
            group_types: group.group_types,
            members: group.members,
        })));
    }
    for group in raw.group_update {
        ops.push(ChangeOp::GroupUpdate {
            id: group.id,
            display_name: group.display_name,
            mail: group.mail,
            group_types: group.group_types,
            members: group.members,
        });
    }
    for id in raw.group_destroy {
        ops.push(ChangeOp::GroupDestroy { id });
    }

    // ACL ops run last within a step, so a step may create a mailbox
    // and share it in the same transition.
    for a in raw.acl_grant {
        let pair = format!("{}/{}", a.mailbox_id, a.identifier);
        ops.push(
            acl_grant_op(a).map_err(|e| format!("change step {id:?}: acl_grant {pair:?}: {e}"))?,
        );
    }
    for a in raw.acl_revoke {
        let pair = format!("{}/{}", a.mailbox_id, a.identifier);
        ops.push(
            acl_revoke_op(a)
                .map_err(|e| format!("change step {id:?}: acl_revoke {pair:?}: {e}"))?,
        );
    }

    Ok(ChangeStep { id, ops })
}

/// The authored-timestamp parser for fixtures and change scripts:
/// strict RFC 3339, fraction dropped. See `timeutil::parse_authored`.
pub fn parse_ts(s: &str) -> Result<Timestamp, String> {
    crate::timeutil::parse_authored(s).map_err(|e| format!("invalid RFC3339 timestamp {s:?}: {e}"))
}

/// Load one owner's `[[...attachment]]` rows: dedupe blob ids, parse
/// the disposition, and read the bytes from `data_path` (resolved
/// against the fixture file's directory). Shared by `[[email]]` and
/// `[[public_item]]` so both attachment surfaces agree on validation
/// and on the `size`-defaults-to-byte-length rule.
///
/// `owner` is a pre-rendered label (`email "e1"`, `public_item "p1"`)
/// spliced into the error messages.
fn normalize_attachments(
    raws: Vec<RawAttachment>,
    files: &mut FixtureFiles,
    owner: &str,
) -> Result<Vec<Attachment>, String> {
    let mut attachments = Vec::with_capacity(raws.len());
    let mut blob_ids: HashMap<String, ()> = HashMap::new();
    for raw_att in raws {
        if blob_ids.insert(raw_att.blob_id.clone(), ()).is_some() {
            return Err(format!(
                "{owner}: duplicate attachment blob_id {:?}",
                raw_att.blob_id
            ));
        }
        let disposition = match raw_att.disposition.as_deref() {
            Some(s) => Disposition::parse(s)
                .map_err(|e| format!("{owner} attachment {:?}: {e}", raw_att.blob_id))?,
            None => Disposition::Attachment,
        };
        let blob_path = files.resolve(&raw_att.data_path);
        let data = std::fs::read(&blob_path).map_err(|e| {
            format!(
                "{owner} attachment {:?}: read {}: {e}",
                raw_att.blob_id,
                blob_path.display()
            )
        })?;
        let size = raw_att
            .size
            .unwrap_or_else(|| i64::try_from(data.len()).unwrap_or(i64::MAX));
        attachments.push(Attachment {
            blob_id: raw_att.blob_id,
            name: raw_att.name,
            content_type: raw_att.content_type,
            size,
            disposition,
            cid: raw_att.cid,
            data,
        });
    }
    Ok(attachments)
}

/// A shared email id must address a non-empty path segment and round-trip
/// through the Exchange handle codec. Other bytes keep their authored spelling.
pub(crate) fn check_email_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("email id must be non-empty");
    }
    Ok(())
}

pub(crate) fn check_thread_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("thread id must be non-empty");
    }
    Ok(())
}

/// Normalise one [`RawEmail`] into a typed [`Email`]: timestamp parsing,
/// body extraction, attachment loading, and cross-reference checks
/// against the fixture's initial mailboxes. Both loaders use this for
/// baseline and scripted mail. The step handler checks mailbox membership
/// again against the live fixture when the step runs.
pub(crate) fn normalize_email(
    em: RawEmail,
    mb_ids: &HashMap<String, ()>,
    mb_accounts: Option<&HashMap<String, String>>,
    account_ids: Option<&HashMap<String, ()>>,
    files: &mut FixtureFiles,
) -> Result<Email, String> {
    check_email_id(&em.id)?;
    let thread_id = em
        .thread_id
        .map(ThreadId::new)
        .transpose()
        .map_err(|why| format!("email {:?}: {why}", em.id))?;
    if em.mailbox_ids.is_empty() {
        return Err(format!("email {:?}: mailbox_ids must not be empty", em.id));
    }
    for mid in &em.mailbox_ids {
        if !mb_ids.contains_key(mid) {
            return Err(format!(
                "email {:?}: mailbox_ids contains unknown {mid:?}",
                em.id
            ));
        }
    }
    // An email is in a mailbox at most once. A repeat would give it two
    // IMAP UID slots in that mailbox, and since `retire_uid` clears one
    // slot per removal the other would outlive the membership.
    if has_duplicate(&em.mailbox_ids) {
        return Err(format!("email {:?}: mailbox_ids repeats a mailbox", em.id));
    }

    // Derive the email's account from its mailboxes (which carry
    // the authoritative account_id). All listed mailboxes must
    // share one account: an email straddling accounts would have
    // no meaningful Graph `/users/{id}/messages/{id}` parent and
    // no JMAP single accountId to surface under. If the fixture
    // sets `email.account_id` explicitly, validate it matches.
    let derived_account: String = if let Some(mb_accounts) = mb_accounts {
        let mut iter = em.mailbox_ids.iter();
        let first_mb = iter.next().expect("non-empty checked above");
        let first_acct = mb_accounts
            .get(first_mb)
            .expect("mailbox existence checked above")
            .clone();
        for mid in iter {
            let other = mb_accounts.get(mid).expect("checked");
            if other != &first_acct {
                return Err(format!(
                    "email {:?}: mailboxes {first_mb:?} and {mid:?} live in different accounts ({first_acct:?} vs {other:?})",
                    em.id
                ));
            }
        }
        first_acct
    } else {
        // Apply-time placeholder; the change-script applier in
        // `test_admin.rs` resolves it against the live fixture.
        String::new()
    };
    if let Some(declared) = &em.account_id
        && let Some(account_ids) = account_ids
    {
        if !account_ids.contains_key(declared) {
            return Err(format!(
                "email {:?}: account_id {declared:?} does not match any declared account",
                em.id
            ));
        }
        if !derived_account.is_empty() && declared != &derived_account {
            return Err(format!(
                "email {:?}: declared account_id {declared:?} disagrees with mailbox-derived account {derived_account:?}",
                em.id
            ));
        }
    }

    let received_at =
        parse_ts(&em.received_at).map_err(|e| format!("email {:?} received_at: {e}", em.id))?;
    let sent_at = match &em.sent_at {
        Some(s) => parse_ts(s).map_err(|e| format!("email {:?} sent_at: {e}", em.id))?,
        None => received_at,
    };

    // An email's size is the octet count of its assembled message (what
    // JMAP `size`, IMAP `RFC822.SIZE` and the `blob-<id>` download all
    // report), derived at read time. An authored value could only
    // contradict the bytes served, so it is refused rather than ignored.
    if em.size.is_some() {
        return Err(format!(
            "email {:?}: `size` is not authorable; it is derived from the assembled message",
            em.id
        ));
    }

    if let Some(t) = &em.reaction_type
        && t.is_empty()
    {
        return Err(format!(
            "email {:?}: reaction_type must be non-empty (omit the field to stage a message with no reaction)",
            em.id
        ));
    }
    if let Some(c) = em.reaction_count
        && c < 0
    {
        return Err(format!(
            "email {:?}: reaction_count must be >= 0 (got {c})",
            em.id
        ));
    }

    let gmail_category = em
        .gmail_category
        .as_deref()
        .map(|id| {
            GmailCategory::from_label_id(id)
                .ok_or_else(|| format!("email {:?}: unknown gmail_category {id:?}", em.id))
        })
        .transpose()?;

    if let Some(path) = em.body_path {
        if em.body_text.is_some()
            || em.body_html.is_some()
            || em.body_raw_bytes.is_some()
            || !em.attachments.is_empty()
            || em.has_attachment.is_some()
        {
            return Err(format!(
                "email {:?}: body_path is mutually exclusive with other body and attachment fields",
                em.id
            ));
        }
        let path = files.resolve(path);
        let raw = std::fs::read_to_string(&path)
            .map_err(|err| format!("email {:?}: body_path {}: {err}", em.id, path.display()))?;
        let mut email = Email::from_raw_rfc822(
            em.id,
            derived_account,
            thread_id,
            em.mailbox_ids,
            em.keywords,
            received_at,
            raw.as_bytes(),
        );
        if em.sent_at.is_some() {
            email.sent_at = sent_at;
        }
        email.gmail_category = gmail_category;
        email.graph_read_receipt_requested = em.graph_read_receipt_requested;
        email.preview = em.preview;
        email.reaction_type = em.reaction_type;
        email.reaction_count = em.reaction_count;
        return Ok(email);
    }

    if em.body_text.is_none() && em.body_html.is_none() {
        return Err(format!(
            "email {:?}: must declare body_text, body_html or both",
            em.id
        ));
    }
    let body = Body {
        text: em.body_text,
        html: em.body_html,
    };

    let attachments = normalize_attachments(em.attachments, files, &format!("email {:?}", em.id))?;

    let has_attachment = match em.has_attachment {
        Some(false) if !attachments.is_empty() => {
            return Err(format!(
                "email {:?}: has_attachment=false but {} attachment(s) declared",
                em.id,
                attachments.len()
            ));
        }
        Some(b) => b,
        None => !attachments.is_empty(),
    };

    if em.body_raw_bytes.is_some() && !attachments.is_empty() {
        return Err(format!(
            "email {:?}: body_raw_bytes is mutually exclusive with attachments (the raw block is the entire body)",
            em.id
        ));
    }

    Ok(Email {
        thread_id: ThreadId::or_email_id(thread_id, &em.id),
        id: em.id,
        account_id: derived_account,
        mailbox_ids: em.mailbox_ids,
        keywords: em.keywords,
        gmail_category,
        received_at,
        sent_at,
        from: em.from.into_addresses(),
        to: em.to.into_iter().map(Address::from).collect(),
        cc: em.cc.into_iter().map(Address::from).collect(),
        bcc: em.bcc.into_iter().map(Address::from).collect(),
        reply_to: em.reply_to.into_iter().map(Address::from).collect(),
        subject: em.subject,
        preview: em.preview,
        message_id: em.message_id,
        in_reply_to: em.in_reply_to,
        references: em.references,
        has_attachment,
        body,
        attachments,
        raw_bytes: em.body_raw_bytes.map(String::into_bytes),
        raw_mime: None,
        import_blob_id: None,
        extra_headers: Vec::new(),
        reaction_type: em.reaction_type,
        graph_importance: Default::default(),
        graph_read_receipt_requested: em.graph_read_receipt_requested,
        graph_last_verb_executed: None,
        graph_extended_properties: Vec::new(),
        graph_id: None,
        reaction_count: em.reaction_count,
    })
}

/// Sending identities (`[[send_as]]`). Rows are the account's aliases
/// plus its primary. Real Gmail and real JMAP servers always expose the
/// account's own address as a sending identity, and a client's
/// shared-account send reads the foreign account's identities, so an
/// account with no identity at all is not a state the mock stages.
///
/// Every address judgement here is the one identity rule in
/// [`crate::sending_identity`] (what an identity address covers), so the
/// loader and the JMAP submission checks cannot disagree:
///
/// - `Account::name` must be a concrete mailbox (an RFC 5321 mailbox
///   whose local part is not the bare `*` wildcard): it is the account's
///   primary identity and must be a From address of its own: a wildcard
///   is a pattern, not an address, and a string that is no mailbox
///   permits nothing.
/// - A row is the account's OWN address when it is concretely that
///   mailbox: domain ASCII case-insensitively, local part exactly once
///   unquoted, so `"sales"@x` is account `sales@x`'s own address and
///   `Sales@x` is not, and a wildcard row never is. With no own row the
///   loader appends an implicit primary for `Account::name`, after the
///   authored rows in account declaration order. With one, that row is
///   the primary (`is_primary = false` on it is an error). With several
///   (personas of the one mailbox, spelled differently), exactly one must
///   say `is_primary = true`.
/// - `is_primary = true` on a row that is not the own address is an
///   error.
/// - `(account_id, send_as_email)` is unique by EXACT spelling: the
///   spelling is the Gmail `sendAs/{email}` resource key, and nothing
///   else needs one row per mailbox, so differently spelled rows for
///   one mailbox may coexist. A row that is no mailbox is accepted (it
///   covers nothing).
///
/// At most one `is_default` per account; with none authored the primary
/// is the default. Identity ids are the authored `id` or
/// `identity-<account_id>-<send_as_email>` with every character outside
/// JMAP's Id charset (`A-Za-z0-9_-`) mapped to `_`, unique across the
/// fixture.
fn normalize_send_as<R>(
    raw: Vec<RawSendAs>,
    accounts: &[Account],
    resolve_account: &R,
) -> Result<Vec<SendAs>, String>
where
    R: Fn(Option<&String>, &str, &str) -> Result<String, String>,
{
    use crate::sending_identity::Coverage;
    let mut keys: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len() + accounts.len());
    // The authored `is_primary` of each row in `out`, resolved per
    // account below once every own-address row is known.
    let mut authored_primary: Vec<Option<bool>> = Vec::with_capacity(raw.len());
    for sa in raw {
        let acct = resolve_account(sa.account_id.as_ref(), "send_as", &sa.send_as_email)?;
        if !keys.insert((acct.clone(), sa.send_as_email.clone())) {
            return Err(format!(
                "duplicate send_as {:?} on account {:?}",
                sa.send_as_email, acct,
            ));
        }
        authored_primary.push(sa.is_primary);
        if sa.reply_to_address.is_some() && sa.reply_to.is_some() {
            return Err(format!(
                "send_as {:?}: set reply_to_address or reply_to, not both",
                sa.send_as_email
            ));
        }
        if let Some(id) = &sa.id
            && (id.is_empty()
                || id.len() > 255
                || !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        {
            return Err(format!(
                "send_as {:?}: id {id:?} must be non-empty and use only A-Za-z0-9_- (JMAP Id charset)",
                sa.send_as_email
            ));
        }
        out.push(SendAs {
            id: sa
                .id
                .unwrap_or_else(|| derived_identity_id(&acct, &sa.send_as_email)),
            account_id: acct,
            send_as_email: sa.send_as_email,
            // An empty string is stored as absent: the JMAP projection
            // renders both as "", so keeping them distinct would let an
            // `Identity/set` to "" report a change nothing can see.
            display_name: sa.display_name.filter(|s| !s.is_empty()),
            reply_to: sa
                .reply_to_address
                .filter(|s| !s.is_empty())
                .map(|email| Address { name: None, email })
                .into_iter()
                .chain(sa.reply_to.into_iter().flatten().map(Address::from))
                .collect(),
            signature: sa.signature.filter(|s| !s.is_empty()),
            text_signature: sa.text_signature.filter(|s| !s.is_empty()),
            is_primary: false,
            is_default: sa.is_default.unwrap_or(false),
            treat_as_alias: sa.treat_as_alias.unwrap_or(true),
        });
    }
    for account in accounts {
        // The name becomes the primary identity, which must be a From
        // address of its own. A wildcard is a pattern, not an address
        // (a client skips one when choosing a sender), and a string that
        // is no mailbox covers nothing.
        let own = match Coverage::of(&account.name) {
            Coverage::Mailbox(own) => own,
            Coverage::Domain(_) => {
                return Err(format!(
                    "account {:?}: name {:?} is a wildcard (bare `*` local part); it is the account's primary sending identity and must be a concrete mailbox",
                    account.id, account.name
                ));
            }
            Coverage::Nothing => {
                return Err(format!(
                    "account {:?}: name {:?} is not an RFC 5321 mailbox; it is the account's primary sending identity and must be a concrete mailbox",
                    account.id, account.name
                ));
            }
        };
        let own_rows: Vec<usize> = (0..authored_primary.len())
            .filter(|&i| {
                out[i].account_id == account.id
                    && Coverage::of(&out[i].send_as_email).is_mailbox(&own)
            })
            .collect();
        for (i, row) in out.iter().enumerate().take(authored_primary.len()) {
            if row.account_id == account.id
                && authored_primary[i] == Some(true)
                && !own_rows.contains(&i)
            {
                return Err(format!(
                    "send_as {:?} on account {:?}: is_primary is reserved for the account's own address {:?} (local part compared exactly, and never a wildcard)",
                    row.send_as_email, account.id, account.name,
                ));
            }
        }
        let primary = match own_rows.as_slice() {
            [] => None,
            &[only] => {
                if authored_primary[only] == Some(false) {
                    return Err(format!(
                        "send_as {:?} on account {:?}: the account's own address is always its primary identity",
                        out[only].send_as_email, account.id,
                    ));
                }
                Some(only)
            }
            several => {
                let marked: Vec<usize> = several
                    .iter()
                    .copied()
                    .filter(|&i| authored_primary[i] == Some(true))
                    .collect();
                let &[chosen] = marked.as_slice() else {
                    let spellings: Vec<&str> = several
                        .iter()
                        .map(|&i| out[i].send_as_email.as_str())
                        .collect();
                    return Err(format!(
                        "account {:?}: send_as rows {spellings:?} all spell its own address {:?}; exactly one must set is_primary = true",
                        account.id, account.name,
                    ));
                };
                Some(chosen)
            }
        };
        if let Some(i) = primary {
            out[i].is_primary = true;
        } else {
            out.push(SendAs {
                id: derived_identity_id(&account.id, &account.name),
                account_id: account.id.clone(),
                send_as_email: account.name.clone(),
                display_name: None,
                reply_to: Vec::new(),
                signature: None,
                text_signature: None,
                is_primary: true,
                is_default: false,
                treat_as_alias: true,
            });
        }
        let defaults = out
            .iter()
            .filter(|s| s.account_id == account.id && s.is_default)
            .count();
        if defaults > 1 {
            return Err(format!(
                "account {:?}: more than one send_as is_default",
                account.id
            ));
        }
        if defaults == 0
            && let Some(p) = out
                .iter_mut()
                .find(|s| s.account_id == account.id && s.is_primary)
        {
            p.is_default = true;
        }
    }
    let mut ids: HashMap<&str, &str> = HashMap::new();
    for s in &out {
        if s.id.len() > 255 {
            return Err(format!(
                "send_as {:?}: derived identity id exceeds the 255-octet JMAP Id limit; set an explicit `id`",
                s.send_as_email
            ));
        }
        if let Some(prev) = ids.insert(s.id.as_str(), s.send_as_email.as_str()) {
            return Err(format!(
                "send_as identity id {:?} is used by both {prev:?} and {:?}; set an explicit `id` on one",
                s.id, s.send_as_email
            ));
        }
    }
    Ok(out)
}

/// Default JMAP Identity id for a `[[send_as]]` row.
fn derived_identity_id(account_id: &str, email: &str) -> String {
    format!("identity-{account_id}-{email}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Cheap email-shape check for `account.name`. Not RFC 5322
/// compliant - we just want to catch the obvious "Display Name"
/// mistake before a downstream OAuth client trips on it.
/// Requires exactly one `@`, non-empty local and domain parts,
/// and no whitespace anywhere. Domains without a dot are allowed
/// (e.g. `user@localhost`) since fixtures sometimes use short
/// hosts in tests.
fn is_email_shaped(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let mut parts = s.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty() && !domain.is_empty()
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_contact_photo_type_survives_uri_round_trip() {
        let photo = RawContactPhoto {
            uri: None,
            data: Some("YQ==".into()),
            media_type: Some("IMAGE/X#^ICON".into()),
        }
        .resolve()
        .unwrap();
        assert_eq!(photo.uri(), "data:image/x%23%5Eicon;base64,YQ==");
        assert_eq!(
            ContactPhoto::from_uri("DATA:IMAGE/X%23%5EICON;BASE64,YQ==").unwrap(),
            photo
        );
        assert_eq!(
            ContactPhoto::from_uri("data:;base64,YQ==").unwrap().uri(),
            "data:application/octet-stream;base64,YQ=="
        );
        assert!(ContactPhoto::from_uri("data:image/png;charset=x;BASE64,YQ==").is_err());
        let uri = "data:image/png,opaque";
        assert_eq!(
            ContactPhoto::from_uri(uri).unwrap(),
            ContactPhoto::Uri(uri.into())
        );
        for media_type in [
            "",
            "png",
            "image/",
            "image/pn\ng",
            "image/pñg",
            "image/png;x=y",
        ] {
            assert!(
                RawContactPhoto {
                    uri: None,
                    data: Some("YQ==".into()),
                    media_type: Some(media_type.into()),
                }
                .resolve()
                .is_err(),
                "{media_type:?}"
            );
        }
    }

    #[test]
    fn toml_group_mail_patch_distinguishes_omission_replacement_and_clear() {
        for (field, expected) in [
            ("", None),
            ("mail = false", Some(None)),
            (
                "mail = \"group@example.com\"",
                Some(Some("group@example.com".into())),
            ),
        ] {
            let update: RawGroupUpdate = toml::from_str(&format!("id = \"g\"\n{field}")).unwrap();
            assert_eq!(update.mail, expected);
        }
        assert!(toml::from_str::<RawGroupUpdate>("id = \"g\"\nmail = true").is_err());
    }

    #[tokio::test]
    async fn fixture_reset_preserves_live_state_when_uidvalidity_is_exhausted() {
        use crate::web::{Body, to_bytes};
        use http::{Request, StatusCode};

        let mut fixture = load(Path::new("fixtures/imap-uid-reset.toml")).unwrap();
        // Use a baseline ledger above 1 to exercise the complete fit
        // check, independently of the CLI's startup cap.
        let inc = &mut fixture.account_logs.incarnations;
        inc.epoch = Some(1000);
        inc.uidvalidity.insert("mbx-inbox".into(), 2);
        let shared = crate::shared::SharedHandles::for_test(fixture);
        let router = crate::routes::router(crate::routes::AppState::for_test(shared.clone()));
        let reset = || {
            router.clone().oneshot(
                Request::post("/test/fixture/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
        };

        {
            let mut live = shared.fixture.write().unwrap();
            let inc = &mut live.account_logs.incarnations;
            inc.epoch = Some(u32::MAX - 5);
            inc.vacated.insert(("account-1".into(), "old".into()), 3);
            assert_eq!(live.uidvalidity_high_water(), u32::MAX - 2);
        }
        assert_eq!(reset().await.unwrap().status(), StatusCode::NO_CONTENT);
        {
            let live = shared.fixture.read().unwrap();
            assert_eq!(live.imap_uidvalidity("mbx-inbox"), u32::MAX);
            assert_eq!(live.reset_epoch, 1);
        }

        *shared.change_cursor.lock().unwrap() = 1;
        shared.latency.set("imap", 25);
        shared
            .request_log
            .record("imap", "SELECT", serde_json::json!({}));
        {
            let mut live = shared.fixture.write().unwrap();
            live.mutate(|f| {
                let mut diff = MutationDiff::default();
                f.destroy_mailbox_cascade(
                    "mbx-archive",
                    MemberPolicy::UnlinkDestroyOrphans,
                    &mut diff,
                );
                diff
            });
        }
        // MAX - 1 leaves room for a single unit, but the baseline needs
        // two. MAX leaves no room at all.
        for high_water in [u32::MAX, u32::MAX - 1] {
            {
                let mut live = shared.fixture.write().unwrap();
                live.account_logs.incarnations.epoch = Some(high_water - 2);
            }
            let response = reset().await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({ "error": "UIDVALIDITY is exhausted" })
            );
            assert_eq!(*shared.change_cursor.lock().unwrap(), 1);
            assert_eq!(shared.latency.snapshot().get("imap"), Some(&25));
            assert_eq!(shared.request_log.snapshot().len(), 1);
            let live = shared.fixture.read().unwrap();
            assert_eq!(live.imap_uidvalidity("mbx-inbox"), high_water);
            assert_eq!(live.reset_epoch, 1);
            assert!(live.mailbox_by_id("mbx-archive").is_none());
        }
    }

    /// A message's MODSEQ survives its transition leaving the bounded
    /// ring: a client that disconnected before the change must still
    /// see it through `CHANGEDSINCE`. A destroy drops the entry, and a
    /// reissue under the same id takes the reissuing counter.
    #[test]
    fn email_modseq_outlives_ring_eviction() {
        let place = || {
            Some(Placement {
                account_id: "a".into(),
                containers: Vec::new(),
            })
        };
        let presence = |id: &str, before, after| Presence {
            kind: RecordKind::Email,
            id: id.into(),
            before,
            after,
        };
        let mut log = ChangeLog::seed("s");
        let step = |log: &mut ChangeLog, p: Vec<Presence>| {
            let (from, to) = log.advance();
            let diff = MutationDiff {
                presence: p,
                ..MutationDiff::default()
            };
            log.push(transition_from_diff(from, to, diff));
        };
        step(&mut log, vec![presence("m", place(), place())]);
        for _ in 0..ChangeLog::MAX_TRANSITIONS {
            step(&mut log, vec![presence("other", place(), place())]);
        }
        assert_eq!(log.modseq_for_email("m"), 2, "evicted change lost");
        assert_eq!(log.modseq_for_email("never"), 1);
        step(&mut log, vec![presence("m", place(), None)]);
        assert_eq!(log.modseq_for_email("m"), 1);
        step(&mut log, vec![presence("m", None, place())]);
        assert_eq!(log.modseq_for_email("m"), log.counter + 1);
    }

    #[test]
    fn rejects_unimplemented_acl_rights_at_load() {
        let source = include_str!("../fixtures/imap-shared.toml");
        for invalid in ["x1", "z", "LR", ""] {
            let static_grant = source.replace("rights = \"lr\"", &format!("rights = {invalid:?}"));
            let scripted_grant = format!(
                "{source}\n[[change]]\nid = \"grant\"\nacl_grant = [{{ mailbox_id = \"mbx-bob-inbox\", identifier = \"account-alice\", rights = {invalid:?} }}]\n"
            );
            for input in [static_grant, scripted_grant] {
                let raw = toml::from_str(&input).expect("valid test TOML");
                let error = normalize(raw).expect_err("invalid ACL rights");
                assert!(
                    error.contains("rights must be non-empty and contain only"),
                    "{error}"
                );
            }
        }
    }

    const MINIMAL: &str = r#"
        name = "test"

        [[account]]
        id = "a1"
        name = "alice@example.com"
        is_personal = true

        [[mailbox]]
        id = "mb-inbox"
        name = "Inbox"
        role = "inbox"

        [[email]]
        id = "e1"
        mailbox_ids = ["mb-inbox"]
        received_at = "2026-01-15T10:00:00Z"
        from = "alice@example.com"
        to = ["bob@example.com"]
        subject = "hi"
        body_text = "hello"
    "#;

    fn parse(s: &str) -> Result<Fixture, String> {
        let raw: RawFixture = toml::from_str(s).map_err(|e| e.to_string())?;
        normalize(raw)
    }

    #[test]
    fn parsed_email_keeps_receipt_request_without_changing_the_message() {
        let source = MINIMAL.replace(
            r#"body_text = "hello""#,
            r#"body_path = "fixtures/body-raw.eml""#,
        );
        let plain = parse(&source).unwrap();
        let requested = parse(&format!("{source}\ngraph_read_receipt_requested = true")).unwrap();
        assert!(!plain.emails[0].graph_read_receipt_requested);
        assert!(requested.emails[0].graph_read_receipt_requested);
        assert_eq!(requested.emails[0].raw_bytes, plain.emails[0].raw_bytes);
    }

    #[test]
    fn toml_reminder_email_requires_an_email_action_and_valid_delivery_fields() {
        let source = r#"
            trigger = "-PT15M"
            action = "EMAIL"
            email = { recipients = ["user@example.test"], subject = "Subject", body = "Message" }
        "#;
        let parse = |text: &str| Reminder::try_from(toml::from_str::<RawReminder>(text).unwrap());
        let email = parse(source).unwrap().email.unwrap();
        assert_eq!(email.recipients, ["user@example.test"]);
        assert_eq!(email.subject, "Subject");
        assert_eq!(email.body, "Message");
        for (from, to) in [
            ("EMAIL", "DISPLAY"),
            ("\"user@example.test\"", ""),
            ("user@example.test", "mailto:user@example.test"),
            ("Subject", "Subject\\u0000"),
        ] {
            assert!(parse(&source.replace(from, to)).is_err(), "{from} -> {to}");
        }
    }

    #[test]
    fn stalwart_jmap_capability_defaults_off_and_loads_from_toml() {
        assert!(!parse(MINIMAL).unwrap().jmap.stalwart_jmap);
        let enabled = format!("{MINIMAL}\n[jmap]\nstalwart_jmap = true");
        assert!(parse(&enabled).unwrap().jmap.stalwart_jmap);
    }

    /// `MINIMAL` plus one calendar and one event with `extra` lines.
    fn with_event(id: &str, extra: &str) -> String {
        format!(
            "{MINIMAL}\n[[calendar]]\nid = \"cal\"\nname = \"C\"\ntime_zone = \"Europe/Oslo\"\n\
             [[event]]\nid = \"{id}\"\ncalendar_id = \"cal\"\nsubject = \"s\"\n\
             start = \"2026-03-21T12:00:00Z\"\n{extra}\n"
        )
    }

    #[test]
    fn occurrence_edits_match_between_toml_and_lua_and_validate_the_original_slot() {
        let toml = with_event(
            "series",
            r#"
            end = "2026-03-21T13:00:00Z"
            recurrence_rule = "FREQ=DAILY;COUNT=2"
            location = "Office"
            status = "tentative"
            [[event.occurrence_edits]]
            slot = "2026-03-22T12:00:00Z"
            subject = "Edited"
            status = "cancelled"
            clear_location = true
            attendees = []
        "#,
        );
        let lua = crate::lua::load_source(r#"
            fixture { name = "occurrence-edits" }
            account { id = "a", name = "a@example.test" }
            calendar { id = "cal", name = "C", time_zone = "Europe/Oslo" }
            event {
                id = "series", calendar_id = "cal", subject = "s", location = "Office", status = "tentative",
                start = "2026-03-21T12:00:00Z", ["end"] = "2026-03-21T13:00:00Z",
                recurrence_rule = "FREQ=DAILY;COUNT=2",
                occurrence_edits = {
                    { slot = "2026-03-22T12:00:00Z", subject = "Edited", status = "cancelled", clear_location = true, attendees = {} }
                },
            }
            change { id = "clear", event_update = { { id = "series", occurrence_edits = {} } } }
        "#, "@occurrence-edits").expect("Lua scenario");
        let mut from_toml = parse(&toml).expect("TOML scenario").events.remove(0);
        from_toml.account_id.clone_from(&lua.events[0].account_id);
        assert_eq!(from_toml, lua.events[0]);
        let edit = from_toml.overrides.values().next().expect("authored edit");
        assert_eq!(edit.location, Some(None));
        assert_eq!(edit.participants, Some(Vec::new()));
        assert!(parse(&toml.replace("2026-03-22T12:00:00Z", "2026-03-22T13:00:00Z")).is_err());
        assert!(
            parse(&toml.replace(
                "clear_location = true",
                "clear_location = true\nlocation = 'Elsewhere'"
            ))
            .is_err()
        );

        let ChangeOp::EventUpdate {
            occurrence_edits: Some(edits),
            ..
        } = &lua.change_script[0].ops[0]
        else {
            panic!("expected explicit replacement");
        };
        replace_authored_occurrence_edits(&mut from_toml, edits).expect("empty replacement");
        assert!(from_toml.overrides.is_empty());
    }

    /// A fixture cannot author what every wire write refuses: an id in
    /// the reserved instance namespace, a rule the expander does not
    /// model, a fractional recurring start or exclusion (judged before
    /// the authored parser drops the fraction), or an end given twice.
    #[test]
    fn authored_events_refuse_what_writes_refuse() {
        let end = "end = \"2026-03-21T13:00:00Z\"";
        assert!(parse(&with_event("ev", end)).is_ok());
        for (id, extra) in [
            ("ev_20260321T110000Z", end.to_string()),
            ("ev_20260321", end.to_string()),
            ("ev", format!("{end}\nrecurrence_rule = \"FREQ=HOURLY\"")),
            (
                "ev",
                format!("{end}\nrecurrence_rule = \"FREQ=DAILY;COUNT=2;UNTIL=20260401T000000Z\""),
            ),
            (
                "ev",
                format!(
                    "{end}\nrecurrence_rule = \"FREQ=DAILY\"\nrecurrence_exdates = [\"2026-03-22T11:00:00.5Z\"]"
                ),
            ),
            (
                "ev",
                format!(
                    "{end}\nrecurrence_rule = \"FREQ=DAILY\"\nrecurrence_exdates = [\"2026-03-22T11:00:00.0000000001Z\"]"
                ),
            ),
            ("ev", format!("{end}\nduration = \"PT1H\"")),
            ("ev", String::new()),
            ("ev", "duration = \"P1X\"".to_string()),
        ] {
            assert!(parse(&with_event(id, &extra)).is_err(), "{id} {extra}");
        }
        let fractional = with_event("ev", &format!("{end}\nrecurrence_rule = \"FREQ=DAILY\""))
            .replace("12:00:00Z", "12:00:00.25Z");
        assert!(parse(&fractional).is_err());
        let bad_zone = with_event("ev", end).replace("Europe/Oslo", "Mars/Olympus");
        assert!(parse(&bad_zone).is_err());
    }

    /// An authored `duration` is stored as written and gives the first
    /// end by its nominal days in the event's zone: P1D across the Oslo
    /// spring-forward is 23 exact hours.
    #[test]
    fn authored_duration_is_nominal_in_the_event_zone() {
        let fix = parse(&with_event(
            "ev",
            "time_zone = \"Europe/Oslo\"\nduration = \"P1D\"",
        ))
        .unwrap();
        let ev = &fix.events[0];
        assert_eq!(ev.duration.map(|d| d.days), Some(1));
        let fix = parse(
            &with_event("ev", "time_zone = \"Europe/Oslo\"\nduration = \"P1D\"")
                .replace("2026-03-21", "2026-03-28"),
        )
        .unwrap();
        let ev = &fix.events[0];
        assert_eq!(ev.end.duration_since(ev.start).as_hours(), 23);
        assert_eq!(fix.calendars[0].time_zone.as_deref(), Some("Europe/Oslo"));
    }

    /// Public ids may not take the EWS mailbox-handle shape, and an
    /// Autodiscover redirect path must survive URL serialization.
    #[test]
    fn rejects_reserved_public_ids_and_unstable_autodiscover_paths() {
        let public =
            format!("{MINIMAL}\n[[public_folder]]\nid = \"ews.61\"\ndisplay_name = \"x\"\n");
        assert!(parse(&public).unwrap_err().contains("reserved"));
        for bad in [
            "/autodiscover/../x",
            "/autodiscover/a?b",
            "/autodiscover/a%2Fb",
            "/autodiscover/a\\\\b",
            "/autodiscover//x",
            "/other/x.svc",
        ] {
            let row = format!(
                "{MINIMAL}\n[[autodiscover_redirect]]\nmailbox = \"a@b\"\nredirect_url = \"{bad}\"\n"
            );
            assert!(parse(&row).is_err(), "{bad} accepted");
        }
        let both = format!(
            "{MINIMAL}\n[[autodiscover_redirect]]\nmailbox = \"a@b\"\nredirect_address = \"c@d\"\nredirect_url = \"/autodiscover/x\"\n"
        );
        assert!(parse(&both).is_err());
        let ok = format!(
            "{MINIMAL}\n[[autodiscover_redirect]]\nmailbox = \"a@b\"\nendpoint = \"/autodiscover/t/a.svc\"\nredirect_url = \"https://elsewhere.example/x\"\n"
        );
        let fix = parse(&ok).unwrap();
        assert_eq!(fix.discovery.autodiscover_redirects.len(), 1);
    }

    /// A repeated mailbox would give the email two IMAP UID slots there.
    #[test]
    fn rejects_repeated_mailbox_ids() {
        let doubled = MINIMAL.replace(
            r#"mailbox_ids = ["mb-inbox"]"#,
            r#"mailbox_ids = ["mb-inbox", "mb-inbox"]"#,
        );
        let err = parse(&doubled).unwrap_err();
        assert!(err.contains("repeats a mailbox"), "{err}");
        assert!(email_move_op("e1".into(), vec!["mb-inbox".into(), "mb-inbox".into()]).is_err());
    }

    #[test]
    fn loads_minimal_fixture() {
        let fix = parse(MINIMAL).unwrap();
        assert_eq!(fix.name, "test");
        assert_eq!(fix.primary_account().id, "a1");
        assert_eq!(fix.accounts.len(), 1);
        assert!(fix.accounts[0].primary);
        assert_eq!(fix.mailboxes.len(), 1);
        assert_eq!(fix.mailboxes[0].role, Some(Role::Inbox));
        assert!(fix.mailboxes[0].is_subscribed);
        assert_eq!(fix.emails.len(), 1);
        assert_eq!(fix.emails[0].thread_id, "e1");
        assert_eq!(fix.emails[0].mailbox_ids, vec!["mb-inbox".to_string()]);
        assert_eq!(fix.emails[0].sent_at, fix.emails[0].received_at);
        assert_eq!(fix.emails[0].body, Body::text("hello".into()));
        assert_eq!(
            fix.emails[0].from.first().unwrap().email,
            "alice@example.com"
        );
        assert!(fix.emails[0].from.first().unwrap().name.is_none());
    }

    #[test]
    fn defaults_state_token() {
        let fix = parse(MINIMAL).unwrap();
        assert_eq!(fix.state_seed, "fixture-state");
        assert_eq!(fix.primary_state(), "fixture-state");
    }

    /// `is_personal = false` used to be a hard load-time rejection.
    /// It now round-trips through the normalizer onto the canonical
    /// `Account`, which is what lets a fixture stage a foreign /
    /// shared mailbox (the JMAP session projects the flag onto the
    /// per-account `isPersonal`).
    #[test]
    fn accepts_non_personal_account() {
        let s = MINIMAL.replace("is_personal = true", "is_personal = false");
        let fix = parse(&s).unwrap();
        assert!(!fix.accounts[0].is_personal);
        // The default (personal) path still reads back as personal.
        assert!(parse(MINIMAL).unwrap().accounts[0].is_personal);
        // Omitting the key defaults to personal, as the Lua builder does.
        let s = MINIMAL.replace("is_personal = true\n", "");
        assert_ne!(s, MINIMAL);
        assert!(parse(&s).unwrap().accounts[0].is_personal);
    }

    /// A public folder that declares neither `folder_class` nor
    /// `effective_rights` is a read-only mail folder.
    #[test]
    fn public_folder_defaults_to_a_read_only_mail_folder() {
        let s = format!("{MINIMAL}\n[[public_folder]]\nid = \"pf1\"\ndisplay_name = \"Notices\"\n");
        let fix = parse(&s).unwrap();
        let pf = &fix.public_folders[0];
        assert_eq!(pf.folder_class, DEFAULT_FOLDER_CLASS);
        assert_eq!(pf.effective_rights, EffectiveRights::default());
        assert!(pf.effective_rights.read);
        assert!(!pf.effective_rights.create_contents);
        assert!(!pf.effective_rights.modify);
        assert!(!pf.effective_rights.delete);
    }

    /// ... and an explicit class / rights table overrides only the
    /// bits it names.
    #[test]
    fn public_folder_honours_declared_class_and_partial_rights() {
        let s = format!(
            "{MINIMAL}\n[[public_folder]]\nid = \"pf1\"\n\
display_name = \"Team Calendar\"\nfolder_class = \"IPF.Appointment\"\n\
effective_rights = {{ create_contents = true }}\n"
        );
        let fix = parse(&s).unwrap();
        let pf = &fix.public_folders[0];
        assert_eq!(pf.folder_class, "IPF.Appointment");
        assert!(pf.effective_rights.create_contents);
        // Unnamed bits keep their defaults - `read` stays on.
        assert!(pf.effective_rights.read);
        assert!(!pf.effective_rights.modify);
    }

    #[test]
    fn rejects_empty_public_folder_class() {
        let s = format!(
            "{MINIMAL}\n[[public_folder]]\nid = \"pf1\"\n\
display_name = \"Notices\"\nfolder_class = \"\"\n"
        );
        let err = parse(&s).unwrap_err();
        assert!(err.contains("folder_class"), "got: {err}");
    }

    #[test]
    fn rejects_account_name_without_email_shape() {
        let s = MINIMAL.replace(r#"name = "alice@example.com""#, r#"name = "Alice""#);
        let err = parse(&s).unwrap_err();
        assert!(err.contains("email-shaped"), "got: {err}");
    }

    /// `MINIMAL` with the account renamed and `rows` appended.
    fn with_send_as(account_name: &str, rows: &str) -> Result<Fixture, String> {
        let account = format!("name = {account_name:?}");
        parse(&format!(
            "{}\n{rows}",
            MINIMAL.replace(r#"name = "alice@example.com""#, &account)
        ))
    }

    fn send_as_rows(fix: &Fixture) -> Vec<(&str, bool)> {
        fix.send_as
            .iter()
            .map(|s| (s.send_as_email.as_str(), s.is_primary))
            .collect()
    }

    #[test]
    fn the_own_address_is_matched_as_a_mailbox_not_a_folded_string() {
        // A local part differing in case is another mailbox: an alias, and
        // the account still gets its own primary.
        let fix = with_send_as(
            "Sales@example.com",
            "[[send_as]]\nsend_as_email = \"sales@example.com\"\n",
        )
        .unwrap();
        assert_eq!(
            send_as_rows(&fix),
            [("sales@example.com", false), ("Sales@example.com", true)]
        );
        // A quoted spelling, or another domain case, IS the own mailbox:
        // that row is the primary and nothing is synthesized.
        for spelling in ["\"sales\"@example.com", "sales@EXAMPLE.com"] {
            let fix = with_send_as(
                "sales@example.com",
                &format!("[[send_as]]\nsend_as_email = {spelling:?}\n"),
            )
            .unwrap();
            assert_eq!(send_as_rows(&fix), [(spelling, true)]);
        }
        let err = with_send_as(
            "Sales@example.com",
            "[[send_as]]\nsend_as_email = \"sales@example.com\"\nis_primary = true\n",
        )
        .unwrap_err();
        assert!(err.contains("is_primary is reserved"), "got: {err}");
        let err = with_send_as(
            "sales@example.com",
            "[[send_as]]\nsend_as_email = '\"sales\"@example.com'\nis_primary = false\n",
        )
        .unwrap_err();
        assert!(err.contains("always its primary"), "got: {err}");
    }

    #[test]
    fn a_wildcard_row_is_never_the_primary() {
        // Account `"*"@x` is the literal mailbox named `*`; the row `*@x`
        // is a wildcard over the domain, so it is an ordinary identity.
        let fix = with_send_as(
            "\"*\"@example.com",
            "[[send_as]]\nsend_as_email = \"*@example.com\"\n",
        )
        .unwrap();
        assert_eq!(
            send_as_rows(&fix),
            [("*@example.com", false), ("\"*\"@example.com", true)]
        );
        let err = with_send_as(
            "\"*\"@example.com",
            "[[send_as]]\nsend_as_email = \"*@example.com\"\nis_primary = true\n",
        )
        .unwrap_err();
        assert!(err.contains("is_primary is reserved"), "got: {err}");
    }

    #[test]
    fn rows_are_unique_by_exact_spelling() {
        // Rows that only share a mailbox coexist: they are distinct Gmail
        // resources, and personas of one address are a JMAP state.
        let fix = with_send_as(
            "alice@example.com",
            "[[send_as]]\nsend_as_email = \"Sales@example.com\"\n\
             [[send_as]]\nsend_as_email = \"sales@example.com\"\n\
             [[send_as]]\nsend_as_email = '\"sales\"@example.com'\n\
             [[send_as]]\nsend_as_email = \"*@example.com\"\n\
             [[send_as]]\nsend_as_email = '\"*\"@example.com'\n\
             [[send_as]]\nsend_as_email = \"not a mailbox\"\n",
        )
        .unwrap();
        assert_eq!(fix.send_as.len(), 7);
        let err = with_send_as(
            "alice@example.com",
            "[[send_as]]\nsend_as_email = \"sales@example.com\"\n\
             [[send_as]]\nsend_as_email = \"sales@example.com\"\n",
        )
        .unwrap_err();
        assert!(err.contains("duplicate send_as"), "got: {err}");
    }

    #[test]
    fn several_own_address_rows_name_their_primary() {
        let personas = "[[send_as]]\nid = \"p1\"\nsend_as_email = \"alice@example.com\"\n\
             [[send_as]]\nid = \"p2\"\nsend_as_email = '\"alice\"@example.com'\n";
        let err = with_send_as("alice@example.com", personas).unwrap_err();
        assert!(
            err.contains("exactly one must set is_primary"),
            "got: {err}"
        );
        let fix = with_send_as(
            "alice@example.com",
            &format!("{personas}is_primary = true\nis_default = false\n"),
        )
        .unwrap();
        assert_eq!(
            send_as_rows(&fix),
            [
                ("alice@example.com", false),
                ("\"alice\"@example.com", true)
            ]
        );
        // With no default authored, the chosen primary is the default.
        assert!(fix.send_as.iter().all(|s| s.is_default == s.is_primary));
        // An explicit default on the other persona wins.
        let fix = with_send_as(
            "alice@example.com",
            "[[send_as]]\nid = \"p1\"\nsend_as_email = \"alice@example.com\"\nis_default = true\n\
             [[send_as]]\nid = \"p2\"\nsend_as_email = '\"alice\"@example.com'\nis_primary = true\n",
        )
        .unwrap();
        assert!(fix.send_as[0].is_default && !fix.send_as[1].is_default);
        // `false` on one and nothing on the other promotes neither.
        let err = with_send_as(
            "alice@example.com",
            "[[send_as]]\nid = \"p1\"\nsend_as_email = \"alice@example.com\"\nis_primary = false\n\
             [[send_as]]\nid = \"p2\"\nsend_as_email = '\"alice\"@example.com'\n",
        )
        .unwrap_err();
        assert!(
            err.contains("exactly one must set is_primary"),
            "got: {err}"
        );
    }

    #[test]
    fn account_names_must_be_concrete_mailboxes() {
        // A `*` inside a concrete local part, or a quoted `*`, is fine.
        for name in ["a*b@example.com", "\"*\"@example.com"] {
            let fix = with_send_as(name, "").unwrap();
            assert_eq!(send_as_rows(&fix), [(name, true)]);
        }
        let err = with_send_as("*@example.com", "").unwrap_err();
        assert!(err.contains("is a wildcard"), "got: {err}");
        for name in ["a..b@example.com", "<a@example.com>", "a@[x]"] {
            let err = with_send_as(name, "").unwrap_err();
            assert!(err.contains("not an RFC 5321 mailbox"), "{name}: {err}");
        }
    }

    #[test]
    fn rejects_unknown_mailbox_ref() {
        let s = MINIMAL.replace(r#"["mb-inbox"]"#, r#"["nope"]"#);
        let err = parse(&s).unwrap_err();
        assert!(err.contains("nope"), "got: {err}");
    }

    #[test]
    fn rejects_empty_authored_email_ids() {
        let initial = MINIMAL.replace(r#"id = "e1""#, r#"id = """#);
        let scripted = format!(
            r#"{MINIMAL}
            [[change]]
            id = "create"
            email_create = [{{ id = "", mailbox_ids = ["mb-inbox"], received_at = "2026-01-15T10:00:00Z", body_text = "text" }}]
            "#
        );
        for source in [initial, scripted] {
            let error = parse(&source).unwrap_err();
            assert!(error.contains("email id must be non-empty"), "{error}");
        }
        let lua = r#"
            account({ id = "a", name = "a@example.com" })
            mailbox({ id = "inbox", name = "Inbox" })
            change({ id = "create", email_create = {
                { id = "", mailbox_ids = { "inbox" }, received_at = "2026-01-15T10:00:00Z", from = "a@example.com", body_text = "text" }
            } })
        "#;
        let error = crate::lua::load_source(lua, "empty-email").unwrap_err();
        assert!(error.contains("email id must be non-empty"), "{error}");
    }

    #[test]
    fn rejects_empty_authored_thread_ids() {
        let initial = MINIMAL.replace(r#"id = "e1""#, "id = \"e1\"\nthread_id = \"\"");
        let scripted = format!(
            r#"{MINIMAL}
            [[change]]
            id = "create"
            email_create = [{{ id = "e2", thread_id = "", mailbox_ids = ["mb-inbox"], received_at = "2026-01-15T10:00:00Z", body_text = "text" }}]
            "#
        );
        for source in [initial, scripted] {
            let error = parse(&source).unwrap_err();
            assert!(error.contains("thread id must be non-empty"), "{error}");
        }
        let lua = r#"
            fixture({ name = "empty-thread" })
            account({ id = "a", name = "a@example.com" })
            mailbox({ id = "inbox", name = "Inbox" })
            email({ id = "e1", thread_id = "", mailbox_ids = { "inbox" },
                    received_at = "2026-01-15T10:00:00Z", from = "a@example.com",
                    body_text = "text" })
        "#;
        let error = crate::lua::load_source(lua, "empty-thread").unwrap_err();
        assert!(error.contains("thread id must be non-empty"), "{error}");
    }

    #[test]
    fn rejects_empty_authored_mailbox_ids() {
        let initial = MINIMAL.replace(r#"id = "mb-inbox""#, r#"id = """#);
        let scripted = format!(
            r#"{MINIMAL}
            [[change]]
            id = "create"
            mailbox_create = [{{ id = "", name = "Empty" }}]
            "#
        );
        for source in [initial, scripted] {
            let error = parse(&source).unwrap_err();
            assert!(error.contains("mailbox id must be non-empty"), "{error}");
        }
        let lua = r#"
            account({ id = "a", name = "a@example.com" })
            change({ id = "create", mailbox_create = { { id = "", name = "Empty" } } })
        "#;
        let error = crate::lua::load_source(lua, "empty-mailbox").unwrap_err();
        assert!(error.contains("mailbox id must be non-empty"), "{error}");
    }

    #[test]
    fn quirks_are_typed_and_checked_in_both_loaders() {
        let lua = r#"fixture({ name = "test" })
            account({ id = "a", name = "a@example.org" })"#;
        for (bad_toml, bad_lua) in [
            ("[quirks.typo]", "quirks({ typo = {} })"),
            (
                "[quirks.jmap]\ntypo = true",
                "quirks({ jmap = { typo = true } })",
            ),
            (
                "[quirks.fixture]\ntypo = false",
                "quirks({ fixture = { typo = false } })",
            ),
            (
                "[quirks.gmail]\nsilent_watch = 1",
                "quirks({ gmail = { silent_watch = 1 } })",
            ),
            ("[quirks]\ngmail = true", "quirks({ gmail = true })"),
            ("[quirks]\n[quirks]", "quirks({})\nquirks({})"),
        ] {
            parse(&format!("{MINIMAL}\n{bad_toml}")).expect_err(bad_toml);
            crate::lua::load_source(&format!("{lua}\n{bad_lua}"), "test").expect_err(bad_lua);
        }
        for invalid in ["quirks = []", "quirks.fixture = [true, true]"] {
            parse(&format!("{invalid}\n{MINIMAL}")).expect_err(invalid);
        }
        assert_eq!(parse(MINIMAL).unwrap().quirks, Quirks::default());
        let settings = parse(&format!(
            "{MINIMAL}\n[quirks.ews]\nstable_move_ids = true\n[quirks.gmail]\nsilent_watch = false"
        ))
        .unwrap();
        assert!(settings.quirks.ews.stable_move_ids);
        assert!(!settings.quirks.gmail.silent_watch);
    }

    #[test]
    fn conflicting_literal_quirk_preserves_order_and_other_checks() {
        let source = format!(
            r#"{MINIMAL}
            [imap]
            authenticated_capabilities = ["LITERAL-", "LITERAL+"]
        "#
        );
        assert!(parse(&source).unwrap_err().contains("LITERAL+"));
        let enabled = format!("{source}\n[quirks.imap]\nconflicting_literals = true");
        let fixture = parse(&enabled).unwrap();
        assert_eq!(
            fixture.imap.authenticated_capabilities.unwrap(),
            ["LITERAL-", "LITERAL+"]
        );
        assert!(parse(&enabled.replace("LITERAL+", "bad token")).is_err());
    }

    #[test]
    fn authored_mailbox_sort_order_obeys_rfc_8621() {
        let max = (1_i64 << 31) - 1;
        for order in [-1, 0, max, max + 1] {
            let fields = format!(r#"id = "extra", name = "Extra", sort_order = {order}"#);
            let toml = [
                format!("{MINIMAL}\n[[mailbox]]\n{}", fields.replace(", ", "\n")),
                format!("{MINIMAL}\n[[change]]\nid = \"add\"\nmailbox_create = [{{ {fields} }}]"),
            ];
            let lua = [
                format!("mailbox {{ {fields} }}"),
                format!(r#"change {{ id = "add", mailbox_create = {{ {{ {fields} }} }} }}"#),
            ];
            let results = toml.iter().map(|s| parse(s)).chain(lua.iter().map(|s| {
                let source = format!(
                    r#"fixture {{ name = "sort-order" }}
                       account {{ id = "a", name = "a@b" }}
                       {s}"#
                );
                crate::lua::load_source(&source, "sort-order")
            }));
            for result in results {
                if (0..=max).contains(&order) {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert!(error.contains("sort_order"), "{error}");
                }
            }
        }
    }

    #[test]
    fn rejects_duplicate_mailbox_id() {
        let s = format!(
            r#"{MINIMAL}
            [[mailbox]]
            id = "mb-inbox"
            name = "Inbox-Dup"
            "#
        );
        let err = parse(&s).unwrap_err();
        assert!(err.contains("duplicate mailbox id"), "got: {err}");
    }

    #[test]
    fn rejects_unknown_role() {
        let s = MINIMAL.replace(r#"role = "inbox""#, r#"role = "weird""#);
        let err = parse(&s).unwrap_err();
        assert!(err.contains("unknown role"), "got: {err}");
    }

    #[test]
    fn detects_parent_cycle() {
        let s = r#"
            name = "x"
            [[account]]
            id = "a"
            name = "a@b"
            is_personal = true
            [[mailbox]]
            id = "m1"
            name = "M1"
            parent_id = "m2"
            [[mailbox]]
            id = "m2"
            name = "M2"
            parent_id = "m1"
        "#;
        let err = parse(s).unwrap_err();
        assert!(err.contains("cycle"), "got: {err}");
    }

    #[test]
    fn multi_account_promotes_explicit_primary() {
        let s = r#"
            name = "ma"
            [[account]]
            id = "a1"
            name = "one@example.com"
            is_personal = true
            primary = true
            [[account]]
            id = "a2"
            name = "two@example.com"
            is_personal = true
        "#;
        let fix = parse(s).unwrap();
        assert_eq!(fix.accounts.len(), 2);
        assert_eq!(fix.primary_account().id, "a1");
        assert!(!fix.accounts.iter().find(|a| a.id == "a2").unwrap().primary);
    }

    #[test]
    fn calendar_defaults_use_resolved_account_ids() {
        let fixture = r#"
            name = "calendar-defaults"
            [[account]]
            id = "a1"
            name = "one@example.com"
            primary = true
            [[account]]
            id = "a2"
            name = "two@example.com"
            [[calendar]]
            id = "cal-1"
            name = "First"
            is_default = true
            [[calendar]]
            id = "cal-2"
            name = "Second"
            is_default = true
        "#;
        let valid = parse(&format!("{fixture}\naccount_id = \"a2\"")).unwrap();
        assert_eq!(valid.calendars[0].account_id, "a1");
        assert_eq!(valid.calendars[1].account_id, "a2");

        let error = parse(&format!("{fixture}\naccount_id = \"a1\"")).unwrap_err();
        assert_eq!(
            error,
            "account \"a1\" has two default calendars: \"cal-1\" and \"cal-2\""
        );
    }

    #[test]
    fn toml_contact_folder_clear_and_reserved_default_id() {
        let source = r#"
            name = "contact-folder-authoring"
            [[account]]
            id = "a"
            name = "a@example.com"
            [[contact_folder]]
            id = "default"
            display_name = "Contacts"
            is_default = true
            [[contact_folder]]
            id = "child"
            display_name = "Child"
            parent_folder_id = "default"
            [[change]]
            id = "detach"
            [[change.contact_folder_update]]
            id = "child"
            clear_parent_folder_id = true
        "#;
        let fix = parse(source).unwrap();
        match &fix.change_script[0].ops[0] {
            ChangeOp::ContactFolderUpdate { patch, .. } => {
                assert_eq!(*patch, serde_json::json!({"parent_folder_id": null}));
            }
            other => panic!("unexpected change: {other:?}"),
        }
        assert!(
            parse(&source.replace("is_default = true", ""))
                .unwrap_err()
                .contains("requires is_default = true")
        );
        assert!(
            parse(&format!("{source}\nparent_folder_id = 'default'"))
                .unwrap_err()
                .contains("give either parent_folder_id or clear_parent_folder_id")
        );
    }

    #[test]
    fn contact_folder_defaults_use_resolved_account_ids() {
        let source = r#"
            name = "contact-folder-defaults"
            [[account]]
            id = "a"
            name = "a@example.com"
            primary = true
            [[account]]
            id = "b"
            name = "b@example.com"
            [[contact_folder]]
            id = "a-default"
            display_name = "A"
            is_default = true
            [[contact_folder]]
            id = "b-default"
            display_name = "B"
            is_default = true
        "#;
        let fix = parse(&format!("{source}\naccount_id = \"b\"")).unwrap();
        assert_eq!(fix.default_contact_folder("a").unwrap().id, "a-default");
        assert_eq!(fix.default_contact_folder("b").unwrap().id, "b-default");
        assert!(
            parse(source)
                .unwrap_err()
                .contains("two default contact folders")
        );
        let self_parent = format!("{source}\naccount_id = \"b\"\nparent_folder_id = \"b-default\"");
        assert!(
            parse(&self_parent)
                .unwrap_err()
                .contains("previously-declared folder")
        );
    }

    #[test]
    fn multi_account_without_explicit_primary_is_rejected() {
        let s = r#"
            name = "ma"
            [[account]]
            id = "a1"
            name = "one@example.com"
            is_personal = true
            [[account]]
            id = "a2"
            name = "two@example.com"
            is_personal = true
        "#;
        let err = parse(s).unwrap_err();
        assert!(err.contains("primary"), "got: {err}");
    }

    #[test]
    fn multi_account_with_two_primaries_is_rejected() {
        let s = r#"
            name = "ma"
            [[account]]
            id = "a1"
            name = "one@example.com"
            is_personal = true
            primary = true
            [[account]]
            id = "a2"
            name = "two@example.com"
            is_personal = true
            primary = true
        "#;
        let err = parse(s).unwrap_err();
        assert!(err.contains("primary"), "got: {err}");
    }

    #[test]
    fn duplicate_account_id_rejected() {
        let s = r#"
            name = "ma"
            [[account]]
            id = "a1"
            name = "one@example.com"
            is_personal = true
            [[account]]
            id = "a1"
            name = "two@example.com"
            is_personal = true
        "#;
        let err = parse(s).unwrap_err();
        assert!(err.contains("duplicate account id"), "got: {err}");
    }

    #[test]
    fn dav_collection_ids_exclude_empty_and_dot_segments() {
        for id in ["", ".", ".."] {
            for kind in ["account", "calendar", "contact_folder"] {
                let account = if kind == "account" { id } else { "acct" };
                let mut source = format!(
                    "name = \"ids\"\n[[account]]\nid = {account:?}\nname = \"user@example.test\"\n"
                );
                match kind {
                    "calendar" => source
                        .push_str(&format!("[[calendar]]\nid = {id:?}\nname = \"Calendar\"\n")),
                    "contact_folder" => source.push_str(&format!(
                        "[[contact_folder]]\nid = {id:?}\ndisplay_name = \"Book\"\n"
                    )),
                    _ => {}
                }
                let error = parse(&source).unwrap_err();
                assert!(
                    error.contains(&format!("{kind} id {id:?}"))
                        && error.contains("DAV path segment"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn scheduling_reserves_the_outbox_calendar_id() {
        let source = format!("{MINIMAL}\n[[calendar]]\nid = \"outbox\"\nname = \"Outbox\"\n");
        let error = parse(&source).unwrap_err();
        assert!(
            error.contains("reserved while CalDAV scheduling is enabled"),
            "{error}"
        );
        let fixture = parse(&format!("{source}\n[caldav]\nscheduling = false\n")).unwrap();
        assert_eq!(fixture.calendars[0].id, "outbox");
    }

    #[test]
    fn caldav_schedule_response_loads_from_toml_and_lua() {
        let xml = "<schedule-response/>";
        let toml = format!("{MINIMAL}\n[caldav]\nschedule_response_xml = '{xml}'\n");
        let fixture = parse(&toml).unwrap();
        assert!(fixture.caldav.scheduling);
        assert_eq!(fixture.caldav.schedule_response_xml, xml);
        let lua = format!(
            r#"fixture({{ name = "schedule-response" }})
            account({{ id = "acct-1", name = "user@example.test", is_personal = true }})
            caldav({{ schedule_response_xml = {xml:?} }})"#
        );
        let lua = crate::lua::load_source(&lua, "schedule-response").unwrap();
        assert_eq!(lua.caldav, fixture.caldav);
        let disabled = parse(&format!("{toml}\nscheduling = false\n")).unwrap_err();
        assert!(disabled.contains("caldav.schedule_response_xml requires scheduling"));
    }

    #[test]
    fn dav_member_ids_exclude_empty_and_dot_segments_at_load_and_change_authoring() {
        let parents = r#"
            [[calendar]]
            id = "cal"
            name = "Calendar"
            [[contact_folder]]
            id = "book"
            display_name = "Book"
        "#;
        for id in ["", ".", ".."] {
            let event = format!(
                r#"id = {id:?}, calendar_id = "cal", subject = "Event", start = "2026-03-21T12:00:00Z", duration = "PT15M""#
            );
            let contact = format!("id = {id:?}, folder_id = \"book\"");
            for (kind, fields) in [("event", event), ("contact", contact)] {
                let authored = format!(
                    "{MINIMAL}\n{parents}\n[[{kind}]]\n{}",
                    fields.replace(", ", "\n")
                );
                let script = format!(
                    "{MINIMAL}\n{parents}\n[[change]]\nid = \"create\"\n{kind}_create = [{{ {fields} }}]"
                );
                for source in [authored, script] {
                    let error = parse(&source).unwrap_err();
                    assert!(
                        error.contains(&format!(
                            "{kind} id {id:?} must be a non-empty DAV path segment"
                        )),
                        "{error}"
                    );
                }
            }
        }
    }

    /// A Graph `users/{user}` segment is an id or a name, so one
    /// account's id spelling another's name is ambiguous; an id equal to
    /// its own name is one account.
    #[test]
    fn account_id_equal_to_another_accounts_name_rejected() {
        let s = r#"
            name = "ma"
            [[account]]
            id = "a1"
            name = "Shared@Contoso.com"
            is_personal = true
            primary = true
            [[account]]
            id = "shared@contoso.com"
            name = "other@contoso.com"
            is_personal = true
        "#;
        let err = parse(s).unwrap_err();
        assert!(err.contains("equals the name of account"), "got: {err}");
        let own = s
            .replace("other@contoso.com", "shared@contoso.com")
            .replace("Shared@Contoso.com", "a1@contoso.com");
        parse(&own).expect("an id equal to its own name is one account");
    }

    const THREE_CALENDARS: &str = r#"
        name = "cal"
        [[account]]
        id = "a1"
        name = "a1@example.com"
        is_personal = true
        [[calendar]]
        id = "A"
        name = "A"
        [[calendar]]
        id = "B"
        name = "B"
        [[calendar]]
        id = "C"
        name = "C"
        [[event]]
        id = "ev"
        calendar_id = "A"
        subject = "s"
        start = "2026-01-15T09:00:00Z"
        end = "2026-01-15T10:00:00Z"
    "#;

    fn move_event(fix: &mut Fixture, id: &str, to: &str) -> String {
        fix.mutate(|f| {
            let e = f.events.iter_mut().find(|e| e.id == id).unwrap();
            e.calendar_id = to.to_string();
            MutationDiff {
                event_updated: vec![id.to_string()],
                ..MutationDiff::default()
            }
        })
        .to_state
    }

    fn destroy_event(fix: &mut Fixture, id: &str) -> String {
        fix.mutate(|f| {
            let i = f.events.iter().position(|e| e.id == id).unwrap();
            let e = f.events.remove(i);
            MutationDiff {
                event_destroyed: vec![id.to_string()],
                event_destroyed_parents: vec![e.calendar_id],
                ..MutationDiff::default()
            }
        })
        .to_state
    }

    fn create_event(fix: &mut Fixture, id: &str, cal: &str) -> String {
        fix.mutate(|f| {
            let mut e = f
                .events
                .first()
                .cloned()
                .unwrap_or_else(|| parse(THREE_CALENDARS).unwrap().events[0].clone());
            e.id = id.to_string();
            e.calendar_id = cal.to_string();
            f.events.push(e);
            MutationDiff {
                event_created: vec![id.to_string()],
                ..MutationDiff::default()
            }
        })
        .to_state
    }

    /// The per-calendar walk compares the calendar's contents at the two
    /// ends of the window: A -> B -> C tombstones in A only, since B was
    /// empty at both ends, and creates it in C, which did not hold it at
    /// the start; a later window starting while it sat in B tombstones it
    /// in B.
    #[test]
    fn container_walk_tombstones_only_where_the_record_started() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        let s0 = fix.state_for("a1").to_string();
        let s1 = move_event(&mut fix, "ev", "B");
        move_event(&mut fix, "ev", "C");
        let d = |fix: &Fixture, since: &str, cal: &str| fix.event_delta_since(since, cal).unwrap();
        assert_eq!(d(&fix, &s0, "A").destroyed, vec!["ev"]);
        assert!(d(&fix, &s0, "A").updated.is_empty());
        assert_eq!(d(&fix, &s0, "B"), DeltaSet::default());
        assert_eq!(d(&fix, &s0, "C").created, vec!["ev"]);
        assert!(d(&fix, &s0, "C").destroyed.is_empty());
        assert_eq!(
            fix.event_delta_since_any(&s0, "a1").unwrap().updated,
            vec!["ev"]
        );
        assert_eq!(d(&fix, &s1, "B").destroyed, vec!["ev"]);
        assert!(d(&fix, &s1, "A").destroyed.is_empty());
        // Out and back again: an update where it started, no tombstone.
        move_event(&mut fix, "ev", "A");
        let back = d(&fix, &s0, "A");
        assert_eq!(back.updated, vec!["ev"]);
        assert!(back.destroyed.is_empty());
        assert_eq!(d(&fix, &s0, "C"), DeltaSet::default());
    }

    /// An id absent from A at both window boundaries yields no delta row.
    #[test]
    fn container_walk_cancels_a_create_that_moved_away() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        let s0 = fix.state_for("a1").to_string();
        fix.mutate(|f| {
            let mut e = f.events[0].clone();
            e.id = "ev2".into();
            f.events.push(e);
            MutationDiff {
                event_created: vec!["ev2".into()],
                ..MutationDiff::default()
            }
        });
        move_event(&mut fix, "ev2", "B");
        assert_eq!(
            fix.event_delta_since(&s0, "A").unwrap(),
            DeltaSet::default()
        );
        assert_eq!(
            fix.event_delta_since(&s0, "B").unwrap().created,
            vec!["ev2"]
        );
    }

    /// An id is not one record's lifetime: destroyed and created again
    /// inside the window, the record existed at both ends, so a client
    /// holding the old one gets an update rather than silence.
    #[test]
    fn destroy_then_recreate_same_id_is_an_update() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        let s0 = fix.state_for("a1").to_string();
        destroy_event(&mut fix, "ev");
        create_event(&mut fix, "ev", "A");
        let any = fix.event_delta_since_any(&s0, "a1").unwrap();
        assert_eq!(any.updated, vec!["ev"]);
        assert!(any.created.is_empty() && any.destroyed.is_empty());
        assert_eq!(fix.event_delta_since(&s0, "A").unwrap().updated, vec!["ev"]);
    }

    /// Re-created under the same id in ANOTHER calendar: the calendar it
    /// was destroyed in still gets its tombstone, the other a create.
    #[test]
    fn recreate_in_another_calendar_tombstones_the_first() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        let s0 = fix.state_for("a1").to_string();
        destroy_event(&mut fix, "ev");
        create_event(&mut fix, "ev", "B");
        let a = fix.event_delta_since(&s0, "A").unwrap();
        assert_eq!(a.destroyed, vec!["ev"]);
        assert!(a.created.is_empty() && a.updated.is_empty());
        assert_eq!(fix.event_delta_since(&s0, "B").unwrap().created, vec!["ev"]);
    }

    /// Ops inside one transition have no order the id lists record, so
    /// the presence ends decide: destroy + create of one id in one diff
    /// is an update, create + destroy of a new id is nothing.
    #[test]
    fn one_transition_create_and_destroy_of_one_id_reads_by_its_ends() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        let s0 = fix.state_for("a1").to_string();
        fix.mutate(|f| {
            let old = f.events.remove(0);
            let mut new = old.clone();
            new.subject = "replacement".into();
            f.events.push(new);
            MutationDiff {
                event_created: vec!["ev".into()],
                event_destroyed: vec!["ev".into()],
                event_destroyed_parents: vec![old.calendar_id],
                ..MutationDiff::default()
            }
        });
        assert_eq!(
            fix.event_delta_since_any(&s0, "a1").unwrap().updated,
            vec!["ev"]
        );
        let s1 = fix.state_for("a1").to_string();
        fix.mutate(|_| MutationDiff {
            event_created: vec!["ghost".into()],
            event_destroyed: vec!["ghost".into()],
            event_destroyed_parents: vec!["A".into()],
            ..MutationDiff::default()
        });
        assert_eq!(
            fix.event_delta_since_any(&s1, "a1").unwrap(),
            DeltaSet::default()
        );
    }

    /// An email id reissued into ANOTHER thread: the email is an update
    /// (it existed at both ends), but its old thread lost its member and
    /// the new one gained it.
    #[test]
    fn email_reissued_into_another_thread_moves_the_threads() {
        let mut fix = load(Path::new("fixtures/jmap-small.toml")).unwrap();
        let seed = fix.state_for("account-1").to_string();
        let old_thread = fix
            .emails
            .iter()
            .find(|e| e.id == "email-001")
            .unwrap()
            .thread_id
            .clone();
        fix.mutate(|f| {
            let i = f.emails.iter().position(|e| e.id == "email-001").unwrap();
            let mut e = f.emails.remove(i);
            let acct = e.account_id.clone();
            e.thread_id = "t-new".into();
            f.emails.push(e);
            MutationDiff {
                email_destroyed: vec!["email-001".into()],
                email_destroyed_accounts: vec![acct],
                email_created: vec!["email-001".into()],
                ..MutationDiff::default()
            }
        });
        let walk = |kind| {
            fix.jmap_changes(kind, &seed, "account-1", None)
                .unwrap()
                .delta
        };
        let emails = walk(JmapChangesKind::Email);
        let threads = walk(JmapChangesKind::Thread);
        assert_eq!(emails.updated, vec!["email-001"]);
        assert!(emails.created.is_empty() && emails.destroyed.is_empty());
        assert_eq!(threads.destroyed, vec![old_thread]);
        assert_eq!(threads.created, vec!["t-new"]);
    }

    /// A change script may author `mock-event-N` ids; the mint learns
    /// them, and never hands out a live one.
    #[test]
    fn mint_event_id_skips_authored_and_live_ids() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        create_event(&mut fix, "mock-event-5", "A");
        assert_eq!(fix.mint_event_id(), "mock-event-6");
        fix.events[0].id = "mock-event-7".into();
        assert_eq!(fix.mint_event_id(), "mock-event-8");
    }

    /// Once the ring has evicted a transition, the seed no longer sits
    /// before the oldest retained one, so a walk from it would omit the
    /// evicted change; it must be unknown, like any evicted state.
    #[test]
    fn seed_is_unknown_once_the_ring_has_evicted() {
        let mut fix = parse(THREE_CALENDARS).unwrap();
        let seed = fix.state_for("a1").to_string();
        move_event(&mut fix, "ev", "B");
        assert!(fix.event_delta_since(&seed, "A").is_some());
        for i in 0..ChangeLog::MAX_TRANSITIONS {
            let to = if i % 2 == 0 { "C" } else { "B" };
            move_event(&mut fix, "ev", to);
        }
        assert!(fix.event_delta_since(&seed, "A").is_none());
        assert!(fix.event_delta_since_any(&seed, "a1").is_none());
        let head = fix.state_for("a1").to_string();
        assert_eq!(
            fix.event_delta_since_any(&head, "a1"),
            Some(DeltaSet::default())
        );
    }

    /// Account names are lookup keys (LOGIN, `#user/<name>/...`, EWS,
    /// Graph), compared case-insensitively, so a case variant collides.
    #[test]
    fn duplicate_account_name_rejected_case_insensitively() {
        let s = r#"
            name = "ma"
            [[account]]
            id = "a1"
            name = "Bob@example.com"
            is_personal = true
            primary = true
            [[account]]
            id = "a2"
            name = "bob@EXAMPLE.com"
            is_personal = true
        "#;
        let err = parse(s).unwrap_err();
        assert!(err.contains("duplicate account name"), "got: {err}");
        assert!(
            err.contains("\"a1\"") && err.contains("\"a2\""),
            "got: {err}"
        );
    }

    #[test]
    fn from_address_array_keeps_authored_order() {
        let source = MINIMAL.replace(
            r#"from = "alice@example.com""#,
            r#"from = [{ name = "Alice", email = "alice@example.com" }, "bea@example.com"]"#,
        );
        let fix = parse(&source).unwrap();
        let authors = &fix.emails[0].from;
        assert_eq!(authors.len(), 2);
        assert_eq!(authors[0].name.as_deref(), Some("Alice"));
        assert_eq!(authors[0].email, "alice@example.com");
        assert_eq!(authors[1].email, "bea@example.com");
    }

    #[test]
    fn full_address_table_form() {
        let s = MINIMAL.replace(
            r#"from = "alice@example.com""#,
            r#"from = { name = "Alice", email = "alice@example.com" }"#,
        );
        let fix = parse(&s).unwrap();
        let from = fix.emails[0].from.first().unwrap();
        assert_eq!(from.name.as_deref(), Some("Alice"));
        assert_eq!(from.email, "alice@example.com");
    }
}
