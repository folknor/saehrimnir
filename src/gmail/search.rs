//! Gmail `q` search evaluation for `messages.list` and `threads.list`.
//!
//! The Google client's Gmail search (`users.messages.list` for message-shaped
//! search, `users.threads.list` for thread-shaped) sends a Gmail query
//! string built from its shared search filter, with a user-typed raw
//! provider query appended verbatim. This module parses that string into
//! a predicate tree and evaluates it per message against the Gmail
//! projection of the message.
//!
//! The whole query is parsed and validated before any message is
//! looked at, and anything outside the modelled subset is a 400 whose
//! message names the piece, never a silent fall-through: a list that
//! ignored a term would hand a search the whole mailbox, and a test
//! reading it would pass while proving nothing.
//!
//! Grammar: terms joined by juxtaposition are ANDed; upper-case `OR`
//! binds tighter than juxtaposition, as in Gmail, so `a b OR c` is
//! `a AND (b OR c)`; parentheses group; a leading `-` negates a term or
//! a group. A quoted value is read with `\"` and `\\` escapes (the
//! escaping the client's encoder emits); any other backslash escape is
//! refused. Lower-case `or` is an ordinary word. Refused: `AND`, `{...}`
//! OR groups, `+word`, field-scoped groups such as `subject:(a b)`, and
//! every operator not listed below.
//!
//! Operators:
//! - `from:` / `to:` - a bare mailbox address (one `@`, no whitespace,
//!   no angle brackets) compares equal to an address, case-insensitively;
//!   any other value is a word phrase over the addresses and display
//!   names. `to:` covers To, Cc and Bcc: the client encodes its To, Cc and
//!   Recipient conditions all as `to:`, and its To filter promises
//!   To / Cc / Bcc.
//! - `subject:`, `filename:` (each attachment name; an extension is a
//!   word, so `filename:pdf` matches `q3.pdf`).
//! - a bare term: from, recipients, subject, body and attachment names.
//!   The body is the stored plain text and the HTML reduced to its text
//!   (tags removed, block tags separating words, entities decoded),
//!   each its own value; a `raw_bytes` fixture body is searched as the
//!   bytes the Gmail projection serves as its text leaf.
//! - `has:attachment` - the email's `has_attachment` flag.
//! - `in:inbox|sent|drafts|trash|spam` - the system label;
//!   `in:anywhere` - every message of the list base. With
//!   `includeSpamTrash` off, a positive `in:spam` / `in:trash` /
//!   `in:anywhere` also widens the base itself ([`Query::scope`]).
//! - `label:` - an exact label id first: if any label of the account
//!   carries the value as its id, only that label matches. Otherwise the
//!   value is a display name compared lower-cased with spaces and `/`
//!   read as `-`, against every label `labels.list` would name, and
//!   matches every label it names. Accepting an id is a compatibility
//!   extension: Gmail documents display names for `label:`, and the client
//!   sends container ids.
//! - `after:` (inclusive) / `before:` (exclusive) - all digits is Unix
//!   seconds; otherwise `YYYY/M/D` at UTC midnight (Gmail uses Pacific
//!   midnight; UTC is the mock's fixed frame). Compared to `received_at`
//!   (`internalDate`).
//! - `larger:` / `smaller:` - bytes with an optional `K` / `M` suffix
//!   (1024-based), strictly compared to the message's `sizeEstimate`.
//!
//! Text matching is whole words, case-insensitive, adjacent and in
//! order, within one field value (a phrase never spans two recipients),
//! for quoted and unquoted values alike: Gmail does no prefix matching,
//! unlike the Graph KQL prefix rule. A value with no words is refused.
//!
//! A thread matches when one of its messages matches the whole query.

use std::collections::BTreeSet;

use crate::fixture::{Address, Email, Fixture};
use crate::graph::search::{phrase_in, words};

/// Bound on parenthesis and negation nesting, so a hostile query is a
/// 400 rather than a deep recursion.
const MAX_DEPTH: usize = 64;

/// A parsed, validated query, not yet bound to an account's labels.
#[derive(Debug)]
pub struct Query {
    root: Node,
}

