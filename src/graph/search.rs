//! Graph message-list `$filter` and `$search` evaluation.
//!
//! The two message list routes (`/messages` account-wide and
//! `/mailFolders/{id}/messages`, each on `/me` and `/users/{id}`)
//! answer the client's message search, which sends EITHER an OData
//! `$filter` OR a KQL `$search`, never both (Graph answers 400 to the
//! pair, and so does this module). Both languages parse into one
//! predicate tree evaluated against the message as the route projects
//! it: `parentFolderId` is the folder the route serves the row under,
//! `categories` the non-`$` keywords, `sentDateTime` the email's
//! `sent_at`.
//!
//! Anything outside the modelled subset is a 400 whose message says so,
//! never a silent fall-through: a list that ignored a filter would hand
//! a search the whole mailbox, and a test reading it would pass while
//! proving nothing.
//!
//! OData subset: `and` / `or` / `not`, parentheses, `contains()` on
//! `subject` and `body/content` (case-insensitive substring); `eq` on
//! `conversationId`, `parentFolderId`, `id`, `subject` and
//! `from/emailAddress/address`; `eq` / `ne` on `isRead`, `isDraft`,
//! `hasAttachments`; `eq ne ge gt le lt` on `receivedDateTime` and
//! `sentDateTime` (an offsetless literal is UTC, the fraction is kept);
//! `categories/any(c:c eq '...')` (exact membership). `contains()` on a
//! sender or recipient is refused because real Graph refuses it too, so
//! accepting it would hide a client routing bug.
//!
//! KQL subset: `AND` / `OR` / `NOT` (upper case), implicit AND between
//! adjacent terms, parentheses, the outer quote pair Graph strips, and
//! the properties `from`, `to`, `cc`, `bcc`, `recipients` (address or
//! display name), `subject`, `body`, `attachment` (each filename
//! separately), `category` (each category separately), `hasattachment`
//! (`true` / `false`) and `sent` / `received` with `= >= > <= <` against
//! a `YYYY-MM-DD` UTC date. A bare term searches `from`, `subject` and
//! `body`, the properties Graph documents for an unqualified message
//! search. Text matching follows Exchange AQS word semantics: a quoted
//! value is a phrase of whole words, adjacent and in order, inside one
//! value (so `"plan"` misses `planet`, and `category:"Red"` matches
//! `Dark Red` but not `Redo`); an unquoted value is a word prefix (so
//! `category:red` also matches `Redo`). Words split on every
//! non-alphanumeric character and compare case-insensitively. Graph's
//! own message-search docs do not list `category`; the AQS rule is the
//! documented Exchange behaviour and is what is modelled.

use jiff::Timestamp;
use jiff::civil::Date;

use crate::fixture::{Address, Body, Email};

use super::odata::OdataQuery;

/// Graph returns at most this many `$search` results per message
/// collection; a client detects truncation by reaching it. Applied
/// after filtering and sorting, before paging.
pub const SEARCH_RESULT_CEILING: usize = 1000;

/// What a list request asked for, parsed and validated.
pub struct ListQuery {
    pred: Option<Pred>,
    /// `$search` results sort by `sentDateTime` descending and stop at
    /// [`SEARCH_RESULT_CEILING`]; a `$filter` list keeps the default
    /// `receivedDateTime` descending order and is uncapped.
    pub search: bool,
}

impl ListQuery {
    /// Validate the list options. `Err` is the 400 message.
    pub fn parse(q: &OdataQuery) -> Result<Self, String> {
        let orderby = q.orderby.as_deref().map(str::trim);
        match (q.filter.as_deref(), q.search.as_deref()) {
            (Some(_), Some(_)) => {
                Err("$search cannot be combined with $filter on a message collection".into())
            }
            (None, Some(s)) => {
                if orderby.is_some() {
                    return Err("$search cannot be combined with $orderby".into());
                }
                Ok(Self {
                    pred: Some(parse_kql(s)?),
                    search: true,
                })
            }
            (filter, None) => {
                if let Some(o) = orderby
                    && !o.eq_ignore_ascii_case("receivedDateTime desc")
                {
                    return Err(format!(
                        "mock subset: $orderby {o:?} is not modelled; only receivedDateTime desc"
                    ));
                }
                Ok(Self {
                    pred: filter.map(parse_odata).transpose()?,
                    search: false,
                })
            }
        }
    }

