//! The blob ids the mock generates for an email, and the rule that keeps
//! each one naming a single email's bytes.
//!
//! Every generated id embeds the owning email's id: the whole message is
//! `blob-<id>`, the stored body slots `blob-<id>-text` /
//! `blob-<id>-html`, and the leaves of a raw MIME body
//! `blob-<id>-raw-body-<n>` / `blob-<id>-raw-attachment-<n>`, `<n>` a
//! canonical decimal index. These spellings are wire-visible and
//! byte-stable, so they stay as they are. The grammar is ambiguous only
//! through the email ids it embeds: email `x-html`'s whole message and
//! email `x`'s HTML part are both `blob-x-html`, and an authored
//! attachment may spell either. The JMAP download route resolves a blob
//! id by scanning, so such a pair would serve one email's bytes under an
//! id advertised for the other.
//!
//! By default authored attachments must be distinct within an account, even
//! on messages hidden by IMAP `\Deleted` that can become visible again.
//! A JMAP client can still reference an existing blob on multiple emails.
//!
//! Checks run at fixture load ([`load_alias`]), during a change-script
//! `email_create` ([`Fixture::new_email_alias`]) and in
//! [`Fixture::mint_email_id`], which also looks ahead to scripted creates.
//! An email id a Graph content edit retired
//! ([`Fixture::replaced_email_ids`]) counts as held for the rest of the
//! fixture epoch, so no later email reuses it or spells its blob ids: a
//! client may still hold its JMAP blob URLs.
//! The rule is syntactic (it does not ask whether the other email
//! really has an HTML part), so it holds whatever the email later becomes.
//! A public item carrying a former mailbox message holds its original
//! attachment ids until it retires. A restore checks those ids against
//! the generated namespace before putting the message back.

use std::collections::{HashMap, HashSet};

use super::{ChangeOp, Email, Fixture};

const PREFIX: &str = "blob-";
const RAW_BODY: &str = "-raw-body-";
const RAW_ATTACHMENT: &str = "-raw-attachment-";

/// The whole-message blob id of email `email_id`.
pub(crate) fn message(email_id: &str) -> String {
    format!("{PREFIX}{email_id}")
}

/// The blob id of a stored body slot (`text` or `html`).
pub(crate) fn body_slot(email_id: &str, slot: &str) -> String {
    format!("{PREFIX}{email_id}-{slot}")
}

/// The blob id of the `index`th text leaf of a raw MIME body.
pub(crate) fn raw_body(email_id: &str, index: u32) -> String {
    format!("{PREFIX}{email_id}{RAW_BODY}{index}")
}

/// The blob id of the `index`th part of a raw MIME body.
pub(crate) fn raw_attachment(email_id: &str, index: u32) -> String {
    format!("{PREFIX}{email_id}{RAW_ATTACHMENT}{index}")
}

/// The raw-body index `blob_id` names for email `email_id`, if it is one
/// of that email's raw-body ids. Only the canonical spelling matches, so
/// `-01` or `-+1` is not a second name for leaf 1.
pub(crate) fn raw_body_index(email_id: &str, blob_id: &str) -> Option<u32> {
    let digits = blob_id
        .strip_prefix(PREFIX)?
        .strip_prefix(email_id)?
        .strip_prefix(RAW_BODY)?;
    canonical_index(digits)?;
    digits.parse().ok()
}

/// The body slot `blob_id` names for email `email_id`, if it has the
/// slot shape (the caller judges whether the slot exists).
pub(crate) fn body_slot_of<'a>(email_id: &str, blob_id: &'a str) -> Option<&'a str> {
    blob_id
        .strip_prefix(PREFIX)?
        .strip_prefix(email_id)?
        .strip_prefix('-')
}

/// `digits` itself when it is a canonical decimal index: ASCII digits,
/// no leading zero unless it is `0`.
fn canonical_index(digits: &str) -> Option<&str> {
    let canonical = !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && (digits == "0" || !digits.starts_with('0'));
    canonical.then_some(digits)
}

