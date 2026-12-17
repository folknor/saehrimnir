//! The one mailbox-address grammar: RFC 5321 4.1.2 `Mailbox`
//! (`Local-part "@" ( Domain / address-literal )`), parsed component by
//! component and never scanned for a delimiter, so a `>`, `"` or `@`
//! inside a quoted local part and a `:` or `>` inside an address literal
//! stay part of the address.
//!
//! Every address the mock judges goes through it: the SMTP `MAIL FROM` /
//! `RCPT TO` path ([`crate::smtp_path`] keeps only the path syntax around
//! it - brackets, the null path, source routes, `Postmaster`), JMAP
//! envelope addresses and identity coverage ([`crate::sending_identity`],
//! [`crate::jmap_submission`]), and fixture account names and
//! `[[send_as]]` rows.
//!
//! A parsed [`AddrSpec`] carries both forms its callers need: the
//! spelling exactly as written (SMTP captures it verbatim) and the local
//! part as a value, a quoted-string's DQUOTEs and quoted-pair backslashes
//! removed, so `"alias"` and `alias` are one local part (RFC 5322
//! 3.4.1). Mailbox equality ([`AddrSpec::same_mailbox`]) compares the
//! domain ASCII case-insensitively and the decoded local part exactly:
//! RFC 5321 2.4 leaves local-part case to the receiving host, so a mock
//! cannot fold it.
//!
//! Address literals are checked strictly: an IPv4 literal by `Snum`, an
//! IPv6 literal by RFC 5321's own `IPv6-addr` grammar (not a platform
//! address parser), anything else as a tagged General-address-literal.
//! RFC 5322's looser header `domain-literal` (`a@[x]`) is therefore not an
//! address here, in a From header as much as in an envelope.
//!
//! Deliberate leniency, stated so it is not mistaken for a check: any
//! non-ASCII character counts as a letter in a local part, a quoted
//! string and a domain label (RFC 6531 allows UTF-8 there; IDNA U-label
//! validity is not checked), and a general address literal's tag is not
//! checked against the IANA registry.
//!
//! Refusal reasons are fixed ASCII text, never an echo of the input, so
//! the SMTP layer can put them in a reply line as they are.

use std::borrow::Cow;

/// One mailbox address. See the module docs for the grammar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddrSpec<'a> {
    spelling: &'a str,
    local: Cow<'a, str>,
    quoted: bool,
    domain: &'a str,
}

impl<'a> AddrSpec<'a> {
    /// Parse a whole string as one mailbox; `None` when it is not one.
    pub fn parse(s: &'a str) -> Option<Self> {
        match Self::parse_prefix(s) {
            Ok((spec, len)) if len == s.len() => Some(spec),
            _ => None,
        }
    }

    /// Parse the mailbox that starts `s`, returning it and the number of
    /// bytes it spans; whatever follows is the caller's (the SMTP path's
    /// closing `>`). The error is a fixed ASCII reason.
    pub fn parse_prefix(s: &'a str) -> Result<(Self, usize), &'static str> {
        let mut p = Cursor { s, pos: 0 };
        let (local, quoted) = p.local_part()?;
        p.expect('@', "the mailbox has no '@' after its local part")?;
        let domain_start = p.pos;
        if p.peek() == Some('[') {
            p.address_literal()?;
        } else {
            p.domain()?;
        }
        let spec = Self {
            spelling: &s[..p.pos],
            local,
            quoted,
            domain: &s[domain_start..p.pos],
        };
        Ok((spec, p.pos))
    }

    /// The address exactly as written.
    pub fn spelling(&self) -> &'a str {
        self.spelling
    }

    /// The local part as a value (quoting and escapes removed).
    pub fn local(&self) -> &str {
        &self.local
    }

    /// Whether the local part was written as a quoted-string.
    pub fn is_quoted(&self) -> bool {
        self.quoted
    }