    /// Whether `email`, served under `parent_folder_id`, is a result.
    pub fn matches(&self, email: &Email, parent_folder_id: &str) -> bool {
        self.pred.as_ref().is_none_or(|p| {
            p.eval(&Row {
                email,
                parent: parent_folder_id,
            })
        })
    }

    /// Order and cap the matching rows. Rows arrive in any order.
    pub fn finish(&self, rows: &mut Vec<&Email>) {
        if self.search {
            rows.sort_by(|a, b| {
                b.sent_at
                    .cmp(&a.sent_at)
                    .then_with(|| a.graph_id().cmp(b.graph_id()))
            });
            rows.truncate(SEARCH_RESULT_CEILING);
        } else {
            // Tie-break on the Graph item id, which a draft content edit
            // keeps, so the edit cannot move a row across a page boundary.
            rows.sort_by(|a, b| {
                b.received_at
                    .cmp(&a.received_at)
                    .then_with(|| a.graph_id().cmp(b.graph_id()))
            });
        }
    }
}

struct Row<'a> {
    email: &'a Email,
    parent: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Ne,
    Ge,
    Gt,
    Le,
    Lt,
}

impl Cmp {
    fn holds<T: Ord>(self, a: &T, b: &T) -> bool {
        match self {
            Self::Eq => a == b,
            Self::Ne => a != b,
            Self::Ge => a >= b,
            Self::Gt => a > b,
            Self::Le => a <= b,
            Self::Lt => a < b,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum DateField {
    Received,
    Sent,
}

#[derive(Debug, Clone, Copy)]
enum StrField {
    ConversationId,
    ParentFolderId,
    Id,
    Subject,
    FromAddress,
}

#[derive(Debug, Clone, Copy)]
enum BoolField {
    IsRead,
    IsDraft,
    HasAttachments,
}

#[derive(Debug, Clone, Copy)]
enum ContainsField {
    Subject,
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KqlField {
    From,
    To,
    Cc,
    Bcc,
    Subject,
    Body,
    Attachment,
    Category,
}

#[derive(Debug, Clone)]
enum Term {
    /// Quoted: whole words, adjacent, in order.
    Phrase(Vec<String>),
    /// Unquoted: one word prefix.
    Prefix(String),
}

#[derive(Debug, Clone)]
enum Pred {
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Not(Box<Pred>),
    Instant(DateField, Cmp, Timestamp),
    Day(DateField, Cmp, Date),
    StrEq(StrField, bool, String),
    BoolEq(BoolField, bool),
    Contains(ContainsField, String),
    CategoryEq(String),
    ExtendedPropertyEq { id: String, value: String },
    Words(Vec<KqlField>, Term),
}

impl Pred {
    fn eval(&self, row: &Row<'_>) -> bool {
        let e = row.email;
        match self {
            Self::And(ps) => ps.iter().all(|p| p.eval(row)),
            Self::Or(ps) => ps.iter().any(|p| p.eval(row)),
            Self::Not(p) => !p.eval(row),
            Self::Instant(f, op, ts) => op.holds(&date_of(e, *f), ts),
            Self::Day(f, op, d) => {
                let day = crate::timeutil::civil_utc(date_of(e, *f)).date();
                op.holds(&day, d)
            }
            Self::StrEq(f, negate, want) => {
                let have = match f {
                    StrField::ConversationId => Some(e.thread_id.as_str()),
                    StrField::ParentFolderId => Some(row.parent),
                    StrField::Id => Some(e.graph_id()),
                    StrField::Subject => e.subject.as_deref(),
                    StrField::FromAddress => e.from.first().map(|a| a.email.as_str()),
                };
                // Graph compares these case-insensitively except ids;
                // an address and a subject are not case-sensitive.
                let eq = match f {
                    StrField::Subject | StrField::FromAddress => {
                        have.is_some_and(|h| h.eq_ignore_ascii_case(want))
                    }
                    _ => have == Some(want.as_str()),
                };
                eq != *negate
            }
            Self::BoolEq(f, want) => {
                let have = match f {
                    BoolField::IsRead => crate::fixture::has_system_keyword(&e.keywords, "$seen"),
                    BoolField::IsDraft => crate::fixture::has_system_keyword(&e.keywords, "$draft"),
                    BoolField::HasAttachments => e.has_attachment,
                };
                have == *want
            }
            Self::Contains(f, needle) => {
                let needle = needle.to_lowercase();
                match f {
                    ContainsField::Subject => e
                        .subject
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&needle),
                    // Either stored representation, so adding an HTML
                    // version never hides a plain-text match.
                    ContainsField::Body => {
                        body_texts(&e.body).any(|t| t.to_lowercase().contains(&needle))
                    }
                }
            }
            Self::CategoryEq(c) => categories(e).any(|k| k == c),
            Self::ExtendedPropertyEq { id, value } => {
                super::extended_properties::search_matches(e, id, value)
            }
            Self::Words(fields, term) => fields
                .iter()
                .any(|f| kql_values(e, *f).iter().any(|v| term_matches(term, v))),
        }
    }
}

fn date_of(e: &Email, f: DateField) -> Timestamp {
    match f {
        DateField::Received => e.received_at,
        DateField::Sent => e.sent_at,
    }
}

/// The stored body representations `$filter` `contains(body/content,
/// ...)` and KQL `body:` match against: the plain text and the HTML,
/// whichever are stored (a message with neither has an empty plain
/// body).
fn body_texts(b: &Body) -> impl Iterator<Item = &str> {
    let plain = b.text.as_deref().or(b.html.is_none().then_some(""));
    plain.into_iter().chain(b.html.as_deref())
}

/// The categories the Graph projection emits: non-`$` keywords.
fn categories(e: &Email) -> impl Iterator<Item = &str> {
    e.keywords
        .iter()
        .filter(|k| !k.starts_with('$'))
        .map(String::as_str)
}

fn push_address(out: &mut Vec<String>, a: &Address) {
    out.push(a.email.clone());
    if let Some(n) = &a.name {
        out.push(n.clone());
    }
}

/// The separate values a KQL property matches within. A phrase never
/// spans two of them.
fn kql_values(e: &Email, f: KqlField) -> Vec<String> {
    let mut out = Vec::new();
    match f {
        KqlField::From => {
            if let Some(a) = e.from.first() {
                push_address(&mut out, a);
            }
        }
        KqlField::To => e.to.iter().for_each(|a| push_address(&mut out, a)),
        KqlField::Cc => e.cc.iter().for_each(|a| push_address(&mut out, a)),
        KqlField::Bcc => e.bcc.iter().for_each(|a| push_address(&mut out, a)),
        KqlField::Subject => out.extend(e.subject.clone()),
        // KQL `body:` matches words of either stored representation.
        KqlField::Body => out.extend(body_texts(&e.body).map(str::to_string)),
        KqlField::Attachment => out.extend(e.attachments.iter().map(|a| a.name.clone())),
        KqlField::Category => out.extend(categories(e).map(str::to_string)),
    }
    out
}

/// The words a text value is compared by: split on every
/// non-alphanumeric character, lower-cased. Shared with the Gmail `q`
/// evaluator (`src/gmail/search.rs`), which applies the same word rule.
pub(crate) fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether `want` (already split by [`words`]) occurs in `value` as
/// whole words, adjacent and in order. An empty phrase matches nothing.
pub(crate) fn phrase_in(want: &[String], value: &str) -> bool {
    let have = words(value);
    !want.is_empty() && have.len() >= want.len() && have.windows(want.len()).any(|w| w == want)
}

fn term_matches(term: &Term, value: &str) -> bool {
    match term {
        Term::Prefix(p) => words(value).iter().any(|w| w.starts_with(p.as_str())),
        Term::Phrase(want) => phrase_in(want, value),
    }
}

// ---------------------------------------------------------------- OData

/// An OData `$filter` token. Shared with the extended-property `$filter`
/// of `super::extended_properties`, so both read one lexical grammar.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum OTok {
    LParen,
    RParen,
    Comma,
    Colon,
    Str(String),
    Word(String),
}

pub(super) fn lex_odata(s: &str) -> Result<Vec<OTok>, String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '(' => {
                out.push(OTok::LParen);
                i += 1;
            }
            ')' => {
                out.push(OTok::RParen);
                i += 1;
            }
            ',' => {
                out.push(OTok::Comma);
                i += 1;
            }
            ':' => {
                out.push(OTok::Colon);
                i += 1;
            }
            '\'' => {
                let mut v = String::new();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return Err("unterminated string literal in $filter".into()),
                        Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                            v.push('\'');
                            i += 2;
                        }
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(&ch) => {
                            v.push(ch);
                            i += 1;
                        }
                    }
                }
                out.push(OTok::Str(v));
            }
            _ => {
                // A date-time literal carries `:`; an identifier never
                // starts with a digit, so only a digit-led run keeps it.
                let digit_led = c.is_ascii_digit();
                let start = i;
                while i < chars.len() {
                    let ch = chars[i];
                    let ok = ch.is_alphanumeric()
                        || matches!(ch, '_' | '/' | '.' | '-' | '+')
                        || (digit_led && ch == ':');
                    if !ok {
                        break;
                    }
                    i += 1;
                }
                if i == start {
                    return Err(format!("unexpected character {c:?} in $filter"));
                }
                out.push(OTok::Word(chars[start..i].iter().collect()));
            }
        }
    }
    Ok(out)
}