/// The email id that `id` extends by a part suffix (`-text`, `-html`,
/// `-raw-body-<n>`, `-raw-attachment-<n>`), with that suffix. The
/// suffixes end differently, so at most one applies.
fn part_owner(id: &str) -> Option<(&str, &str)> {
    for slot in ["-text", "-html"] {
        if let Some(owner) = id.strip_suffix(slot) {
            return Some((owner, slot));
        }
    }
    let digits_at = id.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    canonical_index(&id[digits_at..])?;
    let head = &id[..digits_at];
    for part in [RAW_BODY, RAW_ATTACHMENT] {
        if let Some(owner) = head.strip_suffix(part) {
            return Some((owner, part.trim_end_matches('-')));
        }
    }
    None
}

/// The email ids `blob_id` is a generated blob id of: the whole message
/// of one, and possibly a part of another.
fn owners(blob_id: &str) -> impl Iterator<Item = &str> {
    let whole = blob_id.strip_prefix(PREFIX);
    let part = whole.and_then(part_owner).map(|(owner, _)| owner);
    whole.into_iter().chain(part)
}

/// `e`'s attachments unless they were parsed out of its own raw MIME
/// body (those carry `e`'s own raw-attachment ids by construction).
fn authored_attachments(e: &Email) -> &[super::Attachment] {
    if e.raw_mime.is_some() {
        &[]
    } else {
        &e.attachments
    }
}

/// The first alias among a freshly loaded fixture's emails.
pub(crate) fn load_alias(emails: &[Email], quirks: super::FixtureQuirks) -> Option<String> {
    let ids: HashSet<&str> = emails.iter().map(|e| e.id.as_str()).collect();
    let mut attachments = HashMap::new();
    for e in emails {
        if let Some(why) = suffix_alias(&e.id, |id| ids.contains(id)) {
            return Some(why);
        }
        if let Some(why) = attachment_alias(e, authored_attachments(e), |id| ids.contains(id)) {
            return Some(why);
        }
        if quirks.duplicate_attachment_ids {
            continue;
        }
        for a in authored_attachments(e) {
            let key = (&e.account_id, &a.blob_id);
            if let Some(other) = attachments.insert(key, e.id.as_str()) {
                return Some(duplicate_attachment(e, &a.blob_id, other));
            }
        }
    }
    None
}

fn duplicate_attachment(email: &Email, blob_id: &str, other: &str) -> String {
    format!(
        "email {:?}: duplicate attachment blob_id {blob_id:?} already used by email {other:?}",
        email.id
    )
}

/// Why `id` extends an existing email's id by a part suffix, if it does.
fn suffix_alias(id: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
    let (owner, part) = part_owner(id).filter(|(owner, _)| exists(owner))?;
    Some(format!(
        "email {id:?}: its whole-message blob id {:?} is also the {} blob id of email {owner:?}",
        message(id),
        part.trim_start_matches('-'),
    ))
}

/// Why one of these attachments spells a generated blob id of a held email.
fn attachment_alias(
    e: &Email,
    attachments: &[super::Attachment],
    held: impl Fn(&str) -> bool,
) -> Option<String> {
    attachments.iter().find_map(|a| {
        let owner = owners(&a.blob_id).find(|owner| held(owner))?;
        Some(format!(
            "email {:?}: attachment blob_id {:?} is a blob id the mock generates for email {owner:?}",
            e.id, a.blob_id
        ))
    })
}

impl Fixture {
    /// A carried message may return to a different account. Keep
    /// its original attachment ids reserved throughout the public move.
    fn carried_emails(&self) -> impl Iterator<Item = &Email> {
        self.public_items
            .iter()
            .filter(|item| !item.retired)
            .filter_map(|item| item.message.as_deref())
    }

    fn scripted_emails(&self) -> impl Iterator<Item = &Email> {
        self.change_script
            .iter()
            .flat_map(|step| &step.ops)
            .filter_map(|op| match op {
                ChangeOp::EmailCreate(email) => Some(email.as_ref()),
                _ => None,
            })
    }

