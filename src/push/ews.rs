//! EWS streaming subscriptions and their pending notifications.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use super::AccountPush;
use crate::fixture::{Email, Fixture, RecordKind, Role, Transition};

/// A mailbox item's change as seen from one real parent folder.
#[derive(Debug, Clone)]
pub struct EwsItemEvent {
    pub(crate) kind: EwsEventKind,
    pub(crate) item_id: String,
    pub(crate) folder_id: String,
    pub(crate) old_folder_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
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
    pub(crate) item: EwsItemEvent,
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
    folders: Option<HashSet<String>>,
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
        folders: Option<HashSet<String>>,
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
            for (index, item) in push.ews_events.iter().enumerate() {
                if sub.event_names.contains(item.kind.element_name())
                    && sub.folders.as_ref().is_none_or(|folders| {
                        folders.contains(&item.folder_id)
                            || item
                                .old_folder_id
                                .as_ref()
                                .is_some_and(|old| folders.contains(old))
                    })
                {
                    sub.events.push(QueuedEvent {
                        watermark: format!("W{}:{index}", push.state),
                        item: item.clone(),
                        timestamp,
                    });
                }
            }
        }
    }
}

/// Project from the same before/after image as the committed step. A folder
/// with multiple memberships is expressed as changes in the affected folders.
pub(crate) fn item_events(
    before: &[Email],
    fixture: &Fixture,
    transition: &Transition,
) -> BTreeMap<String, Vec<EwsItemEvent>> {
    let touched: Vec<_> = transition
        .presence
        .iter()
        .filter(|presence| presence.kind == RecordKind::GraphMessage)
        .collect();
    if touched.is_empty() {
        return BTreeMap::new();
    }
    let prior = by_graph_id(before);
    let current = by_graph_id(&fixture.emails);
    let outgoing: HashSet<_> = fixture
        .mailboxes
        .iter()
        .filter(|folder| matches!(folder.role, Some(Role::Drafts | Role::Sent)))
        .map(|folder| folder.id.as_str())
        .collect();
    let mut events = BTreeMap::<String, Vec<EwsItemEvent>>::new();

    for change in touched {
        let item_id = change.id.as_str();
        let old = change
            .before
            .as_ref()
            .and_then(|place| prior.get(&(item_id, place.account_id.as_str())))
            .copied();
        let new = change
            .after
            .as_ref()
            .and_then(|place| current.get(&(item_id, place.account_id.as_str())))
            .copied();
        let old_folders = memberships(old);
        let new_folders = memberships(new);
        if old_folders.len() == 1
            && new_folders.len() == 1
            && let (Some(old), Some(new)) = (old_folders.first(), new_folders.first())
            && old.0 == new.0
            && old.1 != new.1
        {
            events
                .entry(new.0.to_string())
                .or_default()
                .push(EwsItemEvent {
                    kind: EwsEventKind::Moved,
                    item_id: item_id.to_string(),
                    folder_id: new.1.to_string(),
                    old_folder_id: Some(old.1.to_string()),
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
            list.push(EwsItemEvent {
                kind,
                item_id: item_id.to_string(),
                folder_id: folder.to_string(),
                old_folder_id: None,
            });
            if old.is_none()
                && !outgoing.contains(folder)
                && new
                    .is_some_and(|email| !email.keywords.iter().any(|keyword| keyword == "$draft"))
            {
                list.push(EwsItemEvent {
                    kind: EwsEventKind::NewMail,
                    item_id: item_id.to_string(),
                    folder_id: folder.to_string(),
                    old_folder_id: None,
                });
            }
        }
    }
    events
}

fn by_graph_id(emails: &[Email]) -> HashMap<(&str, &str), &Email> {
    emails
        .iter()
        .map(|email| ((email.graph_id(), email.account_id.as_str()), email))
        .collect()
}

fn memberships(email: Option<&Email>) -> BTreeSet<(&str, &str)> {
    let Some(email) = email else {
        return BTreeSet::new();
    };
    email
        .mailbox_ids
        .iter()
        .map(|id| (email.account_id.as_str(), id.as_str()))
        .collect()
}