struct OParser {
    toks: Vec<OTok>,
    pos: usize,
}

fn parse_odata(s: &str) -> Result<Pred, String> {
    let mut p = OParser {
        toks: lex_odata(s)?,
        pos: 0,
    };
    let pred = p.or()?;
    if p.pos != p.toks.len() {
        return Err(format!("trailing input in $filter at token {}", p.pos));
    }
    Ok(pred)
}

impl OParser {
    fn peek_word(&self) -> Option<&str> {
        match self.toks.get(self.pos) {
            Some(OTok::Word(w)) => Some(w),
            _ => None,
        }
    }

    fn next(&mut self) -> Option<OTok> {
        let t = self.toks.get(self.pos).cloned();
        self.pos += 1;
        t
    }

    fn expect(&mut self, want: &OTok) -> Result<(), String> {
        match self.next() {
            Some(t) if &t == want => Ok(()),
            other => Err(format!("expected {want:?} in $filter, got {other:?}")),
        }
    }

    fn or(&mut self) -> Result<Pred, String> {
        let mut parts = vec![self.and()?];
        while self.peek_word() == Some("or") {
            self.pos += 1;
            parts.push(self.and()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Pred::Or(parts)
        })
    }

    fn and(&mut self) -> Result<Pred, String> {
        let mut parts = vec![self.unary()?];
        while self.peek_word() == Some("and") {
            self.pos += 1;
            parts.push(self.unary()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Pred::And(parts)
        })
    }