#[derive(Debug)]
enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Leaf(Leaf),
}

#[derive(Debug)]
enum Leaf {
    Text(Field, Value),
    HasAttachment,
    Anywhere,
    /// A system label id (`INBOX`, ...).
    System(&'static str),
    /// `label:` as written; [`Query::bind`] resolves it.
    Label(String),
    /// `label:` resolved to the label ids it selects.
    LabelIds(BTreeSet<String>),
    After(jiff::Timestamp),
    Before(jiff::Timestamp),
    Larger(u64),
    Smaller(u64),
}

#[derive(Debug, Clone, Copy)]
enum Field {
    From,
    To,
    Subject,
    Filename,
    Any,
}

#[derive(Debug)]
enum Value {
    /// A bare mailbox address, lower-cased.
    Address(String),
    Phrase(Vec<String>),
}

#[derive(Debug, PartialEq)]
enum Tok {
    LParen,
    RParen,
    Neg,
    Or,
    Term {
        op: Option<String>,
        value: String,
        quoted: bool,
    },
}

impl Query {
    pub fn parse(q: &str) -> Result<Self, String> {
        let toks = lex(q)?;
        if toks.is_empty() {
            return Err("empty q".into());
        }
        let mut p = Parser { toks, at: 0 };
        let root = p.seq(0)?;
        if p.at != p.toks.len() {
            return Err("unbalanced ')' in q".into());
        }
        Ok(Self { root })
    }

    /// Resolve every `label:` against the account's labels. `emails` is
    /// the listed inventory, so a keyword label only a listed (possibly
    /// retired) message carries still resolves by id.
    pub fn bind<'a>(
        mut self,
        fixture: &Fixture,
        account_id: &str,
        emails: impl Iterator<Item = &'a Email>,
    ) -> Self {
        let mut labels: Vec<(String, String)> = super::mail::system_labels()
            .map(|s| (s.to_string(), s.to_string()))
            .collect();
        // Every user label under its effective name (a renamed keyword
        // label answers to its new name, not its raw keyword).
        for l in fixture.gmail_user_labels(account_id) {
            labels.push((format!("Label_{}", l.suffix), l.name));
        }
        for e in emails {
            // Ids a listed message carries count for exact-id
            // precedence even when no live label names them; an empty
            // name never matches (a `label:` value is never empty).
            for id in fixture.gmail_label_ids(e) {
                labels.push((id, String::new()));
            }
        }
        resolve_labels(&mut self.root, &labels);
        self
    }

    pub fn matches(&self, fixture: &Fixture, e: &Email) -> bool {
        let mut labels = None;
        eval(&self.root, fixture, e, &mut labels)
    }

    /// Which of Spam and Trash this (bound) query opens when the request
    /// leaves `includeSpamTrash` off: a positive `in:spam` / `in:trash`
    /// (or a `label:` resolving to `SPAM` / `TRASH`) opens that one, a
    /// positive `in:anywhere` opens both. Positive means under an even
    /// number of negations, so `-in:spam` opens nothing and `-(-in:spam)`
    /// opens Spam. The opening is query-wide: once opened, a Spam message
    /// may match through any branch.
    pub fn scope(&self) -> SpamTrashScope {
        let mut scope = SpamTrashScope::default();
        open_scope(&self.root, true, &mut scope);
        scope
    }
}

/// The restricted system labels a list request admits; see
/// [`Query::scope`]. A message is admitted only when every restricted
/// label it carries is open (a message in both Spam and Trash needs
/// both).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SpamTrashScope {
    pub spam: bool,
    pub trash: bool,
}

impl SpamTrashScope {
    /// Both opened: what `includeSpamTrash=true` asks for.
    pub const ALL: Self = Self {
        spam: true,
        trash: true,
    };
}

