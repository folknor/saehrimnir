//! The MIME tree shared by fixture mail and parsed RFC 822 deliveries.
//!
//! Every protocol that serves a message's MIME shape walks this tree
//! rather than building its own: IMAP `BODY[]` / `BODY[section]` /
//! `BODYSTRUCTURE`, the Gmail `payload` part tree, and (through IMAP's
//! assembled bytes) Graph `$value` and the JMAP whole-message blob. JMAP
//! `textBody` / `htmlBody` and Graph `body` read the same two body slots.
//!
//! Shape, from the canonical fields:
//!
//! - the body core is a `text/plain` leaf, a `text/html` leaf, or a
//!   `multipart/alternative` of plain then HTML when both are stored (a
//!   message with neither serves an empty plain leaf);
//! - with attachments the core is the first child of a
//!   `multipart/mixed`, each attachment a following leaf.
//!
//! Boundaries are minted bottom-up from a SHA-256 of the multipart
//! subtype and its rendered children, never from an id, so two messages
//! with the same content render the same bytes (an IMAP cross-owner copy
//! mints a new id and must stay byte-equal), and a boundary is re-minted
//! with a counter until no child contains its delimiter (RFC 2046
//! section 5.1.1). Parsed deliveries retain their original MIME
//! boundaries and transfer encodings. Whole-message reads still use
//! the stored RFC 822 block.

use std::borrow::Cow;

use mail_parser::{ContentType, Message, MessagePart, PartKind};

use crate::fixture::{Attachment, Body, Disposition, Email};

/// What a leaf carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Plain,
    Html,
    /// Index into `Email::attachments`.
    Attachment(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Leaf {
    pub role: Role,
    /// Upper-case media type and subtype, as BODYSTRUCTURE spells them.
    pub media_type: String,
    pub media_subtype: String,
    /// BODYSTRUCTURE body parameters (upper-case names).
    pub params: Vec<(String, String)>,
    /// `body-fld-id`: the bracketed Content-ID, if any.
    pub content_id: Option<String>,
    /// BODYSTRUCTURE disposition extension: upper-case disposition and
    /// its parameters. `None` emits no extension data.
    pub disposition: Option<(String, Vec<(String, String)>)>,
    /// Content-Transfer-Encoding, upper-case.
    pub encoding: String,
    /// Parser part number, used for stable raw JMAP body blob ids.
    pub raw_index: Option<u32>,
    pub raw_text: Option<String>,
    pub is_encoding_problem: bool,
    embedded: Option<(String, Box<Entity>)>,
    /// The transfer-encoded payload exactly as framed on the wire.
    pub payload: Vec<u8>,
    /// The decoded content (what Gmail `body.data` and JMAP blobs carry).
    pub decoded: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Leaf(Box<Leaf>),
    Multipart {
        /// Lower-case subtype (`mixed`, `alternative`).
        subtype: String,
        boundary: String,
        children: Vec<Entity>,
        /// The rendered multipart body (delimiters and children).
        body: Vec<u8>,
    },
}

/// One MIME entity: its own header fields and its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entity {
    pub headers: Vec<(String, String)>,
    raw_headers: Option<Vec<u8>>,
    pub kind: Kind,
}

impl Entity {
    /// The entity body as framed on the wire (`BODY[section]`).
    pub fn body(&self) -> &[u8] {
        match &self.kind {
            Kind::Leaf(l) => &l.payload,
            Kind::Multipart { body, .. } => body,
        }
    }

    /// The entity's header block, each field CRLF-terminated, plus the
    /// blank separator line (`BODY[section.MIME]`).
    pub fn mime_header_block(&self) -> Vec<u8> {
        if let Some(raw) = &self.raw_headers {
            return raw.clone();
        }
        let mut out = header_lines(&self.headers);
        out.push_str("\r\n");
        out.into_bytes()
    }

    /// The lower-case `type/subtype` of this entity.
    pub fn mime_type(&self) -> String {
        match &self.kind {
            Kind::Leaf(l) => format!(
                "{}/{}",
                l.media_type.to_ascii_lowercase(),
                l.media_subtype.to_ascii_lowercase()
            ),
            Kind::Multipart { subtype, .. } => format!("multipart/{subtype}"),
        }
    }