    fn unary(&mut self) -> Result<Pred, String> {
        if self.peek_word() == Some("not") {
            self.pos += 1;
            return Ok(Pred::Not(Box::new(self.unary()?)));
        }
        if self.toks.get(self.pos) == Some(&OTok::LParen) {
            self.pos += 1;
            let p = self.or()?;
            self.expect(&OTok::RParen)?;
            return Ok(p);
        }
        self.leaf()
    }

    fn string(&mut self) -> Result<String, String> {
        match self.next() {
            Some(OTok::Str(s)) => Ok(s),
            other => Err(format!(
                "expected a string literal in $filter, got {other:?}"
            )),
        }
    }

    fn extended_property(&mut self) -> Result<Pred, String> {
        self.expect(&OTok::LParen)?;
        let Some(OTok::Word(var)) = self.next() else {
            return Err("singleValueExtendedProperties/any needs a lambda variable".into());
        };
        self.expect(&OTok::Colon)?;
        self.expect(&OTok::Word(format!("{var}/id")))?;
        self.expect(&OTok::Word("eq".into()))?;
        let id = self.string()?;
        self.expect(&OTok::Word("and".into()))?;
        self.expect(&OTok::Word(format!("{var}/value")))?;
        self.expect(&OTok::Word("eq".into()))?;
        let value = self.string()?;
        self.expect(&OTok::RParen)?;
        Ok(Pred::ExtendedPropertyEq { id, value })
    }

