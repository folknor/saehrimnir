//! EWS streaming subscriptions and their pending notifications.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use super::AccountPush;
use crate::fixture::{Email, Fixture, Mailbox, Presence, RecordKind, Role};
use crate::graph::exchange_ids;

/// An item or folder change with its parent at the relevant transition end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EwsEvent {
    pub(crate) kind: EwsEventKind,
    pub(crate) object: EventObject,
    pub(crate) parent: FolderId,
    pub(crate) old_parent: Option<FolderId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EventObject {
    Item(String),
    Folder(FolderId),
}

#[derive(Debug, Clone, Eq, Hash, PartialEq)]
pub(crate) enum FolderId {
    Mailbox(String),
    Root(String),
}

impl FolderId {
    pub(crate) fn handle(&self) -> String {
        match self {
            Self::Mailbox(id) => exchange_ids::encode(id),
            // The suffix sits outside the hex grammar for mailbox records
            // and inside the ews. namespace reserved from public records.
            Self::Root(account) => format!("{}.root", exchange_ids::encode(account)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EwsEventKind {
    NewMail,
    Created,
    Modified,
    Deleted,
    Moved,
}

impl EwsEventKind {
    pub(crate) fn element_name(self) -> &'static str {
        match self {
            Self::NewMail => "NewMailEvent",
            Self::Created => "CreatedEvent",
            Self::Modified => "ModifiedEvent",
            Self::Deleted => "DeletedEvent",
            Self::Moved => "MovedEvent",
        }
    }
}

#[derive(Clone)]
pub(crate) struct QueuedEvent {
    pub(crate) watermark: String,
    pub(crate) event: EwsEvent,
    pub(crate) timestamp: jiff::Timestamp,
}

pub(crate) struct Notifications<'a> {
    pub(crate) id: &'a str,
    pub(crate) events: Vec<QueuedEvent>,
}

#[derive(Debug, Default)]
pub(crate) struct PollError<'a> {
    pub(crate) denied: bool,
    pub(crate) failed_ids: Vec<&'a str>,
}

pub(crate) enum SubscriptionError {
    Unknown,
    Denied,
}

struct Subscription {
    account_id: String,
    folders: Option<HashSet<FolderId>>,
    event_names: HashSet<String>,
    events: Vec<QueuedEvent>,
}

impl Subscription {
    fn authorize(&self, owner: Option<&str>) -> Result<(), SubscriptionError> {
        if owner.is_some_and(|owner| owner != self.account_id) {
            Err(SubscriptionError::Denied)
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
pub(crate) struct Subscriptions(Mutex<HashMap<String, Subscription>>);

impl Subscriptions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Subscription>> {
        self.0.lock().expect("EWS subscriptions lock poisoned")
    }

    pub(crate) fn create(
        &self,
        id: String,
        account_id: String,
        folders: Option<HashSet<FolderId>>,
        event_names: HashSet<String>,
    ) {
        self.lock().insert(
            id,
            Subscription {
                account_id,
                folders,
                event_names,
                events: Vec::new(),
            },
        );
    }

    pub(crate) fn remove(&self, id: &str, owner: Option<&str>) -> Result<(), SubscriptionError> {
        let mut subscriptions = self.lock();
        subscriptions
            .get(id)
            .ok_or(SubscriptionError::Unknown)?
            .authorize(owner)?;
        subscriptions.remove(id);
        Ok(())
    }

    /// Validate the whole batch before moving any queued events out.
    pub(crate) fn poll<'a>(
        &self,
        ids: &'a [String],
        owner: Option<&str>,
    ) -> Result<Vec<Notifications<'a>>, PollError<'a>> {
        let mut subscriptions = self.lock();
        let mut error = PollError::default();
        let mut seen = HashSet::new();
        let ids: Vec<_> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| seen.insert(*id))
            .collect();
        for &id in &ids {
            let access = subscriptions
                .get(id)
                .ok_or(SubscriptionError::Unknown)
                .and_then(|sub| sub.authorize(owner));
            if let Err(reason) = access {
                error.denied |= matches!(reason, SubscriptionError::Denied);
                if !id.is_empty() {
                    error.failed_ids.push(id);
                }
            }
        }
        if ids.is_empty() || seen.contains("") || !error.failed_ids.is_empty() {
            return Err(error);
        }
        Ok(ids
            .into_iter()
            .filter_map(|id| {
                let sub = subscriptions.get_mut(id)?;
                (!sub.events.is_empty()).then(|| Notifications {
                    id,
                    events: std::mem::take(&mut sub.events),
                })
            })
            .collect())
    }