    /// The domain as written: LDH labels or a bracketed address literal.
    pub fn domain(&self) -> &'a str {
        self.domain
    }

    /// Whether two addresses name one mailbox: the domain compared ASCII
    /// case-insensitively, the decoded local part exactly.
    pub fn same_mailbox(&self, other: &AddrSpec<'_>) -> bool {
        self.local == other.local && self.domain.eq_ignore_ascii_case(other.domain)
    }
}

/// Whether two address strings name one mailbox: as mailboxes when both
/// parse, else as identical strings.
pub fn same_mailbox(a: &str, b: &str) -> bool {
    match (AddrSpec::parse(a), AddrSpec::parse(b)) {
        (Some(a), Some(b)) => a.same_mailbox(&b),
        _ => a == b,
    }
}

/// Parse the domain name that starts `s` (`sub-domain *("."
/// sub-domain)`, no address literal - the production an SMTP source
/// route's `At-domain` takes), returning the number of bytes it spans.
pub fn domain_prefix(s: &str) -> Result<usize, &'static str> {
    let mut p = Cursor { s, pos: 0 };
    p.domain()?;
    Ok(p.pos)
}

struct Cursor<'a> {
    s: &'a str,
    pos: usize,
}

type Parsed<T> = Result<T, &'static str>;

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<char> {
        self.s[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, want: char) -> bool {
        if self.peek() == Some(want) {
            self.pos += want.len_utf8();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, want: char, why: &'static str) -> Parsed<()> {
        if self.eat(want) { Ok(()) } else { Err(why) }
    }

    /// `Dot-string / Quoted-string`, returning the decoded value and
    /// whether it was quoted.
    fn local_part(&mut self) -> Parsed<(Cow<'a, str>, bool)> {
        if self.eat('"') {
            let mut value = String::new();
            loop {
                match self.bump() {
                    Some('"') => return Ok((Cow::Owned(value), true)),
                    Some('\\') => match self.bump() {
                        Some(c @ ' '..='~') => value.push(c),
                        _ => return Err("a backslash in a quoted local part escapes nothing"),
                    },
                    Some(c) if is_qtext(c) => value.push(c),
                    Some(_) => return Err("a quoted local part holds a character it may not"),
                    None => return Err("the quoted local part is not closed"),
                }
            }
        }
        let start = self.pos;
        loop {
            let atom_start = self.pos;
            while self.peek().is_some_and(is_atext) {
                self.bump();
            }
            if self.pos == atom_start {
                return Err("the local part is not a dot-string or a quoted string");
            }
            if !self.eat('.') {
                return Ok((Cow::Borrowed(&self.s[start..self.pos]), false));
            }
        }
    }

    /// `sub-domain *("." sub-domain)`, each `Let-dig [Ldh-str]`.
    fn domain(&mut self) -> Parsed<()> {
        loop {
            let label_start = self.pos;
            let mut last = None;
            while let Some(c) = self.peek().filter(|&c| is_let_dig(c) || c == '-') {
                if self.pos == label_start && c == '-' {
                    return Err("a domain label starts with '-'");
                }
                last = Some(c);
                self.bump();
            }
            match last {
                None => return Err("a domain label is empty"),
                Some('-') => return Err("a domain label ends with '-'"),
                Some(_) => {}
            }
            if !self.eat('.') {
                return Ok(());
            }
        }
    }

    /// `"[" ( IPv4-address-literal / IPv6-address-literal /
    /// General-address-literal ) "]"`. `dcontent` excludes `[`, `\` and
    /// `]`, so the first `]` closes the literal.
    fn address_literal(&mut self) -> Parsed<()> {
        self.expect('[', "an address literal must start with '['")?;
        let start = self.pos;
        loop {
            match self.bump() {
                Some(']') => break,
                Some(c) if is_dcontent(c) => {}
                Some(_) => return Err("an address literal holds a character it may not"),
                None => return Err("the address literal is not closed"),
            }
        }
        let literal = &self.s[start..self.pos - 1];
        if literal.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return if is_ipv4(literal) {
                Ok(())
            } else {
                Err("a dotted address literal is not an IPv4 address")
            };
        }
        let Some((tag, content)) = literal.split_once(':') else {
            return Err("an address literal is neither an IP address nor tagged");
        };
        if tag.eq_ignore_ascii_case("IPv6") {
            return if is_ipv6(content) {
                Ok(())
            } else {
                Err("an IPv6 address literal is not an RFC 5321 IPv6 address")
            };
        }
        // `Standardized-tag = Ldh-str = *( ALPHA / DIGIT / "-" ) Let-dig`.
        let tag_ok = tag.ends_with(|c: char| c.is_ascii_alphanumeric())
            && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !tag_ok || content.is_empty() {
            return Err("a general address literal is not tag ':' content");
        }
        Ok(())
    }
}