    fn leaf(&mut self) -> Result<Pred, String> {
        let Some(OTok::Word(head)) = self.next() else {
            return Err("expected a property or function in $filter".into());
        };
        if head == "contains" {
            self.expect(&OTok::LParen)?;
            let Some(OTok::Word(path)) = self.next() else {
                return Err("contains() needs a property".into());
            };
            self.expect(&OTok::Comma)?;
            let needle = self.string()?;
            self.expect(&OTok::RParen)?;
            let field = match path.as_str() {
                "subject" => ContainsField::Subject,
                "body/content" => ContainsField::Body,
                other => {
                    return Err(format!(
                        "contains() on {other:?} is not supported (Graph refuses it on \
                         sender and recipient properties; mock subset otherwise)"
                    ));
                }
            };
            return Ok(Pred::Contains(field, needle));
        }
        if head == "categories/any" {
            self.expect(&OTok::LParen)?;
            let Some(OTok::Word(var)) = self.next() else {
                return Err("categories/any needs a lambda variable".into());
            };
            self.expect(&OTok::Colon)?;
            let Some(OTok::Word(var2)) = self.next() else {
                return Err("categories/any needs a lambda body".into());
            };
            if var2 != var || self.next() != Some(OTok::Word("eq".into())) {
                return Err("mock subset: categories/any supports only (c:c eq '...')".into());
            }
            let value = self.string()?;
            self.expect(&OTok::RParen)?;
            return Ok(Pred::CategoryEq(value));
        }
        if head == "singleValueExtendedProperties/any" {
            return self.extended_property();
        }
        if head.ends_with("/any") || head.ends_with("/all") {
            return Err(format!("mock subset: lambda {head:?} is not modelled"));
        }
        let op = match self.next() {
            Some(OTok::Word(w)) => match w.as_str() {
                "eq" => Cmp::Eq,
                "ne" => Cmp::Ne,
                "ge" => Cmp::Ge,
                "gt" => Cmp::Gt,
                "le" => Cmp::Le,
                "lt" => Cmp::Lt,
                other => return Err(format!("unknown operator {other:?} in $filter")),
            },
            other => {
                return Err(format!(
                    "expected an operator after {head:?}, got {other:?}"
                ));
            }
        };
        let date = match head.as_str() {
            "receivedDateTime" => Some(DateField::Received),
            "sentDateTime" => Some(DateField::Sent),
            _ => None,
        };
        if let Some(f) = date {
            let Some(OTok::Word(lit)) = self.next() else {
                return Err(format!("{head} needs a date-time literal"));
            };
            let ts = crate::timeutil::parse_wire_parts(&lit)
                .and_then(|p| {
                    p.instant()
                        .or_else(|| crate::timeutil::utc(p.civil))
                        .ok_or_else(|| "out of range".to_string())
                })
                .map_err(|e| format!("invalid {head} in $filter: {e}"))?;
            return Ok(Pred::Instant(f, op, ts));
        }
        let boolean = match head.as_str() {
            "isRead" => Some(BoolField::IsRead),
            "isDraft" => Some(BoolField::IsDraft),
            "hasAttachments" => Some(BoolField::HasAttachments),
            _ => None,
        };
        if let Some(f) = boolean {
            let want = match self.next() {
                Some(OTok::Word(w)) if w == "true" => true,
                Some(OTok::Word(w)) if w == "false" => false,
                other => return Err(format!("{head} needs true or false, got {other:?}")),
            };
            return match op {
                Cmp::Eq => Ok(Pred::BoolEq(f, want)),
                Cmp::Ne => Ok(Pred::BoolEq(f, !want)),
                _ => Err(format!("{head} supports only eq / ne")),
            };
        }
        let field = match head.as_str() {
            "conversationId" => StrField::ConversationId,
            "parentFolderId" => StrField::ParentFolderId,
            "id" => StrField::Id,
            "subject" => StrField::Subject,
            "from/emailAddress/address" => StrField::FromAddress,
            other => {
                return Err(format!(
                    "mock subset: $filter property {other:?} is not modelled"
                ));
            }
        };
        let negate = match op {
            Cmp::Eq => false,
            Cmp::Ne => true,
            _ => return Err(format!("{head} supports only eq / ne")),
        };
        Ok(Pred::StrEq(field, negate, self.string()?))
    }
}