    pub(crate) fn leaves<'a>(&'a self, out: &mut Vec<&'a Leaf>) {
        match &self.kind {
            Kind::Leaf(leaf) => out.push(leaf),
            Kind::Multipart { children, .. } => {
                for child in children {
                    child.leaves(out);
                }
            }
        }
    }

    /// Resolve an IMAP section path (`1`, `1.2`, ...). Part 1 of a
    /// non-multipart message is the message body itself (RFC 9051
    /// section 6.4.5); below the top, a leaf has no numbered parts.
    pub fn section(&self, path: &[u32]) -> Option<&Entity> {
        let mut cur = self;
        for (depth, &n) in path.iter().enumerate() {
            cur = match &cur.kind {
                Kind::Multipart { children, .. } => {
                    children.get(usize::try_from(n).ok()?.checked_sub(1)?)?
                }
                Kind::Leaf(_) if depth == 0 && n == 1 => cur,
                Kind::Leaf(leaf) => {
                    let (_, root) = leaf.embedded.as_ref()?;
                    root.section(&[n])?
                }
            };
        }
        if path.is_empty() { None } else { Some(cur) }
    }

    /// IMAP `BODYSTRUCTURE` (RFC 3501 section 7.4.2), with extension data
    /// only on multiparts (`BOUNDARY` plus NIL disposition / language /
    /// location), as the mock has always emitted.
    pub fn bodystructure(&self) -> String {
        match &self.kind {
            Kind::Leaf(l) => leaf_bodystructure(l),
            Kind::Multipart {
                subtype,
                boundary,
                children,
                ..
            } => {
                let parts: String = children.iter().map(Entity::bodystructure).collect();
                format!(
                    "({parts} {} (\"BOUNDARY\" {}) NIL NIL NIL)",
                    quoted(&subtype.to_ascii_uppercase()),
                    quoted(boundary),
                )
            }
        }
    }
}

fn leaf_bodystructure(l: &Leaf) -> String {
    let octets = l.payload.len();
    let params = format_params(&l.params);
    let id = l.content_id.as_deref().map_or("NIL".to_string(), quoted);
    let mut out = format!(
        "({} {} {params} {id} NIL {} {octets}",
        quoted(&l.media_type),
        quoted(&l.media_subtype),
        quoted(&l.encoding)
    );
    let lines = l.payload.iter().filter(|&&b| b == b'\n').count()
        + usize::from(!l.payload.is_empty() && !l.payload.ends_with(b"\n"));
    if l.media_type == "TEXT" {
        out.push_str(&format!(" {lines}"));
    } else if l.media_type == "MESSAGE" && l.media_subtype == "RFC822" {
        let (envelope, structure) = l.embedded.as_ref().map_or_else(
            || {
                (
                    "(NIL NIL NIL NIL NIL NIL NIL NIL NIL NIL)",
                    text_leaf(Role::Plain, "PLAIN", "").bodystructure(),
                )
            },
            |(envelope, root)| (envelope.as_str(), root.bodystructure()),
        );
        out.push_str(&format!(" {envelope} {structure} {lines}"));
    }
    // Extension data (RFC 3501 section 7.4.2): md5, disposition,
    // language, location - emitted only where a disposition exists.
    if let Some((disp, dparams)) = &l.disposition {
        out.push_str(&format!(
            " NIL ({} {}) NIL NIL",
            quoted(disp),
            format_params(dparams)
        ));
    }
    out.push(')');
    out
}

fn format_params(params: &[(String, String)]) -> String {
    if params.is_empty() {
        return "NIL".to_string();
    }
    let inner: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{} {}", quoted(k), quoted(v)))
        .collect();
    format!("({})", inner.join(" "))
}

/// An IMAP quoted string (RFC 3501 section 4.3) and, by the same rule,
/// an RFC 2045 quoted-string parameter value: `\` and `"` escaped.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn header_lines(headers: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, value) in headers {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    out
}

/// The parsed tree is retained with delivered mail; structured mail is
/// rendered from its fixture fields.
pub(crate) fn tree(email: &Email) -> Cow<'_, Entity> {
    email
        .raw_mime
        .as_deref()
        .map_or_else(|| Cow::Owned(structured_tree(email)), Cow::Borrowed)
}

fn structured_tree(email: &Email) -> Entity {
    let plain = email
        .body
        .text
        .as_deref()
        .map(|t| text_leaf(Role::Plain, "PLAIN", t));
    let html = email
        .body
        .html
        .as_deref()
        .map(|t| text_leaf(Role::Html, "HTML", t));
    let core = match (plain, html) {
        (Some(p), Some(h)) => multipart("alternative", vec![p, h]),
        (Some(p), None) => p,
        (None, Some(h)) => h,
        (None, None) => text_leaf(Role::Plain, "PLAIN", ""),
    };
    if email.attachments.is_empty() {
        return core;
    }
    let mut children = Vec::with_capacity(1 + email.attachments.len());
    children.push(core);
    for (i, a) in email.attachments.iter().enumerate() {
        children.push(attachment_leaf(i, a));
    }
    multipart("mixed", children)
}