/// RFC 5321 `atext` (RFC 5322 3.2.3), widened to non-ASCII by RFC 6531.
fn is_atext(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~".contains(c) || !c.is_ascii()
}

/// `qtextSMTP`: printable ASCII but `"` and `\`, plus space; non-ASCII
/// per RFC 6531.
fn is_qtext(c: char) -> bool {
    matches!(c, ' '..='!' | '#'..='[' | ']'..='~') || !c.is_ascii()
}

/// `Let-dig`, with non-ASCII admitted for RFC 6531 U-labels.
fn is_let_dig(c: char) -> bool {
    c.is_ascii_alphanumeric() || !c.is_ascii()
}

/// `dcontent`: printable ASCII but `[`, `\` and `]`.
fn is_dcontent(c: char) -> bool {
    matches!(c, '!'..='Z' | '^'..='~')
}

/// `Snum 3("." Snum)`, `Snum` one to three digits worth at most 255.
fn is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            (1..=3).contains(&p.len())
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|n| n <= 255)
        })
}

/// RFC 5321 4.1.3 `IPv6-addr`: `IPv6-full / IPv6-comp / IPv6v4-full /
/// IPv6v4-comp`. Each 1-4 digit hex group fills one 16-bit slot and a
/// trailing IPv4 tail fills two. Without `::` the slots are exactly
/// eight; with one `::` (which stands for at least two zero groups) at
/// most six are written. The tail is only ever the last component.
fn is_ipv6(s: &str) -> bool {
    /// Slots a `:`-separated run of components fills, or `None` when a
    /// component is empty or not a group (an IPv4 tail is allowed only
    /// as the last component of the last run).
    fn slots(run: &str, tail_allowed: bool) -> Option<usize> {
        if run.is_empty() {
            return Some(0);
        }
        let parts: Vec<&str> = run.split(':').collect();
        let mut n = 0;
        for (i, part) in parts.iter().enumerate() {
            let is_group =
                (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_hexdigit());
            if is_group {
                n += 1;
            } else if tail_allowed && i + 1 == parts.len() && is_ipv4(part) {
                n += 2;
            } else {
                return None;
            }
        }
        Some(n)
    }
    match s.split_once("::") {
        None => slots(s, true) == Some(8),
        Some((head, tail)) => {
            if tail.contains("::") || head.ends_with(':') || tail.starts_with(':') {
                return false;
            }
            match (slots(head, false), slots(tail, true)) {
                (Some(h), Some(t)) => h + t <= 6,
                _ => false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_part_is_decoded_and_the_spelling_kept() {
        let spec = AddrSpec::parse("\"a\\\"b c\"@Example.COM").unwrap();
        assert_eq!(spec.spelling(), "\"a\\\"b c\"@Example.COM");
        assert_eq!(spec.local(), "a\"b c");
        assert!(spec.is_quoted());
        assert_eq!(spec.domain(), "Example.COM");
        let spec = AddrSpec::parse("first.last@example.com").unwrap();
        assert_eq!(spec.local(), "first.last");
        assert!(!spec.is_quoted());
        // An `@` inside a quoted local part is not the domain separator.
        let spec = AddrSpec::parse("\"a@b\"@x.example").unwrap();
        assert_eq!((spec.local(), spec.domain()), ("a@b", "x.example"));
    }

    #[test]
    fn a_prefix_ends_where_the_mailbox_does() {
        let (spec, len) = AddrSpec::parse_prefix("\"a>b\"@[x-tag:a>\"b]> SIZE=1").unwrap();
        assert_eq!(spec.spelling(), "\"a>b\"@[x-tag:a>\"b]");
        assert_eq!(len, spec.spelling().len());
        assert_eq!(domain_prefix("r1.example,@r2:u@x"), Ok(10));
        assert!(domain_prefix("[192.0.2.1]:u@x").is_err());
    }

    #[test]
    fn malformed_addresses_are_not_mailboxes() {
        for bad in [
            "",
            "a",
            "a@",
            "@b",
            "a b@c",
            ".a@c",
            "a.@c",
            "a..b@c",
            "a@b..c",
            "a@-b",
            "a@b-",
            "a@b@c",
            "\"open@c",
            "\"a\"b@c",
            "\"a\\",
            "<a@b>",
            "a@b ",
            "a@[]",
            "a@[x]",
            "a@[x]y",
            "a@[999.1.1.1]",
            "a@[garbage]",
            "a@[tag-:x]",
            "a@[:x]",
            "a@[tag:]",
            "a@[IPv6:zz]",
            "a@[1.2.3.4",
        ] {
            assert!(AddrSpec::parse(bad).is_none(), "{bad:?} must be refused");
        }
        for good in [
            "a@b",
            "first.last@example.com",
            "*@example.com",
            "\"\"@example.com",
            "\"a>b\"@example.com",
            "a@[192.0.2.1]",
            "a@[IPv6:2001:db8::1]",
            "a@[ipv6:2001:db8::1]",
            "a@[x-tag:a>\"b]",
            "s\u{e9}nder@b\u{fc}cher.example",
        ] {
            assert!(AddrSpec::parse(good).is_some(), "{good:?} must be accepted");
        }
    }

    #[test]
    fn ipv6_literals_follow_the_rfc_5321_grammar() {
        for ok in [
            "1:2:3:4:5:6:7:8",
            "2001:db8::1",
            "::",
            "::1",
            "1::",
            "1:2:3:4:5:6::",
            "1:2:3:4:5:6:192.0.2.1",
            "::ffff:192.000.2.1",
            "1:2:3:4::192.0.2.1",
            "FFFF::abcd",
        ] {
            assert!(is_ipv6(ok), "{ok:?} must be accepted");
        }
        for bad in [
            "1:2:3:4:5:6:7",
            "1:2:3:4:5:6:7:8:9",
            "1:2:3:4:5:6:7::",
            "1::2::3",
            "1:::2",
            ":1::2",
            "1::2:",
            "1:2:3:4:5::192.0.2.1",
            "192.0.2.1::1",
            "1:2:3:4:5:6:7:192.0.2.1",
            "12345::",
            "g::",
            "",
        ] {
            assert!(!is_ipv6(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn same_mailbox_folds_the_domain_only() {
        assert!(same_mailbox("Sales@example.com", "Sales@EXAMPLE.com"));
        assert!(!same_mailbox("Sales@example.com", "sales@example.com"));
        assert!(same_mailbox("\"bob\"@x.example", "bob@x.example"));
        assert!(same_mailbox("\"a b\"@x.example", "\"a\\ b\"@x.example"));
        assert!(same_mailbox("a@[IPv6:2001:DB8::1]", "a@[ipv6:2001:db8::1]"));
        // Strings that are not mailboxes compare by exact spelling.
        assert!(same_mailbox("not an address", "not an address"));
        assert!(!same_mailbox("not an address", "Not an address"));
        assert!(!same_mailbox("a@[x]", "a@[X]"));
    }
}