fn open_scope(n: &Node, positive: bool, scope: &mut SpamTrashScope) {
    let mut open = |id: &str| match id {
        "SPAM" if positive => scope.spam = true,
        "TRASH" if positive => scope.trash = true,
        _ => {}
    };
    match n {
        Node::And(v) | Node::Or(v) => v.iter().for_each(|c| open_scope(c, positive, scope)),
        Node::Not(c) => open_scope(c, !positive, scope),
        Node::Leaf(Leaf::Anywhere) if positive => *scope = SpamTrashScope::ALL,
        Node::Leaf(Leaf::System(id)) => open(id),
        Node::Leaf(Leaf::LabelIds(ids)) => ids.iter().for_each(|id| open(id)),
        Node::Leaf(_) => {}
    }
}

fn normalize_label(s: &str) -> String {
    s.to_lowercase().replace([' ', '/'], "-")
}

fn resolve_labels(n: &mut Node, labels: &[(String, String)]) {
    match n {
        Node::And(v) | Node::Or(v) => v.iter_mut().for_each(|c| resolve_labels(c, labels)),
        Node::Not(c) => resolve_labels(c, labels),
        Node::Leaf(leaf) => {
            if let Leaf::Label(value) = leaf {
                let ids: BTreeSet<String> = if labels.iter().any(|(id, _)| id == value) {
                    BTreeSet::from([value.clone()])
                } else {
                    let exact: BTreeSet<_> = labels
                        .iter()
                        .filter(|(_, name)| name.eq_ignore_ascii_case(value))
                        .map(|(id, _)| id.clone())
                        .collect();
                    if !exact.is_empty() {
                        *leaf = Leaf::LabelIds(exact);
                        return;
                    }
                    let want = normalize_label(value);
                    labels
                        .iter()
                        .filter(|(_, name)| normalize_label(name) == want)
                        .map(|(id, _)| id.clone())
                        .collect()
                };
                *leaf = Leaf::LabelIds(ids);
            }
        }
    }
}

fn eval(n: &Node, fixture: &Fixture, e: &Email, labels: &mut Option<Vec<String>>) -> bool {
    match n {
        Node::And(v) => v.iter().all(|c| eval(c, fixture, e, labels)),
        Node::Or(v) => v.iter().any(|c| eval(c, fixture, e, labels)),
        Node::Not(c) => !eval(c, fixture, e, labels),
        Node::Leaf(leaf) => match leaf {
            Leaf::Text(field, value) => text_matches(e, *field, value),
            Leaf::HasAttachment => e.has_attachment,
            Leaf::Anywhere => true,
            Leaf::System(id) => labels
                .get_or_insert_with(|| fixture.gmail_label_ids(e))
                .iter()
                .any(|l| l == id),
            Leaf::LabelIds(ids) => labels
                .get_or_insert_with(|| fixture.gmail_label_ids(e))
                .iter()
                .any(|l| ids.contains(l)),
            // `bind` replaces every `Label`; an unbound one selects nothing.
            Leaf::Label(_) => false,
            Leaf::After(t) => e.received_at >= *t,
            Leaf::Before(t) => e.received_at < *t,
            Leaf::Larger(n) => super::mail::size_estimate(e) > *n,
            Leaf::Smaller(n) => super::mail::size_estimate(e) < *n,
        },
    }
}

fn push_addresses(out: &mut Vec<String>, list: &[Address]) {
    for a in list {
        out.push(a.email.clone());
        if let Some(n) = &a.name {
            out.push(n.clone());
        }
    }
}

fn body_values(e: &Email, out: &mut Vec<String>) {
    // Mirrors the Gmail payload: a `raw_bytes` body is served verbatim
    // as the text leaf.
    if let Some(raw) = e.raw_bytes.as_deref() {
        out.push(String::from_utf8_lossy(raw).into_owned());
        return;
    }
    out.extend(e.body.text.clone());
    if let Some(html) = &e.body.html {
        out.push(html_text(html));
    }
}