    pub(super) fn clear(&self) {
        self.lock().clear();
    }

    pub(super) fn emit(&self, push: &AccountPush) {
        if push.ews_events.is_empty() {
            return;
        }
        // Gmail history id is the account transition counter plus one.
        let counter = i64::try_from(push.history_id.saturating_sub(1)).unwrap_or(i64::MAX);
        let seconds = 1_767_225_600_i64.saturating_add(counter); // 2026-01-01T00:00:00Z
        let timestamp = jiff::Timestamp::from_second(seconds).unwrap_or(jiff::Timestamp::MAX);
        let mut subscriptions = self.lock();
        for sub in subscriptions
            .values_mut()
            .filter(|sub| sub.account_id == push.account_id)
        {
            for (index, event) in push.ews_events.iter().enumerate() {
                if sub.event_names.contains(event.kind.element_name())
                    && sub.folders.as_ref().is_none_or(|folders| {
                        folders.contains(&event.parent)
                            || event
                                .old_parent
                                .as_ref()
                                .is_some_and(|old| folders.contains(old))
                            || matches!(&event.object, EventObject::Folder(id) if folders.contains(id))
                    })
                {
                    sub.events.push(QueuedEvent {
                        watermark: format!("W{}:{index}", push.state),
                        event: event.clone(),
                        timestamp,
                    });
                }
            }
        }
    }
}

/// The EWS-visible mailbox inventory at the last transition. Keep only
/// the item memberships and folder records needed to project net changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MailState {
    items: BTreeMap<(String, String), Vec<String>>,
    folders: BTreeMap<String, Mailbox>,
}

impl MailState {
    pub(crate) fn new(fixture: &Fixture) -> Self {
        Self {
            items: fixture
                .emails
                .iter()
                .map(|email| {
                    (
                        (email.graph_id().to_string(), email.account_id.clone()),
                        email.mailbox_ids.clone(),
                    )
                })
                .collect(),
            folders: fixture
                .mailboxes
                .iter()
                .map(|folder| (folder.id.clone(), folder.clone()))
                .collect(),
        }
    }

    /// Keep item event ordinals stable and append folder events to the
    /// same per-account queue.
    pub(crate) fn observe(
        &mut self,
        fixture: &Fixture,
        presence: &[Presence],
    ) -> BTreeMap<String, Vec<EwsEvent>> {
        let mut events = item_events(&mut self.items, fixture, presence);
        append_folder_events(&mut events, &mut self.folders, &fixture.mailboxes, presence);
        events
    }
}

