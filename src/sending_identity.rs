//! What a sending identity's address covers: the one rule behind the JMAP
//! submission checks ([`crate::jmap_submission`]: the From and MAIL FROM
//! an identity may send as, and the MAIL FROM derived for it) and the
//! fixture loader's `[[send_as]]` rules (which row is the account's own
//! primary, and that an account name is a concrete mailbox).
//!
//! An identity address is read through the mailbox grammar in
//! [`crate::addr_spec`] and is one of three things ([`Coverage`]): a
//! concrete mailbox, covering exactly the addresses that are that mailbox
//! (domain ASCII case-insensitively, local part exactly once unquoted, so
//! `alias@x` covers `"alias"@x` but not `Alias@x`); a wildcard, the BARE
//! local part `*` (RFC 8621 section 6), covering every mailbox at its
//! domain - a quoted `"*"` is the literal mailbox named `*`; or not a
//! mailbox at all, covering nothing. The address side must be a mailbox
//! too: a string that is not one is covered by nothing.
//!
//! The grammar is RFC 5321's `Mailbox`, so an RFC 5322 header
//! domain-literal that is not an RFC 5321 address literal (`a@[x]`) is
//! covered by nothing even in a From header.

use crate::addr_spec::AddrSpec;

/// What one identity address covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coverage<'a> {
    /// A concrete mailbox: covers exactly that mailbox.
    Mailbox(AddrSpec<'a>),
    /// `*@domain`: covers every mailbox at the domain, compared ASCII
    /// case-insensitively.
    Domain(&'a str),
    /// Not a mailbox: covers nothing.
    Nothing,
}

impl<'a> Coverage<'a> {
    /// Classify an identity address.
    pub fn of(identity: &'a str) -> Self {
        match AddrSpec::parse(identity) {
            Some(spec) if !spec.is_quoted() && spec.local() == "*" => Self::Domain(spec.domain()),
            Some(spec) => Self::Mailbox(spec),
            None => Self::Nothing,
        }
    }

    /// Whether this identity may send as `address`.
    pub fn permits(&self, address: &str) -> bool {
        let Some(address) = AddrSpec::parse(address) else {
            return false;
        };
        match self {
            Self::Mailbox(mailbox) => mailbox.same_mailbox(&address),
            Self::Domain(domain) => domain.eq_ignore_ascii_case(address.domain()),
            Self::Nothing => false,
        }
    }

    /// Whether this is exactly the mailbox `mailbox` - a concrete
    /// identity of it, never a wildcard that happens to cover it.
    pub fn is_mailbox(&self, mailbox: &AddrSpec<'_>) -> bool {
        matches!(self, Self::Mailbox(own) if own.same_mailbox(mailbox))
    }
}

/// Whether an identity whose address is `identity` may send as `address`.
pub fn identity_permits(identity: &str, address: &str) -> bool {
    Coverage::of(identity).permits(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_wildcards_match_any_local_part_at_their_domain() {
        assert!(identity_permits("*@Example.com", "anyone@example.COM"));
        assert!(identity_permits("me@example.com", "me@EXAMPLE.com"));
        assert!(!identity_permits("me@example.com", "Me@example.com"));
        assert!(!identity_permits("*@example.com", "me@sub.example.com"));
        assert!(!identity_permits("me@example.com", "not-an-address"));
        // A wildcard covers only addresses, not any string at its domain.
        assert!(!identity_permits("*@example.com", "@example.com"));
        assert!(!identity_permits("*@example.com", "a..b@example.com"));
    }

    #[test]
    fn quoted_local_parts_compare_unquoted() {
        assert!(identity_permits("alias@x.example", "\"alias\"@x.example"));
        assert!(identity_permits("\"alias\"@x.example", "alias@X.example"));
        assert!(identity_permits("\"a b\"@x.example", "\"a\\ b\"@x.example"));
        assert!(identity_permits(
            "\"a\\\"b\"@x.example",
            "\"a\\\"b\"@x.example"
        ));
        assert!(!identity_permits("alias@x.example", "\"Alias\"@x.example"));
        // An `@` inside a quoted local part is not the domain separator.
        assert!(identity_permits("\"a@b\"@x.example", "\"a@b\"@x.example"));
        assert!(!identity_permits("b@x.example", "\"a@b\"@x.example"));
        // A quoted star is a literal mailbox, not a wildcard.
        assert!(identity_permits("\"*\"@x.example", "*@x.example"));
        assert!(!identity_permits("\"*\"@x.example", "other@x.example"));
        assert!(identity_permits("*@x.example", "\"*\"@x.example"));
    }

    #[test]
    fn non_mailboxes_cover_and_are_covered_by_nothing() {
        assert_eq!(Coverage::of("not an address"), Coverage::Nothing);
        assert!(!identity_permits("not an address", "not an address"));
        // An RFC 5322 domain-literal that is no RFC 5321 address literal.
        assert_eq!(Coverage::of("a@[x]"), Coverage::Nothing);
        assert!(!identity_permits("*@x.example", "a@[x]"));
        assert!(identity_permits("a@[192.0.2.1]", "a@[192.0.2.1]"));
    }

    #[test]
    fn only_a_concrete_identity_is_a_mailbox() {
        let own = AddrSpec::parse("\"*\"@x.example").unwrap();
        assert!(Coverage::of("\"*\"@x.example").is_mailbox(&own));
        assert!(!Coverage::of("*@x.example").is_mailbox(&own));
        let own = AddrSpec::parse("sales@x.example").unwrap();
        assert!(Coverage::of("\"sales\"@X.example").is_mailbox(&own));
        assert!(!Coverage::of("Sales@x.example").is_mailbox(&own));
    }
}
