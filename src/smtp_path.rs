//! RFC 5321 envelope arguments: the payload of `MAIL FROM:` / `RCPT TO:`
//! parsed into the mailbox its path names and the extension parameters
//! that follow it. Contract in `reference/ratatoskr-smtp-surface.md`
//! § "What the mock must capture".
//!
//! The path grammar (RFC 5321 4.1.2) is parsed component by component,
//! never scanned for the first `>`: a `>` or `"` may sit inside a quoted
//! local part or a general address literal, and a colon inside an IPv6
//! literal is not a source route. What is kept:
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
//! non-ASCII character counts as a letter in a local part, a quoted
//! string, a domain label and a parameter value (RFC 6531 allows UTF-8
//! there; IDNA U-label validity is not checked, and `SMTPUTF8` is neither
//! advertised nor required), and a general address literal's tag is not
//! checked against the IANA registry.
//!
//! Refusal reasons are fixed ASCII text: nothing from the client is
//! echoed into a reply, which keeps it one short, 7-bit line.

use std::collections::BTreeMap;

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
        let start = self.pos;
        self.local_part()?;
        self.expect('@', "the mailbox has no '@' after its local part")?;
        if self.peek() == Some('[') {
            self.address_literal()?;
        } else {
            self.domain()?;
        }
        let mailbox = self.s[start..self.pos].to_string();
        self.expect('>', "the mailbox is not followed by the closing '>'")?;
        Ok(mailbox)
    }

    /// `A-d-l ":"` where `A-d-l = At-domain *( "," At-domain )`.
    fn source_route(&mut self) -> Parsed<()> {
        loop {
            self.expect('@', "a source-route domain must start with '@'")?;
            self.domain()?;
            if !self.eat(',') {
                break;
            }
        }
        self.expect(':', "the source route is not ended by ':'")
    }

    /// `Dot-string / Quoted-string`.
    fn local_part(&mut self) -> Parsed<()> {
        if self.eat('"') {
            loop {
                match self.bump() {
                    Some('"') => return Ok(()),
                    Some('\\') => match self.bump() {
                        Some(' '..='~') => {}
                        _ => return Err("a backslash in a quoted local part escapes nothing"),
                    },
                    Some(c) if is_qtext(c) => {}
                    Some(_) => return Err("a quoted local part holds a character it may not"),
                    None => return Err("the quoted local part is not closed"),
                }
            }
        }
        loop {
            let atom_start = self.pos;
            while self.peek().is_some_and(is_atext) {
                self.bump();
            }
            if self.pos == atom_start {
                return Err("the local part is not a dot-string or a quoted string");
            }
            if !self.eat('.') {
                return Ok(());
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
            "",
        ] {
            assert!(path_error(bad, Forward), "{bad:?} must be refused");
        }
        assert!(path_error("<>x", Reverse));
    }
}