// ------------------------------------------------------------------ KQL

#[derive(Debug, Clone)]
enum KTok {
    LParen,
    RParen,
    And,
    Or,
    Not,
    /// `prop` + operator + value, or a bare value (`prop` empty).
    Term {
        prop: String,
        op: String,
        value: String,
        quoted: bool,
    },
}

/// Read a quoted value starting at `*i`: either a plain quote, closed by
/// the next unescaped quote (an escaped one inside is literal), or an
/// escaped quote `\"`, closed by the next escaped quote. The client escapes
/// the quotes of a raw provider leaf, so `subject:\"plan\"` is the
/// phrase `plan`.
fn read_quoted(chars: &[char], i: &mut usize) -> Result<String, String> {
    let escaped_open = escaped_quote_at(chars, *i);
    *i += if escaped_open { 2 } else { 1 };
    let mut v = String::new();
    loop {
        match chars.get(*i) {
            None => return Err("unterminated quote in $search".into()),
            Some('\\') if chars.get(*i + 1) == Some(&'"') => {
                *i += 2;
                if escaped_open {
                    return Ok(v);
                }
                v.push('"');
            }
            Some('"') if !escaped_open => {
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

fn escaped_quote_at(chars: &[char], i: usize) -> bool {
    chars.get(i) == Some(&'\\') && chars.get(i + 1) == Some(&'"')
}

fn lex_kql(s: &str) -> Result<Vec<KTok>, String> {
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
            '\\' if escaped_quote_at(&chars, i) => {
                let value = read_quoted(&chars, &mut i)?;
                out.push(KTok::Term {
                    prop: String::new(),
                    op: String::new(),
                    value,
                    quoted: true,
                });
            }
            '(' => {
                out.push(KTok::LParen);
                i += 1;
            }
            ')' => {
                out.push(KTok::RParen);
                i += 1;
            }
            '"' => {
                let value = read_quoted(&chars, &mut i)?;
                out.push(KTok::Term {
                    prop: String::new(),
                    op: String::new(),
                    value,
                    quoted: true,
                });
            }
            _ => {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !"()\"".contains(chars[i])
                    && !escaped_quote_at(&chars, i)
                {
                    i += 1;
                }
                let run: String = chars[start..i].iter().collect();
                match run.as_str() {
                    "AND" => {
                        out.push(KTok::And);
                        continue;
                    }
                    "OR" => {
                        out.push(KTok::Or);
                        continue;
                    }
                    "NOT" => {
                        out.push(KTok::Not);
                        continue;
                    }
                    _ => {}
                }
                let split = run
                    .find([':', '<', '>', '='])
                    .filter(|&at| at > 0 && run[..at].chars().all(|ch| ch.is_ascii_alphabetic()));
                let (prop, op, rest) = match split {
                    Some(at) => {
                        let tail = &run[at..];
                        let op_len = ["<=", ">=", ":", "<", ">", "="]
                            .iter()
                            .find(|op| tail.starts_with(**op))
                            .map_or(1, |op| op.len());
                        (
                            run[..at].to_ascii_lowercase(),
                            tail[..op_len].to_string(),
                            tail[op_len..].to_string(),
                        )
                    }
                    None => (String::new(), String::new(), run.clone()),
                };
                if !prop.is_empty()
                    && rest.is_empty()
                    && (chars.get(i) == Some(&'"') || escaped_quote_at(&chars, i))
                {
                    let value = read_quoted(&chars, &mut i)?;
                    out.push(KTok::Term {
                        prop,
                        op,
                        value,
                        quoted: true,
                    });
                } else if rest.is_empty() {
                    return Err(format!("$search term {run:?} has no value"));
                } else {
                    out.push(KTok::Term {
                        prop,
                        op,
                        value: rest,
                        quoted: false,
                    });
                }
            }
        }
    }
    Ok(out)
}

fn parse_kql(raw: &str) -> Result<Pred, String> {
    // Graph wants the whole `$search` value in one pair of double
    // quotes and strips them; quotes inside are taken literally, the
    // way the client sends `"from:"a" AND subject:"b""`.
    let mut s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = &s[1..s.len() - 1];
    }
    let mut p = KParser {
        toks: lex_kql(s)?,
        pos: 0,
    };
    if p.toks.is_empty() {
        return Err("$search is empty".into());
    }
    let pred = p.or()?;
    if p.pos != p.toks.len() {
        return Err("unbalanced parentheses in $search".into());
    }
    Ok(pred)
}

struct KParser {
    toks: Vec<KTok>,
    pos: usize,
}

impl KParser {
    fn or(&mut self) -> Result<Pred, String> {
        let mut parts = vec![self.and()?];
        while matches!(self.toks.get(self.pos), Some(KTok::Or)) {
            self.pos += 1;
            parts.push(self.and()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Pred::Or(parts)
        })
    }

    fn and(&mut self) -> Result<Pred, String> {
        let mut parts = vec![self.unary()?];
        loop {
            match self.toks.get(self.pos) {
                Some(KTok::And) => {
                    self.pos += 1;
                    parts.push(self.unary()?);
                }
                // Adjacent terms are an implicit AND.
                Some(KTok::Term { .. } | KTok::LParen | KTok::Not) => parts.push(self.unary()?),
                _ => break,
            }
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Pred::And(parts)
        })
    }

    fn unary(&mut self) -> Result<Pred, String> {
        match self.toks.get(self.pos).cloned() {
            Some(KTok::Not) => {
                self.pos += 1;
                Ok(Pred::Not(Box::new(self.unary()?)))
            }
            Some(KTok::LParen) => {
                self.pos += 1;
                let p = self.or()?;
                match self.toks.get(self.pos) {
                    Some(KTok::RParen) => {
                        self.pos += 1;
                        Ok(p)
                    }
                    _ => Err("unbalanced parentheses in $search".into()),
                }
            }
            Some(KTok::Term {
                prop,
                op,
                value,
                quoted,
            }) => {
                self.pos += 1;
                kql_leaf(&prop, &op, &value, quoted)
            }
            other => Err(format!("unexpected {other:?} in $search")),
        }
    }
}