fn text_matches(e: &Email, field: Field, value: &Value) -> bool {
    let addresses = |list: &[&[Address]]| -> bool {
        match value {
            Value::Address(want) => list
                .iter()
                .flat_map(|l| l.iter())
                .any(|a| a.email.eq_ignore_ascii_case(want)),
            Value::Phrase(want) => {
                let mut vals = Vec::new();
                for l in list {
                    push_addresses(&mut vals, l);
                }
                vals.iter().any(|v| phrase_in(want, v))
            }
        }
    };
    let phrase = |vals: &[String]| match value {
        Value::Phrase(want) => vals.iter().any(|v| phrase_in(want, v)),
        // Only `from:` / `to:` build an address value.
        Value::Address(_) => false,
    };
    match field {
        Field::From => addresses(&[&e.from]),
        Field::To => addresses(&[&e.to, &e.cc, &e.bcc]),
        Field::Subject => phrase(&e.subject.iter().cloned().collect::<Vec<_>>()),
        Field::Filename => phrase(
            &e.attachments
                .iter()
                .map(|a| a.name.clone())
                .collect::<Vec<_>>(),
        ),
        Field::Any => {
            let mut vals = Vec::new();
            push_addresses(&mut vals, &e.from);
            push_addresses(&mut vals, &e.to);
            push_addresses(&mut vals, &e.cc);
            push_addresses(&mut vals, &e.bcc);
            vals.extend(e.subject.clone());
            body_values(e, &mut vals);
            vals.extend(e.attachments.iter().map(|a| a.name.clone()));
            phrase(&vals)
        }
    }
}

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