/// Project the parser's tree in wire order. Attachments use the same
/// indices in the retained tree and in Email::attachments.
pub(crate) fn parse_delivery(message: &Message<'_>, id: &str) -> (Entity, Body, Vec<Attachment>) {
    let mut body = Body {
        text: None,
        html: None,
    };
    let mut attachments = Vec::new();
    let tree = raw_entity(message.root_part(), id, &mut body, &mut attachments);
    (tree, body, attachments)
}

fn raw_entity(
    part: MessagePart<'_>,
    id: &str,
    body: &mut Body,
    attachments: &mut Vec<Attachment>,
) -> Entity {
    let index = part.id();
    let header_block = String::from_utf8_lossy(part.raw_headers());
    let headers = crate::jmap_headers::split_fields(&header_block)
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.trim_start().to_owned()))
        .collect();
    let payload = part.raw_body().to_vec();
    let ct = part.content_type();
    let (default_type, default_subtype) = match part.kind() {
        PartKind::Html => ("text", "html"),
        PartKind::Text => ("text", "plain"),
        PartKind::Message(_) => ("message", "rfc822"),
        PartKind::Multipart => ("multipart", "mixed"),
        _ => ("application", "octet-stream"),
    };
    let media_type = ct
        .as_ref()
        .map_or(default_type, ContentType::ctype)
        .to_ascii_uppercase();
    let media_subtype = ct
        .as_ref()
        .and_then(ContentType::subtype)
        .unwrap_or(default_subtype)
        .to_ascii_uppercase();
    let kind = if part.is_multipart() {
        Kind::Multipart {
            subtype: media_subtype.to_ascii_lowercase(),
            boundary: part.boundary().unwrap_or_default().to_owned(),
            children: part
                .children()
                .map(|child| raw_entity(child, id, body, attachments))
                .collect(),
            body: payload,
        }
    } else {
        let cd = part.content_disposition();
        let name = part.attachment_name();
        let cid = part.content_id().map(|cid| cid.trim_matches(['<', '>']));
        let is_attachment = name.is_some() || cd.as_ref().is_some_and(ContentType::is_attachment);
        let (decoded, problems) = part.decoded_checked();
        let mut raw_text = None;
        let role = match (media_type.as_str(), media_subtype.as_str(), is_attachment) {
            ("TEXT", "PLAIN", false) => {
                let value = part
                    .text()
                    .unwrap_or_else(|| String::from_utf8_lossy(&decoded))
                    .into_owned();
                body.text.get_or_insert_with(|| value.clone());
                raw_text = Some(value);
                Role::Plain
            }
            ("TEXT", "HTML", false) => {
                let value = part
                    .text()
                    .unwrap_or_else(|| String::from_utf8_lossy(&decoded))
                    .into_owned();
                body.html.get_or_insert_with(|| value.clone());
                raw_text = Some(value);
                Role::Html
            }
            _ => {
                let position = attachments.len();
                attachments.push(Attachment {
                    blob_id: format!("blob-{id}-raw-attachment-{index}"),
                    name: name.unwrap_or_default().to_owned(),
                    content_type: format!(
                        "{}/{}",
                        media_type.to_ascii_lowercase(),
                        media_subtype.to_ascii_lowercase()
                    ),
                    size: i64::try_from(decoded.len()).unwrap_or(i64::MAX),
                    disposition: if cd.as_ref().is_some_and(ContentType::is_inline)
                        || (cid.is_some() && !cd.as_ref().is_some_and(ContentType::is_attachment))
                    {
                        Disposition::Inline
                    } else {
                        Disposition::Attachment
                    },
                    cid: cid.map(str::to_owned),
                    data: decoded.to_vec(),
                });
                Role::Attachment(position)
            }
        };
        Kind::Leaf(Box::new(Leaf {
            role,
            media_type,
            media_subtype,
            params: raw_params(ct.as_ref()),
            content_id: cid.map(|cid| format!("<{cid}>")),
            disposition: cd.map(|cd| (cd.ctype().to_ascii_uppercase(), raw_params(Some(&cd)))),
            encoding: part
                .content_transfer_encoding()
                .unwrap_or("7bit")
                .trim()
                .to_ascii_uppercase(),
            payload,
            decoded: if raw_text.is_some() {
                decoded.into_owned()
            } else {
                Vec::new()
            },
            raw_index: Some(index),
            raw_text,
            is_encoding_problem: !problems.is_empty(),
            embedded: part.nested().map(|message| {
                let envelope = crate::imap::render_raw_envelope(message);
                let root = raw_entity(
                    message.root_part(),
                    id,
                    &mut Body {
                        text: None,
                        html: None,
                    },
                    &mut Vec::new(),
                );
                (envelope, Box::new(root))
            }),
        }))
    };
    Entity {
        headers,
        raw_headers: Some(part.raw_headers().to_vec()),
        kind,
    }
}