fn kql_leaf(prop: &str, op: &str, value: &str, quoted: bool) -> Result<Pred, String> {
    let fields: &[KqlField] = match prop {
        "" => &[KqlField::From, KqlField::Subject, KqlField::Body],
        "from" => &[KqlField::From],
        "to" => &[KqlField::To],
        "cc" => &[KqlField::Cc],
        "bcc" => &[KqlField::Bcc],
        "recipients" => &[KqlField::To, KqlField::Cc, KqlField::Bcc],
        "subject" => &[KqlField::Subject],
        "body" => &[KqlField::Body],
        "attachment" => &[KqlField::Attachment],
        "category" => &[KqlField::Category],
        "hasattachment" | "hasattachments" => {
            if op != ":" && op != "=" {
                return Err(format!("{prop} takes : or ="));
            }
            return match value.to_ascii_lowercase().as_str() {
                "true" => Ok(Pred::BoolEq(BoolField::HasAttachments, true)),
                "false" => Ok(Pred::BoolEq(BoolField::HasAttachments, false)),
                other => Err(format!("{prop} needs true or false, got {other:?}")),
            };
        }
        "sent" | "received" => {
            let f = if prop == "sent" {
                DateField::Sent
            } else {
                DateField::Received
            };
            let cmp = match op {
                ":" | "=" => Cmp::Eq,
                ">=" => Cmp::Ge,
                ">" => Cmp::Gt,
                "<=" => Cmp::Le,
                "<" => Cmp::Lt,
                other => return Err(format!("unknown operator {other:?} in $search")),
            };
            let day: Date = value
                .parse()
                .map_err(|e| format!("mock subset: {prop} takes a YYYY-MM-DD date ({e})"))?;
            return Ok(Pred::Day(f, cmp, day));
        }
        other => {
            return Err(format!(
                "mock subset: KQL property {other:?} is not modelled"
            ));
        }
    };
    if !prop.is_empty() && op != ":" {
        return Err(format!("{prop} takes only ':'"));
    }
    let term = if quoted {
        let w = words(value);
        if w.is_empty() {
            return Err("empty phrase in $search".into());
        }
        Term::Phrase(w)
    } else {
        let w = words(value);
        match w.as_slice() {
            [one] => Term::Prefix(one.clone()),
            _ => Term::Phrase(w),
        }
    };
    if let Term::Phrase(w) = &term
        && w.is_empty()
    {
        return Err(format!("$search term {value:?} has no words"));
    }
    Ok(Pred::Words(fields.to_vec(), term))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrase_is_whole_words_and_prefix_is_a_word_start() {
        let phrase = Term::Phrase(vec!["red".into()]);
        assert!(term_matches(&phrase, "Dark Red"));
        assert!(!term_matches(&phrase, "Redo"));
        let prefix = Term::Prefix("red".into());
        assert!(term_matches(&prefix, "Redo"));
        assert!(!term_matches(&prefix, "Bored"));
    }

    #[test]
    fn quoted_grouped_kql_with_raw_leaf_parses() {
        // The exact wire shape: outer quotes, inner quoted values,
        // a grouped raw provider leaf with an escaped quote.
        let q = r#""(from:"alice") AND ((to:"bob" OR cc:"bob")) AND NOT (category:"Red") AND (sent>=2026-01-01 AND sent<2026-02-01) AND (subject:\"plan\")""#;
        parse_kql(q).expect("parses");
    }

    #[test]
    fn grouped_odata_filter_with_not_any_and_date_range_parses() {
        let f = "(contains(subject,'it''s')) and (not (categories/any(c:c eq 'Red'))) \
                 and (sentDateTime ge 2026-01-01T00:00:00Z and sentDateTime lt 2026-02-01T00:00:00Z) \
                 and (hasAttachments eq true) and (parentFolderId eq 'inbox')";
        parse_odata(f).expect("parses");
    }

    #[test]
    fn unmodelled_shapes_are_refused() {
        assert!(parse_odata("contains(from/emailAddress/address,'a')").is_err());
        assert!(
            parse_odata("singleValueExtendedProperties/any(ep:ep/id eq 'x' or ep/value eq 'y')")
                .is_err()
        );
        assert!(parse_kql("size>100").is_err());
        assert!(parse_kql("(subject:x").is_err());
    }
}