    /// A minted `mock-email-N` has no part suffix of its own. Skip a
    /// scripted id, a scripted extension of it, or an attachment that
    /// would take any of its generated ids. Only the mint looks ahead:
    /// scripted creates can still reissue a deliberately retired id.
    pub(super) fn scripted_email_conflict(&self, id: &str) -> bool {
        self.scripted_emails().any(|e| {
            e.id == id
                || part_owner(&e.id).is_some_and(|(owner, _)| owner == id)
                || e.attachments
                    .iter()
                    .any(|a| owners(&a.blob_id).any(|owner| owner == id))
        })
    }

    pub(super) fn attachment_id_reserved(&self, id: &str) -> bool {
        self.emails
            .iter()
            .chain(self.carried_emails())
            .chain(self.scripted_emails())
            .any(|e| e.attachments.iter().any(|a| a.blob_id == id))
    }

    /// Check scripted creates against the live image, including earlier
    /// operations in the same step. Generated ids are fixture-wide, while
    /// JMAP resolves an authored attachment by account and blob id.
    pub(crate) fn new_email_alias(&self, email: &Email) -> Option<String> {
        if let Some(why) = self.id_alias(&email.id) {
            return Some(why);
        }
        let attachments = authored_attachments(email);
        for a in attachments {
            // The opt-in only relaxes the check between mailbox emails.
            // Public items still reserve the ids they will restore.
            let live = (!self.quirks.fixture.duplicate_attachment_ids)
                .then(|| self.emails_for(&email.account_id));
            if let Some(other) = live
                .into_iter()
                .flatten()
                .chain(self.carried_emails())
                .find(|e| e.attachments.iter().any(|b| b.blob_id == a.blob_id))
            {
                return Some(duplicate_attachment(email, &a.blob_id, &other.id));
            }
        }
        attachment_alias(email, attachments, |id| {
            id == email.id || self.email_id_held(id)
        })
    }

    /// Check the attachments a public item will restore under a fresh
    /// email id. Raw MIME attachments keep their original ids too, so
    /// here they can conflict with a different email's generated ids.
    /// The mint separately checks the fresh id against every carried
    /// attachment, including these.
    pub(crate) fn carried_attachment_alias(
        &self,
        email: &Email,
        destination_account: &str,
    ) -> Option<String> {
        // JMAP resolves attachment bytes in the destination account.
        // Reuse of the same stored blob there remains safe.
        for a in &email.attachments {
            if let Some(other) = self.emails_for(destination_account).find(|e| {
                e.attachments
                    .iter()
                    .any(|b| b.blob_id == a.blob_id && b.data != a.data)
            }) {
                return Some(duplicate_attachment(email, &a.blob_id, &other.id));
            }
        }
        attachment_alias(email, &email.attachments, |id| self.email_id_held(id))
    }

    /// Whether `id` is a live email's id or one a Graph content edit
    /// retired ([`Fixture::replaced_email_ids`]): either way its
    /// generated blob ids already name bytes a client may hold.
    fn email_id_held(&self, id: &str) -> bool {
        self.replaced_email_ids.contains(id) || self.emails.iter().any(|e| e.id == id)
    }