fn raw_params(header: Option<&ContentType<'_>>) -> Vec<(String, String)> {
    header
        .into_iter()
        .flat_map(ContentType::attributes)
        .map(|(name, value)| (name.to_ascii_uppercase(), value.to_owned()))
        .collect()
}

fn text_leaf(role: Role, subtype: &str, text: &str) -> Entity {
    Entity {
        headers: vec![
            (
                "Content-Type".to_string(),
                format!("text/{}; charset=utf-8", subtype.to_ascii_lowercase()),
            ),
            ("Content-Transfer-Encoding".to_string(), "8bit".to_string()),
        ],
        raw_headers: None,
        kind: Kind::Leaf(Box::new(Leaf {
            role,
            media_type: "TEXT".to_string(),
            media_subtype: subtype.to_string(),
            params: vec![("CHARSET".to_string(), "utf-8".to_string())],
            content_id: None,
            disposition: None,
            encoding: "8BIT".into(),
            raw_index: None,
            raw_text: None,
            is_encoding_problem: false,
            embedded: None,
            // 8bit is the identity encoding, so the decoded content is
            // the framed payload itself (line endings normalized): Gmail
            // `body.data` and `format=raw` then agree byte for byte.
            payload: normalize_crlf(text).into_bytes(),
            decoded: normalize_crlf(text).into_bytes(),
        })),
    }
}

pub(crate) fn attachment_headers(a: &Attachment) -> Vec<(String, String)> {
    let name = quoted(&a.name);
    let mut headers = vec![
        (
            "Content-Type".to_string(),
            format!("{}; name={name}", a.content_type),
        ),
        (
            "Content-Disposition".to_string(),
            format!("{}; filename={name}", a.disposition.as_str()),
        ),
        (
            "Content-Transfer-Encoding".to_string(),
            "base64".to_string(),
        ),
    ];
    if let Some(cid) = &a.cid {
        headers.push(("Content-ID".to_string(), format!("<{cid}>")));
    }
    headers
}

fn attachment_leaf(index: usize, a: &Attachment) -> Entity {
    let headers = attachment_headers(a);
    let main = a.content_type.split(';').next().unwrap_or("").trim();
    let (typ, sub) = main.split_once('/').unwrap_or((main, "PLAIN"));
    Entity {
        headers,
        raw_headers: None,
        kind: Kind::Leaf(Box::new(Leaf {
            role: Role::Attachment(index),
            media_type: typ.to_ascii_uppercase(),
            media_subtype: sub.to_ascii_uppercase(),
            params: vec![("NAME".to_string(), a.name.clone())],
            content_id: a.cid.as_ref().map(|c| format!("<{c}>")),
            disposition: Some((
                a.disposition.as_str().to_ascii_uppercase(),
                vec![("FILENAME".to_string(), a.name.clone())],
            )),
            encoding: "BASE64".into(),
            raw_index: None,
            raw_text: None,
            is_encoding_problem: false,
            embedded: None,
            payload: base64_wrapped(&a.data).into_bytes(),
            decoded: a.data.clone(),
        })),
    }
}