/// The text of an HTML body as a reader sees it: tags removed (a block
/// tag separates words, an inline tag does not), the common entities
/// decoded.
fn html_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(c) = rest.chars().next() {
        if c == '<' {
            let inner = rest[1..].split('>').next().unwrap_or("");
            let end = (1 + inner.len() + 1).min(rest.len());
            let tag = inner
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if BLOCK_TAGS.contains(&tag.as_str()) {
                out.push(' ');
            }
            rest = &rest[end..];
        } else if c == '&' {
            let semi = rest
                .char_indices()
                .take(12)
                .find(|&(_, ch)| ch == ';')
                .map(|(i, _)| i);
            let decoded = semi.and_then(|i| entity(&rest[1..i]).map(|ch| (ch, i + 1)));
            match decoded {
                Some((ch, len)) => {
                    out.push(ch);
                    rest = &rest[len..];
                }
                None => {
                    out.push('&');
                    rest = &rest[1..];
                }
            }
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

// ---------------------------------------------------------------- lexer

fn read_quoted(chars: &[char], i: &mut usize) -> Result<String, String> {
    *i += 1;
    let mut v = String::new();
    loop {
        match chars.get(*i) {
            None => return Err("unterminated quote in q".into()),
            Some('\\') => match chars.get(*i + 1) {
                Some(&c @ ('"' | '\\')) => {
                    v.push(c);
                    *i += 2;
                }
                _ => return Err("unsupported backslash escape in a quoted q value".into()),
            },
            Some('"') => {
                *i += 1;
                return Ok(v);
            }
            Some(&c) => {
                v.push(c);
                *i += 1;
            }
        }
    }
}

fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            '{' | '}' => return Err("mock subset: {...} OR groups in q are not modelled".into()),
            '-' if chars.get(i + 1).is_some_and(|n| !n.is_whitespace()) => {
                out.push(Tok::Neg);
                i += 1;
            }
            '+' => return Err("mock subset: +word exact match in q is not modelled".into()),
            '"' => {
                let value = read_quoted(&chars, &mut i)?;
                out.push(Tok::Term {
                    op: None,
                    value,
                    quoted: true,
                });
            }
            _ => {
                let start = i;
                while i < chars.len() && !chars[i].is_whitespace() && !"()\"".contains(chars[i]) {
                    i += 1;
                }
                let run: String = chars[start..i].iter().collect();
                if run == "OR" {
                    out.push(Tok::Or);
                    continue;
                }
                if run == "AND" {
                    return Err("mock subset: AND in q is not modelled".into());
                }
                let split = run
                    .find(':')
                    .filter(|&at| at > 0 && run[..at].chars().all(|ch| ch.is_ascii_alphabetic()));
                let Some(at) = split else {
                    out.push(Tok::Term {
                        op: None,
                        value: run,
                        quoted: false,
                    });
                    continue;
                };
                let op = run[..at].to_ascii_lowercase();
                let rest = &run[at + 1..];
                if !rest.is_empty() {
                    out.push(Tok::Term {
                        op: Some(op),
                        value: rest.to_string(),
                        quoted: false,
                    });
                } else if chars.get(i) == Some(&'"') {
                    let value = read_quoted(&chars, &mut i)?;
                    out.push(Tok::Term {
                        op: Some(op),
                        value,
                        quoted: true,
                    });
                } else if chars.get(i) == Some(&'(') {
                    return Err(format!(
                        "mock subset: field-scoped group {op}:(...) in q is not modelled"
                    ));
                } else {
                    return Err(format!("q term {run:?} has no value"));
                }
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- parser

struct Parser {
    toks: Vec<Tok>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }

    /// Juxtaposed OR-expressions up to `)` or the end.
    fn seq(&mut self, depth: usize) -> Result<Node, String> {
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            if *t == Tok::RParen {
                break;
            }
            items.push(self.or(depth)?);
        }
        match items.len() {
            0 => Err("empty group in q".into()),
            1 => Ok(items.remove(0)),
            _ => Ok(Node::And(items)),
        }
    }

    fn or(&mut self, depth: usize) -> Result<Node, String> {
        let mut items = vec![self.unary(depth)?];
        while self.peek() == Some(&Tok::Or) {
            self.at += 1;
            items.push(self.unary(depth)?);
        }
        Ok(if items.len() == 1 {
            items.remove(0)
        } else {
            Node::Or(items)
        })
    }

    fn unary(&mut self, depth: usize) -> Result<Node, String> {
        if depth > MAX_DEPTH {
            return Err("q nests too deeply".into());
        }
        let tok = self
            .toks
            .get(self.at)
            .ok_or("q ends where a term is expected")?;
        match tok {
            Tok::Neg => {
                self.at += 1;
                Ok(Node::Not(Box::new(self.unary(depth + 1)?)))
            }
            Tok::LParen => {
                self.at += 1;
                let inner = self.seq(depth + 1)?;
                if self.peek() != Some(&Tok::RParen) {
                    return Err("unbalanced '(' in q".into());
                }
                self.at += 1;
                Ok(inner)
            }
            Tok::RParen => Err("unbalanced ')' in q".into()),
            Tok::Or => Err("OR in q has no left operand".into()),
            Tok::Term { op, value, quoted } => {
                let leaf = leaf(op.as_deref(), value, *quoted)?;
                self.at += 1;
                Ok(Node::Leaf(leaf))
            }
        }
    }
}

fn phrase(value: &str) -> Result<Value, String> {
    let w = words(value);
    if w.is_empty() {
        return Err(format!("q value {value:?} has no searchable words"));
    }
    Ok(Value::Phrase(w))
}

fn bare_address(value: &str) -> bool {
    let mut parts = value.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c == '<' || c == '>')
}

fn address_or_phrase(value: &str) -> Result<Value, String> {
    if bare_address(value) {
        Ok(Value::Address(value.to_ascii_lowercase()))
    } else {
        phrase(value)
    }
}

fn date_bound(op: &str, value: &str) -> Result<jiff::Timestamp, String> {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value
            .parse::<i64>()
            .ok()
            .and_then(|s| jiff::Timestamp::from_second(s).ok())
            .ok_or_else(|| format!("{op}:{value} is out of range"));
    }
    jiff::civil::Date::strptime("%Y/%m/%d", value)
        .ok()
        .and_then(crate::timeutil::utc_midnight)
        .ok_or_else(|| format!("{op}:{value:?} is neither Unix seconds nor YYYY/M/D"))
}

fn size(op: &str, value: &str) -> Result<u64, String> {
    let lower = value.to_ascii_lowercase();
    let (digits, mult) = match lower.strip_suffix('m') {
        Some(d) => (d, 1024 * 1024),
        None => match lower.strip_suffix('k') {
            Some(d) => (d, 1024),
            None => (lower.as_str(), 1),
        },
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("{op}:{value:?} is not a byte size"))
}

