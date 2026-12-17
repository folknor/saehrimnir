//! RFC 5321 envelope arguments: the payload of `MAIL FROM:` / `RCPT TO:`
//! parsed into the mailbox its path names and the extension parameters
//! that follow it. Contract in `reference/ratatoskr-smtp-surface.md`
//! § "What the mock must capture".
//!
//! The path grammar (RFC 5321 4.1.2) is parsed component by component,
//! never scanned for the first `>`: a `>` or `"` may sit inside a quoted
//! local part or a general address literal, and a colon inside an IPv6
//! literal is not a source route. This module owns only the path syntax
//! around the mailbox - the brackets, the null path, the source route and
//! `Postmaster`; the `Mailbox` itself, address literals included, is the
//! one grammar in [`crate::addr_spec`], shared with JMAP and the fixture
//! loader. What is kept:
//!
//! - the mailbox exactly as spelled on the wire (quoting, escapes, case
//!   and UTF-8 kept; no canonicalisation), without the angle brackets;
//! - `""` for the null reverse path `MAIL FROM:<>` - a mailbox is never
//!   empty, so the empty string means that and nothing else (the
//!   spelling RFC 8621 7.1 gives a JMAP envelope's null reverse path);
//! - `Postmaster` as sent, for the domainless `RCPT TO:<Postmaster>`
//!   RFC 5321 4.1.1.3 requires a server to accept.
//!
//! An obsolete source route (`<@a,@b:user@x>`) is validated and dropped
//! (RFC 5321 4.1.1.3 says to ignore it).
//!
//! The separators are the RFC form and nothing looser: the path starts
//! right after the colon, and each parameter is preceded by exactly one
//! space. The client under test emits exactly that, so accepting a bare
//! address, a tab or a doubled space would only hide a regression in it.
//! Trailing spaces and tabs at the end of the line are tolerated (RFC
//! 5321 4.1.1 recommends it); nothing else trailing is.
//!
//! Deliberate leniency, stated so it is not mistaken for a check: any
//! non-ASCII character counts as a letter in a parameter value (RFC 6531;
//! `SMTPUTF8` is neither advertised nor required), as it does in the
//! mailbox (see [`crate::addr_spec`] for the mailbox's own leniencies).
//!
//! Refusal reasons are fixed ASCII text: nothing from the client is
//! echoed into a reply, which keeps it one short, 7-bit line.

use std::collections::BTreeMap;

use crate::addr_spec::{self, AddrSpec};

/// Which path a payload carries: the reverse path of `MAIL FROM:` may be
/// null (`<>`), the forward path of `RCPT TO:` may not, and only the
/// forward path has the domainless `Postmaster` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Reverse,
    Forward,
}

/// Why a payload was refused. The SMTP layer answers `501` either way,
/// naming which half failed and the fixed reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeError {
    /// The path itself is malformed.
    Path(&'static str),
    /// An extension parameter after the path is malformed.
    Param(&'static str),
}

/// The mailbox a payload's path names, and its extension parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// The mailbox as spelled between the brackets, route dropped; `""`
    /// for the null reverse path.
    pub mailbox: String,
    /// Parameters keyed upper-case (keywords are case-insensitive); a
    /// keyword without `=` maps to `""`. Unknown keywords are kept.
    pub params: BTreeMap<String, String>,
}

/// Parse a `MAIL FROM:` / `RCPT TO:` payload: everything after the
/// colon, untrimmed, e.g. `<addr@example.com> SIZE=1234 BODY=8BITMIME`.
pub fn parse(payload: &str, kind: PathKind) -> Result<Envelope, EnvelopeError> {
    let line = payload.trim_end_matches([' ', '\t']);
    let mut p = Cursor { s: line, pos: 0 };
    let mailbox = p.path(kind).map_err(EnvelopeError::Path)?;
    let rest = &line[p.pos..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return Err(EnvelopeError::Path(
            "the closing '>' must be followed by a space or the end of the line",
        ));
    }
    let params = parse_params(rest).map_err(EnvelopeError::Param)?;
    Ok(Envelope { mailbox, params })
}

/// `*( SP esmtp-param )`, `esmtp-param = esmtp-keyword ["=" esmtp-value]`.
fn parse_params(mut rest: &str) -> Result<BTreeMap<String, String>, &'static str> {
    let mut params = BTreeMap::new();
    while let Some(tail) = rest.strip_prefix(' ') {
        let end = tail.find(' ').unwrap_or(tail.len());
        let (token, next) = tail.split_at(end);
        rest = next;
        if token.is_empty() {
            return Err("parameters are separated by exactly one space");
        }
        let (keyword, value) = match token.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (token, None),
        };
        if !is_esmtp_keyword(keyword) {
            return Err("a parameter keyword is letters, digits and '-', not starting with '-'");
        }
        if value.is_some_and(|v| v.is_empty() || !v.chars().all(is_esmtp_value_char)) {
            return Err("a parameter value is one or more printable characters other than '='");
        }
        params.insert(
            keyword.to_ascii_uppercase(),
            value.unwrap_or("").to_string(),
        );
    }
    Ok(params)
}

