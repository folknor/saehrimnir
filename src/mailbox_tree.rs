use std::collections::{HashMap, HashSet};

use crate::fixture::{Fixture, Mailbox, Role};

/// Check a prospective single-edge reparenting on the live tree. Callers
/// resolve the source and destination and apply the move under the same guard.
pub(crate) fn check_reparent<'a>(
    fixture: &'a Fixture,
    account_id: &str,
    source_id: &str,
    mut parent_id: Option<&'a str>,
) -> Result<(), &'static str> {
    let mut visited = HashSet::new();
    while let Some(id) = parent_id {
        if id == source_id || !visited.insert(id) {
            return Err("would leave a parent cycle");
        }
        let parent = fixture
            .mailbox_by_id(id)
            .filter(|mailbox| mailbox.account_id == account_id)
            .ok_or("has an invalid parent chain")?;
        parent_id = parent.parent_id.as_deref();
    }
    Ok(())
}

pub const SHARED_NAMESPACE_PREFIX: &str = "#user/";

/// The hierarchy delimiter and the escape introducer must round-trip
/// inside a component as well as in names entered through IMAP.
pub(crate) fn encode_component(name: &str) -> String {
    name.replace('~', "~7E").replace('/', "~2F")
}

fn imap_component(name: &str, root: bool) -> String {
    if root && (name.eq_ignore_ascii_case("INBOX") || name.eq_ignore_ascii_case("#user")) {
        return format!("~00{name}");
    }
    encode_component(name)
}

/// Accept only spellings that project back to the same personal path.
pub(crate) fn decode_imap_leaf(wire: &str, root: bool) -> Option<String> {
    let literal = wire.strip_prefix("~00").unwrap_or(wire);
    let mut pieces = literal.split('~');
    let mut name = pieces.next()?.to_string();
    for piece in pieces {
        let escape = piece.get(..2)?;
        if escape.eq_ignore_ascii_case("2f") {
            name.push('/');
        } else if escape.eq_ignore_ascii_case("7e") {
            name.push('~');
        } else {
            return None;
        }
        name.push_str(&piece[2..]);
    }
    (!name.is_empty() && imap_component(&name, root).eq_ignore_ascii_case(wire)).then_some(name)
}

pub(crate) fn imap_paths<'a>(
    mailboxes: impl IntoIterator<Item = &'a Mailbox>,
) -> Result<HashMap<&'a str, String>, String> {
    paths(&mailboxes.into_iter().collect::<Vec<_>>(), true)
}

pub(crate) fn gmail_paths<'a>(
    mailboxes: impl IntoIterator<Item = &'a Mailbox>,
) -> Result<HashMap<&'a str, String>, String> {
    paths(&mailboxes.into_iter().collect::<Vec<_>>(), false)
}

/// Build each path after its parent. A stored Inbox parent is still
/// walked for ancestry validation even though IMAP anchors Inbox at
/// the namespace root, and its descendants start at that anchor.
fn paths<'a>(mailboxes: &[&'a Mailbox], imap: bool) -> Result<HashMap<&'a str, String>, String> {
    let by_id: HashMap<_, _> = mailboxes.iter().map(|m| (m.id.as_str(), *m)).collect();
    let mut projected = HashMap::<&str, String>::new();
    for &mailbox in mailboxes {
        let mut visits = HashSet::new();
        let mut chain = Vec::new();
        let mut cursor = Some(mailbox);
        let mut path = String::new();
        while let Some(m) = cursor {
            if let Some(parent_path) = projected.get(m.id.as_str()) {
                path.clone_from(parent_path);
                break;
            }
            if !visits.insert(m.id.as_str()) {
                return Err(format!("mailbox {:?} would leave a parent cycle", m.id));
            }
            chain.push(m);
            cursor = match m.parent_id.as_deref() {
                Some(id) => Some(
                    by_id
                        .get(id)
                        .copied()
                        .filter(|parent| parent.account_id == m.account_id)
                        .ok_or_else(|| {
                            format!("mailbox {:?} has an invalid parent {id:?}", m.id)
                        })?,
                ),
                None => None,
            };
        }

        for m in chain.into_iter().rev() {
            if imap && m.role == Some(Role::Inbox) {
                path = "INBOX".to_string();
            } else {
                let root = path.is_empty();
                if !root {
                    path.push('/');
                }
                if imap {
                    path.push_str(&imap_component(&m.name, root));
                } else {
                    path.push_str(&m.name);
                }
            }
            projected.insert(&m.id, path.clone());
        }
    }
    Ok(projected)
}

/// The shared forest invariant is judged on live records after all
/// staged mailbox edits have been applied.
pub(crate) fn validate(mailboxes: &[Mailbox]) -> Result<(), String> {
    let mut names = HashSet::new();
    let mut roles = HashSet::new();
    for m in mailboxes {
        if m.name.is_empty() || m.name.contains('\0') {
            return Err(format!(
                "mailbox {:?} needs a non-empty name without NUL",
                m.id
            ));
        }
        if !names.insert((&m.account_id, &m.parent_id, m.name.to_ascii_lowercase())) {
            return Err(format!(
                "a sibling mailbox already uses the name {:?}",
                m.name
            ));
        }
        if let Some(role) = m.role
            && !roles.insert((&m.account_id, role.as_str()))
        {
            return Err(format!(
                "mailbox role {:?} is already in use",
                role.as_str()
            ));
        }
    }
    let imap = imap_paths(mailboxes)?;
    let gmail = gmail_paths(mailboxes)?;
    let mut imap_keys = HashSet::new();
    let mut gmail_keys = HashSet::new();
    for m in mailboxes {
        let path = &imap[m.id.as_str()];
        if !imap_keys.insert((&m.account_id, path.to_ascii_lowercase())) {
            return Err(format!("IMAP path {path:?} is already in use"));
        }
        let label = &gmail[m.id.as_str()];
        if m.role.is_none() && !gmail_keys.insert((&m.account_id, label.to_ascii_lowercase())) {
            return Err(format!("Gmail label name {label:?} is already in use"));
        }
    }
    Ok(())
}