/// Build a multipart entity, minting its boundary from its children.
fn multipart(subtype: &'static str, children: Vec<Entity>) -> Entity {
    let rendered: Vec<Vec<u8>> = children
        .iter()
        .map(|c| {
            let mut s = header_lines(&c.headers).into_bytes();
            s.extend_from_slice(b"\r\n");
            s.extend_from_slice(c.body());
            s
        })
        .collect();
    let boundary = mint_boundary(subtype, &rendered);
    let mut body = Vec::new();
    for child in &rendered {
        body.extend_from_slice(b"--");
        body.extend_from_slice(boundary.as_bytes());
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(child);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");
    Entity {
        headers: vec![(
            "Content-Type".to_string(),
            format!("multipart/{subtype}; boundary=\"{boundary}\""),
        )],
        raw_headers: None,
        kind: Kind::Multipart {
            subtype: subtype.into(),
            boundary,
            children,
            body,
        },
    }
}

/// `=_saehrimnir_<24 hex>_=` from SHA-256 over the subtype, a retry
/// counter, and each length-prefixed rendered child. Retried until no
/// child contains `--<boundary>`, which also keeps a nested multipart's
/// own boundary (inside a child) from colliding with this one.
fn mint_boundary(subtype: &str, children: &[Vec<u8>]) -> String {
    let mut counter: u32 = 0;
    loop {
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        ctx.update(subtype.as_bytes());
        ctx.update(&counter.to_be_bytes());
        for c in children {
            ctx.update(&(c.len() as u64).to_be_bytes());
            ctx.update(c);
        }
        let digest = ctx.finish();
        let mut hex = String::with_capacity(24);
        for byte in &digest.as_ref()[..12] {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        let candidate = format!("=_saehrimnir_{hex}_=");
        let delimiter = format!("--{candidate}");
        if !children.iter().any(|c| {
            c.windows(delimiter.len())
                .any(|w| w == delimiter.as_bytes())
        }) {
            return candidate;
        }
        counter += 1;
    }
}

/// Force every `\n` to `\r\n` so the RFC 822 wire body has consistent
/// line endings, which matters for the literal-block byte count.
pub(crate) fn normalize_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev = '\0';
    for c in s.chars() {
        if c == '\n' && prev != '\r' {
            out.push('\r');
        }
        out.push(c);
        prev = c;
    }
    out
}

/// Standard base64 (with padding), wrapped at 76 chars per line, CRLF
/// separated. Final line gets a trailing CRLF so the next boundary sits
/// on its own line.
pub(crate) fn base64_wrapped(input: &[u8]) -> String {
    const ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for &[c0, c1, c2] in chunks {
        let n = (u32::from(c0) << 16) | (u32::from(c1) << 8) | u32::from(c2);
        encoded.push(ALPHA[((n >> 18) & 0x3f) as usize] as char);
        encoded.push(ALPHA[((n >> 12) & 0x3f) as usize] as char);
        encoded.push(ALPHA[((n >> 6) & 0x3f) as usize] as char);
        encoded.push(ALPHA[(n & 0x3f) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            encoded.push(ALPHA[((n >> 18) & 0x3f) as usize] as char);
            encoded.push(ALPHA[((n >> 12) & 0x3f) as usize] as char);
            encoded.push_str("==");
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            encoded.push(ALPHA[((n >> 18) & 0x3f) as usize] as char);
            encoded.push(ALPHA[((n >> 12) & 0x3f) as usize] as char);
            encoded.push(ALPHA[((n >> 6) & 0x3f) as usize] as char);
            encoded.push('=');
        }
        _ => {}
    }
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 * 2);
    let mut i = 0;
    while i < encoded.len() {
        let end = (i + 76).min(encoded.len());
        out.push_str(&encoded[i..end]);
        out.push_str("\r\n");
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(children: &[&str]) -> Vec<Entity> {
        children
            .iter()
            .map(|t| text_leaf(Role::Plain, "PLAIN", t))
            .collect()
    }

    /// Same content, same bytes: the boundary never reads an id, so a
    /// re-minted copy renders identically.
    #[test]
    fn boundary_derives_from_content_only() {
        let a = multipart("mixed", rendered(&["one", "two"]));
        let b = multipart("mixed", rendered(&["one", "two"]));
        let c = multipart("mixed", rendered(&["one", "three"]));
        assert_eq!(a.body(), b.body());
        assert_ne!(a.headers, c.headers);
        // Nested multiparts never share a token with their parent.
        let inner = multipart("alternative", rendered(&["x", "y"]));
        let outer = multipart("mixed", vec![inner.clone()]);
        let Kind::Multipart { boundary: ib, .. } = &inner.kind else {
            unreachable!()
        };
        let Kind::Multipart { boundary: ob, .. } = &outer.kind else {
            unreachable!()
        };
        assert_ne!(ib, ob);
    }

    /// Content quoting another message's delimiter never carries the
    /// one minted for it. (A hash fixed point that would exercise the
    /// counter cannot be constructed; the loop condition is the guard.)
    #[test]
    fn minted_boundary_never_appears_in_content() {
        let children = vec![b"Content-Type: text/plain\r\n\r\nbody".to_vec()];
        let first = mint_boundary("mixed", &children);
        let hostile = format!("--{first}\r\n");
        let reminted = mint_boundary("mixed", &[hostile.as_bytes().to_vec()]);
        assert!(!hostile.contains(&format!("--{reminted}")));
    }
}