fn item_events(
    prior: &mut BTreeMap<(String, String), Vec<String>>,
    fixture: &Fixture,
    presence: &[Presence],
) -> BTreeMap<String, Vec<EwsEvent>> {
    let touched: Vec<_> = presence
        .iter()
        .filter(|presence| presence.kind == RecordKind::GraphMessage)
        .collect();
    if touched.is_empty() {
        return BTreeMap::new();
    }
    let current = by_graph_id(&fixture.emails);
    let outgoing: HashSet<_> = fixture
        .mailboxes
        .iter()
        .filter(|folder| matches!(folder.role, Some(Role::Drafts | Role::Sent)))
        .map(|folder| folder.id.as_str())
        .collect();
    let mut events = BTreeMap::<String, Vec<EwsEvent>>::new();

    for change in touched {
        let item_id = change.id.as_str();
        let old_account = change
            .before
            .as_ref()
            .map(|place| place.account_id.as_str());
        let old =
            old_account.and_then(|account| prior.remove(&(change.id.clone(), account.to_string())));
        let new = change
            .after
            .as_ref()
            .and_then(|place| current.get(&(item_id, place.account_id.as_str())))
            .copied();
        if let Some(email) = new {
            prior.insert(
                (change.id.clone(), email.account_id.clone()),
                email.mailbox_ids.clone(),
            );
        }
        let old_folders = memberships(old_account.zip(old.as_deref()));
        let new_folders =
            memberships(new.map(|email| (email.account_id.as_str(), email.mailbox_ids.as_slice())));
        if old_folders.len() == 1
            && new_folders.len() == 1
            && let (Some(old), Some(new)) = (old_folders.first(), new_folders.first())
            && old.0 == new.0
            && old.1 != new.1
        {
            events.entry(new.0.to_string()).or_default().push(EwsEvent {
                kind: EwsEventKind::Moved,
                object: EventObject::Item(item_id.to_string()),
                parent: FolderId::Mailbox(new.1.to_string()),
                old_parent: Some(FolderId::Mailbox(old.1.to_string())),
            });
            continue;
        }
        for &(account, folder) in old_folders.union(&new_folders) {
            let kind = match (
                old_folders.contains(&(account, folder)),
                new_folders.contains(&(account, folder)),
            ) {
                (true, true) => EwsEventKind::Modified,
                (true, false) => EwsEventKind::Deleted,
                (false, _) => EwsEventKind::Created,
            };
            let list = events.entry(account.to_string()).or_default();
            list.push(EwsEvent {
                kind,
                object: EventObject::Item(item_id.to_string()),
                parent: FolderId::Mailbox(folder.to_string()),
                old_parent: None,
            });
            if old.is_none()
                && !outgoing.contains(folder)
                && new
                    .is_some_and(|email| !email.keywords.iter().any(|keyword| keyword == "$draft"))
            {
                list.push(EwsEvent {
                    kind: EwsEventKind::NewMail,
                    object: EventObject::Item(item_id.to_string()),
                    parent: FolderId::Mailbox(folder.to_string()),
                    old_parent: None,
                });
            }
        }
    }
    events
}

fn append_folder_events(
    events: &mut BTreeMap<String, Vec<EwsEvent>>,
    before: &mut BTreeMap<String, Mailbox>,
    after: &[Mailbox],
    presence: &[Presence],
) {
    let mut changed = presence
        .iter()
        .filter(|change| change.kind == RecordKind::Mailbox)
        .peekable();
    if changed.peek().is_none() {
        return;
    }
    let after: HashMap<_, _> = after.iter().map(|m| (m.id.as_str(), m)).collect();
    for change in changed {
        let old = before.remove(&change.id);
        let new = after.get(change.id.as_str()).copied();
        if let Some(folder) = new {
            before.insert(change.id.clone(), folder.clone());
        }
        match (old.as_ref(), new) {
            (Some(old), Some(new)) if old.account_id != new.account_id => {
                append_folder_event(events, Some(old), None);
                append_folder_event(events, None, Some(new));
            }
            _ => append_folder_event(events, old.as_ref(), new),
        }
    }
}

fn append_folder_event(
    events: &mut BTreeMap<String, Vec<EwsEvent>>,
    before: Option<&Mailbox>,
    after: Option<&Mailbox>,
) {
    let (kind, folder, old_parent) = match (before, after) {
        (None, Some(new)) => (EwsEventKind::Created, new, None),
        (Some(old), None) => (EwsEventKind::Deleted, old, None),
        (Some(old), Some(new)) if old.parent_id != new.parent_id => {
            (EwsEventKind::Moved, new, Some(folder_parent(old)))
        }
        // Item counts and IMAP UID resets leave the mailbox row untouched.
        (Some(old), Some(new)) if old != new => (EwsEventKind::Modified, new, None),
        _ => return,
    };
    events
        .entry(folder.account_id.clone())
        .or_default()
        .push(EwsEvent {
            kind,
            object: EventObject::Folder(FolderId::Mailbox(folder.id.clone())),
            parent: folder_parent(folder),
            old_parent,
        });
}

fn folder_parent(folder: &Mailbox) -> FolderId {
    match &folder.parent_id {
        Some(id) => FolderId::Mailbox(id.clone()),
        None => FolderId::Root(folder.account_id.clone()),
    }
}

fn by_graph_id(emails: &[Email]) -> HashMap<(&str, &str), &Email> {
    emails
        .iter()
        .map(|email| ((email.graph_id(), email.account_id.as_str()), email))
        .collect()
}

fn memberships<'a>(item: Option<(&'a str, &'a [String])>) -> BTreeSet<(&'a str, &'a str)> {
    let Some((account, folders)) = item else {
        return BTreeSet::new();
    };
    folders.iter().map(|id| (account, id.as_str())).collect()
}