    /// The id half of [`Self::new_email_alias`]; what
    /// [`Self::mint_email_id`] skips on.
    pub(crate) fn id_alias(&self, id: &str) -> Option<String> {
        if self.replaced_email_ids.contains(id) {
            return Some(format!(
                "email {id:?}: the id named a message a Graph content edit replaced, and stays reserved"
            ));
        }
        if let Some(why) = suffix_alias(id, |owner| self.email_id_held(owner)) {
            return Some(why);
        }
        for held in &self.replaced_email_ids {
            if part_owner(held).is_some_and(|(owner, _)| owner == id) {
                return Some(format!(
                    "email {id:?}: a part blob id it would own is the whole-message blob id of replaced email {held:?}"
                ));
            }
        }
        for e in &self.emails {
            if part_owner(&e.id).is_some_and(|(owner, _)| owner == id) {
                return Some(format!(
                    "email {id:?}: a part blob id it would own is the whole-message blob id of email {:?}",
                    e.id
                ));
            }
        }
        for e in self.emails.iter().chain(self.carried_emails()) {
            if let Some(a) = e
                .attachments
                .iter()
                .find(|a| owners(&a.blob_id).any(|owner| owner == id))
            {
                return Some(format!(
                    "email {id:?}: attachment {:?} of email {:?} already spells a blob id it would own",
                    a.blob_id, e.id
                ));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_owner_parses_each_suffix_once() {
        assert_eq!(part_owner("x-text"), Some(("x", "-text")));
        assert_eq!(part_owner("x-html"), Some(("x", "-html")));
        assert_eq!(part_owner("x-raw-body-12"), Some(("x", "-raw-body")));
        assert_eq!(
            part_owner("x-raw-attachment-0"),
            Some(("x", "-raw-attachment"))
        );
        assert_eq!(part_owner("x-raw-body-01"), None);
        assert_eq!(part_owner("x-raw-body-"), None);
        assert_eq!(part_owner("mock-email-3"), None);
        assert_eq!(part_owner("email-html"), Some(("email", "-html")));
    }

    #[test]
    fn owners_lists_whole_message_then_part() {
        assert_eq!(owners("blob-x-html").collect::<Vec<_>>(), ["x-html", "x"]);
        assert_eq!(owners("blob-e1").collect::<Vec<_>>(), ["e1"]);
        assert_eq!(owners("uploadblob-1").count(), 0);
    }

    fn attach_fixture() -> Fixture {
        crate::fixture::load(std::path::Path::new("fixtures/jmap-attach.toml"))
            .expect("jmap-attach fixture")
    }

    fn toml_with_emails(ids: &[&str]) -> Result<Fixture, String> {
        let mut s = String::from(
            "name = \"t\"\n[[account]]\nid = \"a1\"\nname = \"a@example.com\"\n\
             [[mailbox]]\nid = \"mb\"\nname = \"Inbox\"\nrole = \"inbox\"\n",
        );
        for id in ids {
            s.push_str(&format!(
                "[[email]]\nid = \"{id}\"\nmailbox_ids = [\"mb\"]\n\
                 received_at = \"2026-01-15T10:00:00Z\"\nbody_text = \"x\"\n"
            ));
        }
        let raw: super::super::RawFixture = toml::from_str(&s).map_err(|e| e.to_string())?;
        super::super::normalize(raw)
    }

    #[test]
    fn loader_refuses_an_email_id_extending_another_by_a_part_suffix() {
        for alias in ["e1-text", "e1-html", "e1-raw-body-0", "e1-raw-attachment-3"] {
            let err = toml_with_emails(&["e1", alias]).expect_err(alias);
            assert!(err.contains(alias) && err.contains("\"e1\""), "{err}");
            // Declaration order does not matter.
            assert!(toml_with_emails(&[alias, "e1"]).is_err(), "{alias}");
        }
        // Not a generated spelling, so not an alias.
        toml_with_emails(&["e1", "e1-raw-body-01", "e1-texts", "e1-2"]).expect("no alias");
    }

    #[test]
    fn loader_refuses_an_authored_attachment_spelling_a_generated_id() {
        let f = attach_fixture();
        assert!(
            load_alias(&f.emails, f.quirks.fixture).is_none(),
            "the shipped fixture is clean"
        );
        for spelled in [
            "blob-email-001",
            "blob-email-001-html",
            "blob-email-001-raw-attachment-0",
        ] {
            let mut e = f.emails[0].clone();
            e.attachments[0].blob_id = spelled.to_string();
            let err = load_alias(&[e], f.quirks.fixture).expect(spelled);
            assert!(err.contains(spelled), "{err}");
        }
        // Another email's namespace too.
        let mut other = f.emails[0].clone();
        other.id = "email-002".to_string();
        let mut e = f.emails[0].clone();
        e.attachments[0].blob_id = "blob-email-002-text".to_string();
        assert!(load_alias(&[e, other], f.quirks.fixture).is_some());
    }

    #[test]
    fn duplicate_attachment_quirk_still_protects_generated_ids() {
        let mut f = attach_fixture();
        f.quirks.fixture.duplicate_attachment_ids = true;
        let mut e = f.emails[0].clone();
        e.id = "fresh".into();
        e.attachments[0].blob_id = message(&f.emails[0].id);
        assert!(f.new_email_alias(&e).is_some());
        f.emails.push(e);
        assert!(load_alias(&f.emails, f.quirks.fixture).is_some());
    }

    #[test]
    fn a_new_email_is_checked_in_both_directions() {
        let mut f = attach_fixture();
        let mut e = f.emails[0].clone();
        e.attachments.clear();

        // Extends a live id.
        e.id = "email-001-text".to_string();
        assert!(f.new_email_alias(&e).is_some());

        // A live id extends it.
        let mut longer = e.clone();
        longer.id = "x-html".to_string();
        f.emails.push(longer);
        e.id = "x".to_string();
        assert!(f.new_email_alias(&e).is_some());

        // A live authored attachment (`blob-att-001`) spells its whole message.
        e.id = "att-001".to_string();
        assert!(f.new_email_alias(&e).is_some());

        // Its own authored attachment spells a live email's blob id.
        e.id = "fresh".to_string();
        assert!(f.new_email_alias(&e).is_none());
        e.attachments = f.emails[0].attachments.clone();
        e.attachments[0].blob_id = "blob-email-001".to_string();
        assert!(f.new_email_alias(&e).is_some());
    }

    #[test]
    fn public_restore_cannot_introduce_competing_attachment_bytes() {
        let f = attach_fixture();
        let mut carried = f.emails[0].clone();
        carried.account_id = "other".into();
        carried.id = "carried".into();
        let destination = &f.emails[0].account_id;
        assert!(f.carried_attachment_alias(&carried, destination).is_none());
        carried.attachments[0].data.push(0);
        assert!(f.carried_attachment_alias(&carried, "other").is_none());
        let error = f.carried_attachment_alias(&carried, destination).unwrap();
        assert!(error.contains("blob-att-001"), "{error}");
    }

    #[test]
    fn mint_skips_a_candidate_an_attachment_already_spells() {
        let mut f = attach_fixture();
        let plain = f.clone().mint_email_id();
        f.emails[0].attachments[0].blob_id = message(&plain);
        let minted = f.mint_email_id();
        assert_ne!(minted, plain);
        assert!(f.id_alias(&minted).is_none());
    }

    #[test]
    fn a_replaced_email_id_stays_held_for_its_blob_ids() {
        let mut f = attach_fixture();
        f.replaced_email_ids.insert("gone".to_string());
        let mut e = f.emails[0].clone();
        e.attachments.clear();
        // The id itself, and an id whose whole message is a part of it.
        e.id = "gone".to_string();
        assert!(f.new_email_alias(&e).is_some());
        e.id = "gone-text".to_string();
        assert!(f.new_email_alias(&e).is_some());
        // An id one of whose parts is the replaced id's whole message.
        f.replaced_email_ids.insert("x-html".to_string());
        e.id = "x".to_string();
        assert!(f.new_email_alias(&e).is_some());
        // An authored attachment spelling one of its blob ids.
        e.id = "fresh".to_string();
        e.attachments = f.emails[0].attachments.clone();
        e.attachments[0].blob_id = "blob-gone-html".to_string();
        assert!(f.new_email_alias(&e).is_some());
    }

    #[test]
    fn raw_body_index_takes_only_the_canonical_spelling() {
        assert_eq!(raw_body_index("x", "blob-x-raw-body-1"), Some(1));
        assert_eq!(raw_body_index("x", "blob-x-raw-body-01"), None);
        assert_eq!(raw_body_index("x", "blob-x-raw-body-+1"), None);
        assert_eq!(raw_body_index("x", &raw_body("x", 7)), Some(7));
    }
}