fn leaf(op: Option<&str>, value: &str, quoted: bool) -> Result<Leaf, String> {
    let Some(op) = op else {
        return Ok(Leaf::Text(Field::Any, phrase(value)?));
    };
    if value.trim().is_empty() {
        return Err(format!("q term {op}: has no value"));
    }
    let lower = value.to_ascii_lowercase();
    Ok(match op {
        "from" => Leaf::Text(Field::From, address_or_phrase(value)?),
        "to" => Leaf::Text(Field::To, address_or_phrase(value)?),
        "subject" => Leaf::Text(Field::Subject, phrase(value)?),
        "filename" => Leaf::Text(Field::Filename, phrase(value)?),
        "has" if !quoted && lower == "attachment" => Leaf::HasAttachment,
        "in" if !quoted => match lower.as_str() {
            "inbox" => Leaf::System("INBOX"),
            "sent" => Leaf::System("SENT"),
            "drafts" => Leaf::System("DRAFT"),
            "trash" => Leaf::System("TRASH"),
            "spam" => Leaf::System("SPAM"),
            "anywhere" => Leaf::Anywhere,
            _ => return Err(format!("mock subset: in:{value} is not modelled")),
        },
        "label" => Leaf::Label(value.to_string()),
        "after" if !quoted => Leaf::After(date_bound(op, value)?),
        "before" if !quoted => Leaf::Before(date_bound(op, value)?),
        "larger" if !quoted => Leaf::Larger(size(op, value)?),
        "smaller" if !quoted => Leaf::Smaller(size(op, value)?),
        _ => {
            return Err(format!(
                "mock subset: q operator {op}:{value} is not modelled"
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(q: &str) -> String {
        format!("{:?}", Query::parse(q).unwrap().root)
    }

    #[test]
    fn or_binds_tighter_than_juxtaposition() {
        // `a b OR c` is `a AND (b OR c)`: the discriminating case.
        let s = shape("subject:a subject:b OR subject:c");
        assert!(
            s.starts_with("And([Leaf(Text(Subject, Phrase([\"a\"]))), Or("),
            "{s}"
        );
    }

    #[test]
    fn nested_boolean_and_quoted_query_shapes_parse() {
        for q in [
            "from:\"Ada Example\" (label:Archive OR -(has:attachment))",
            "(from:a OR from:b) subject:budget",
            "-((larger:5M))",
            "-(filename:\"q3 report\")",
            "-(-(after:131696 before:131697))",
            "-in:inbox -in:sent -in:drafts -in:trash -in:spam",
            "(has:attachment OR -has:attachment)",
            "has:attachment -has:attachment",
            "from:ada@example.com larger:5M",
            "subject:\"say \\\"hi\\\" \\\\ now\"",
            "after:2026/1/15",
            "in:anywhere",
            "plan or nothing",
        ] {
            Query::parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }

    #[test]
    fn unmodelled_shapes_are_refused() {
        for q in [
            "",
            "  ",
            "is:unread",
            "a AND b",
            "{a b}",
            "+word",
            "subject:(a b)",
            "in:chats",
            "label:",
            "subject:\"!!!\"",
            "OR a",
            "a OR",
            "()",
            "(a",
            "a)",
            "\"open",
            "subject:\"a\\nb\"",
            "after:2026/13/1",
            "after:99999999999999999999",
            "larger:5G",
        ] {
            assert!(Query::parse(q).is_err(), "{q:?} parsed");
        }
        let deep = format!("{}a{}", "(".repeat(100), ")".repeat(100));
        assert!(Query::parse(&deep).is_err());
    }

    #[test]
    fn address_values() {
        assert!(bare_address("ada+work@example.com"));
        assert!(!bare_address("Ada <ada@example.com>"));
        assert!(!bare_address("a@b@c"));
    }

    #[test]
    fn html_text_keeps_inline_and_separates_blocks() {
        assert_eq!(
            words(&html_text(
                "<p>alpha</p><p>beta</p> hel<b>lo</b> &amp;x&#33;"
            )),
            ["alpha", "beta", "hello", "x"]
        );
    }
}