/// `esmtp-keyword = (ALPHA / DIGIT) *(ALPHA / DIGIT / "-")`.
fn is_esmtp_keyword(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `esmtp-value` characters: `%d33-60 / %d62-126`, plus non-ASCII per
/// RFC 6531.
fn is_esmtp_value_char(c: char) -> bool {
    matches!(c, '!'..='<' | '>'..='~') || !c.is_ascii()
}

struct Cursor<'a> {
    s: &'a str,
    pos: usize,
}

type Parsed<T> = Result<T, &'static str>;

impl Cursor<'_> {
    fn peek(&self) -> Option<char> {
        self.s[self.pos..].chars().next()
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

    /// `"<" [ A-d-l ":" ] Mailbox ">"`, plus `<>` (reverse only) and
    /// `<Postmaster>` (forward only).
    fn path(&mut self, kind: PathKind) -> Parsed<String> {
        self.expect('<', "the path must start with '<' right after the colon")?;
        if self.eat('>') {
            return match kind {
                PathKind::Reverse => Ok(String::new()),
                PathKind::Forward => Err("the forward path is empty"),
            };
        }
        if kind == PathKind::Forward {
            const POSTMASTER: &str = "Postmaster";
            let tail = &self.s[self.pos..];
            if let Some(word) = tail.get(..POSTMASTER.len())
                && word.eq_ignore_ascii_case(POSTMASTER)
                && tail[POSTMASTER.len()..].starts_with('>')
            {
                self.pos += POSTMASTER.len() + 1;
                return Ok(word.to_string());
            }
        }
        if self.peek() == Some('@') {
            self.source_route()?;
        }
        let (spec, len) = AddrSpec::parse_prefix(&self.s[self.pos..])?;
        self.pos += len;
        let mailbox = spec.spelling().to_string();
        self.expect('>', "the mailbox is not followed by the closing '>'")?;
        Ok(mailbox)
    }

    /// `A-d-l ":"` where `A-d-l = At-domain *( "," At-domain )`, each
    /// `At-domain` a domain name (never an address literal).
    fn source_route(&mut self) -> Parsed<()> {
        loop {
            self.expect('@', "a source-route domain must start with '@'")?;
            self.pos += addr_spec::domain_prefix(&self.s[self.pos..])?;
            if !self.eat(',') {
                break;
            }
        }
        self.expect(':', "the source route is not ended by ':'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailbox(payload: &str, kind: PathKind) -> Result<String, EnvelopeError> {
        parse(payload, kind).map(|e| e.mailbox)
    }

    fn path_error(payload: &str, kind: PathKind) -> bool {
        matches!(parse(payload, kind), Err(EnvelopeError::Path(_)))
    }

    fn param_error(payload: &str) -> bool {
        matches!(
            parse(payload, PathKind::Reverse),
            Err(EnvelopeError::Param(_))
        )
    }

    #[test]
    fn brackets_route_and_parameters_are_removed() {
        use PathKind::*;
        assert_eq!(mailbox("<a@b>", Reverse).unwrap(), "a@b");
        assert_eq!(
            mailbox("<Mixed.Case@Example.COM>", Forward).unwrap(),
            "Mixed.Case@Example.COM"
        );
        assert_eq!(
            mailbox("<@r1.x,@r2.y:u@x.example>", Forward).unwrap(),
            "u@x.example"
        );
        let env = parse(
            "<a@b> SIZE=12 body=8BITMIME SMTPUTF8 MT-PRIORITY=3",
            Reverse,
        )
        .unwrap();
        assert_eq!(env.mailbox, "a@b");
        assert_eq!(env.params.get("SIZE").map(String::as_str), Some("12"));
        assert_eq!(env.params.get("BODY").map(String::as_str), Some("8BITMIME"));
        assert_eq!(env.params.get("SMTPUTF8").map(String::as_str), Some(""));
        assert_eq!(env.params.get("MT-PRIORITY").map(String::as_str), Some("3"));
    }

    #[test]
    fn null_reverse_path_is_the_empty_string_and_only_for_mail() {
        assert_eq!(mailbox("<>", PathKind::Reverse).unwrap(), "");
        assert_eq!(mailbox("<> BODY=7BIT", PathKind::Reverse).unwrap(), "");
        assert!(path_error("<>", PathKind::Forward));
        // A route with no mailbox is not the null path.
        assert!(path_error("<@a:>", PathKind::Reverse));
    }

    #[test]
    fn postmaster_is_a_forward_path_kept_as_sent() {
        assert_eq!(
            mailbox("<postMaster>", PathKind::Forward).unwrap(),
            "postMaster"
        );
        assert_eq!(
            mailbox("<Postmaster> NOTIFY=NEVER", PathKind::Forward).unwrap(),
            "Postmaster"
        );
        assert!(path_error("<Postmaster>", PathKind::Reverse));
        assert!(path_error("<Postmasterx>", PathKind::Forward));
        assert!(path_error("<Postmast\u{e9}>", PathKind::Forward));
        assert_eq!(
            mailbox("<Postmaster@x.y>", PathKind::Forward).unwrap(),
            "Postmaster@x.y"
        );
    }

    #[test]
    fn quoted_local_parts_keep_their_spelling() {
        use PathKind::Forward;
        assert_eq!(
            mailbox("<\"john doe\"@x> NOTIFY=NEVER", Forward).unwrap(),
            "\"john doe\"@x"
        );
        assert_eq!(mailbox("<\"a>b\"@x>", Forward).unwrap(), "\"a>b\"@x");
        assert_eq!(mailbox("<\"a\\\"b\"@x>", Forward).unwrap(), "\"a\\\"b\"@x");
        assert!(path_error("<\"open@x>", Forward));
        assert!(path_error("<\"a\\", Forward));
    }

    #[test]
    fn address_literals_are_parsed_not_scanned() {
        use PathKind::Forward;
        assert_eq!(
            mailbox("<a@[192.0.2.1]>", Forward).unwrap(),
            "a@[192.0.2.1]"
        );
        assert_eq!(
            mailbox("<a@[x-tag:a>\"b]>", Forward).unwrap(),
            "a@[x-tag:a>\"b]"
        );
        assert!(path_error("<a@[999.1.1.1]>", Forward));
        assert!(path_error("<a@[garbage]>", Forward));
        assert!(path_error("<a@[tag-:x]>", Forward));
        assert!(path_error("<a@[:x]>", Forward));
        assert!(path_error("<a@[tag:]>", Forward));
        assert!(path_error("<a@[1.2.3.4>", Forward));
    }

    #[test]
    fn ipv6_literals_follow_the_rfc_5321_grammar() {
        assert_eq!(
            mailbox("<a@[ipv6:2001:db8::1]>", PathKind::Forward).unwrap(),
            "a@[ipv6:2001:db8::1]"
        );
        assert!(path_error("<a@[IPv6:zz]>", PathKind::Forward));
    }

    #[test]
    fn utf8_mailboxes_are_kept() {
        assert_eq!(
            mailbox("<s\u{e9}nder@b\u{fc}cher.example>", PathKind::Reverse).unwrap(),
            "s\u{e9}nder@b\u{fc}cher.example"
        );
    }

    #[test]
    fn separators_are_the_rfc_form() {
        use PathKind::*;
        assert_eq!(mailbox("<a@b> \t ", Reverse).unwrap(), "a@b");
        assert_eq!(mailbox("<a@b> SIZE=1 ", Reverse).unwrap(), "a@b");
        assert!(path_error(" <a@b>", Reverse), "no space after the colon");
        assert!(path_error("<a@b>\tSIZE=1", Reverse));
        assert!(path_error("<a@b>\r", Reverse));
        assert!(path_error("<a@b>SIZE=1", Reverse));
        assert!(param_error("<a@b>  SIZE=1"));
        assert!(param_error("<a@b> SIZE=1  BODY=7BIT"));
        assert!(param_error("<a@b> SIZE=1\tBODY=7BIT"));
    }

    #[test]
    fn parameters_follow_the_esmtp_grammar() {
        let env = parse(
            "<a@b> ORCPT=rfc822;c@d NOTIFY=SUCCESS,FAILURE X=\u{e9}",
            PathKind::Forward,
        )
        .unwrap();
        assert_eq!(
            env.params.get("ORCPT").map(String::as_str),
            Some("rfc822;c@d")
        );
        assert_eq!(env.params.get("X").map(String::as_str), Some("\u{e9}"));
        for bad in [
            "<a@b> =bogus",
            "<a@b> KEY=",
            "<a@b> -KEY=1",
            "<a@b> K_EY=1",
            "<a@b> A=b=c",
            "<a@b> K\u{e9}Y=1",
            "<a@b> \u{a0}=x",
        ] {
            assert!(param_error(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn malformed_paths_are_refused() {
        use PathKind::*;
        for bad in [
            "a@b",
            "a@b SIZE=1",
            "<a@b",
            "<a b@c>",
            "<a@>",
            "<@b>",
            "<a@-b>",
            "<a@b->",
            "<a@b..c>",
            "<a..b@c>",
            "<.a@c>",
            "<a@b@c>",
            "<@,bad:u@x>",
            "<@a.b u@x>",
            // A source route names domains, never address literals.
            "<@[127.0.0.1]:u@x>",
            "",
        ] {
            assert!(path_error(bad, Forward), "{bad:?} must be refused");
        }
        assert!(path_error("<>x", Reverse));
    }
}
