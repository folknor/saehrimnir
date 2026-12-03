//! The one MIME tree of a structured (non-raw) fixture [`Email`].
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
//! section 5.1.1). Raw-bytes emails (`Email::raw_bytes`) are not modelled
//! here; their bytes are served verbatim.

use crate::fixture::{Attachment, Email};

/// What a leaf carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Plain,
    Html,
    /// Index into `Email::attachments`.
    Attachment(usize),
}

#[derive(Debug, Clone)]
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
    pub encoding: &'static str,
    /// The transfer-encoded payload exactly as framed on the wire.
    pub payload: String,
    /// The decoded content (what Gmail `body.data` and JMAP blobs carry).
    pub decoded: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) enum Kind {
    Leaf(Leaf),
    Multipart {
        /// Lower-case subtype (`mixed`, `alternative`).
        subtype: &'static str,
        boundary: String,
        children: Vec<Entity>,
        /// The rendered multipart body (delimiters and children).
        body: String,
    },
}

/// One MIME entity: its own header fields and its content.
#[derive(Debug, Clone)]
pub(crate) struct Entity {
    pub headers: Vec<(String, String)>,
    pub kind: Kind,
}

impl Entity {
    /// The entity body as framed on the wire (`BODY[section]`).
    pub fn body(&self) -> &str {
        match &self.kind {
            Kind::Leaf(l) => &l.payload,
            Kind::Multipart { body, .. } => body,
        }
    }

    /// The entity's header block, each field CRLF-terminated, plus the
    /// blank separator line (`BODY[section.MIME]`).
    pub fn mime_header_block(&self) -> String {
        let mut out = header_lines(&self.headers);
        out.push_str("\r\n");
        out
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
                Kind::Leaf(_) => return None,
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
                    "({parts} \"{}\" (\"BOUNDARY\" \"{boundary}\") NIL NIL NIL)",
                    subtype.to_ascii_uppercase()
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
        quoted(l.encoding)
    );
    if l.media_type == "TEXT" {
        let lines = l.payload.matches("\r\n").count()
            + usize::from(!l.payload.is_empty() && !l.payload.ends_with("\r\n"));
        out.push_str(&format!(" {lines}"));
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

/// The MIME tree of a structured email. Callers serving a raw-bytes
/// email must not call this: its bytes are the raw block.
pub(crate) fn tree(email: &Email) -> Entity {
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

fn text_leaf(role: Role, subtype: &str, text: &str) -> Entity {
    Entity {
        headers: vec![
            (
                "Content-Type".to_string(),
                format!("text/{}; charset=utf-8", subtype.to_ascii_lowercase()),
            ),
            ("Content-Transfer-Encoding".to_string(), "8bit".to_string()),
        ],
        kind: Kind::Leaf(Leaf {
            role,
            media_type: "TEXT".to_string(),
            media_subtype: subtype.to_string(),
            params: vec![("CHARSET".to_string(), "utf-8".to_string())],
            content_id: None,
            disposition: None,
            encoding: "8BIT",
            // 8bit is the identity encoding, so the decoded content is
            // the framed payload itself (line endings normalized): Gmail
            // `body.data` and `format=raw` then agree byte for byte.
            payload: normalize_crlf(text),
            decoded: normalize_crlf(text).into_bytes(),
        }),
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
        kind: Kind::Leaf(Leaf {
            role: Role::Attachment(index),
            media_type: typ.to_ascii_uppercase(),
            media_subtype: sub.to_ascii_uppercase(),
            params: vec![("NAME".to_string(), a.name.clone())],
            content_id: a.cid.as_ref().map(|c| format!("<{c}>")),
            disposition: Some((
                a.disposition.as_str().to_ascii_uppercase(),
                vec![("FILENAME".to_string(), a.name.clone())],
            )),
            encoding: "BASE64",
            payload: base64_wrapped(&a.data),
            decoded: a.data.clone(),
        }),
    }
}

/// Build a multipart entity, minting its boundary from its children.
fn multipart(subtype: &'static str, children: Vec<Entity>) -> Entity {
    let rendered: Vec<String> = children
        .iter()
        .map(|c| {
            let mut s = header_lines(&c.headers);
            s.push_str("\r\n");
            s.push_str(c.body());
            s
        })
        .collect();
    let boundary = mint_boundary(subtype, &rendered);
    let mut body = String::new();
    for child in &rendered {
        body.push_str("--");
        body.push_str(&boundary);
        body.push_str("\r\n");
        body.push_str(child);
        body.push_str("\r\n");
    }
    body.push_str("--");
    body.push_str(&boundary);
    body.push_str("--\r\n");
    Entity {
        headers: vec![(
            "Content-Type".to_string(),
            format!("multipart/{subtype}; boundary=\"{boundary}\""),
        )],
        kind: Kind::Multipart {
            subtype,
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
fn mint_boundary(subtype: &str, children: &[String]) -> String {
    let mut counter: u32 = 0;
    loop {
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        ctx.update(subtype.as_bytes());
        ctx.update(&counter.to_be_bytes());
        for c in children {
            ctx.update(&(c.len() as u64).to_be_bytes());
            ctx.update(c.as_bytes());
        }
        let digest = ctx.finish();
        let mut hex = String::with_capacity(24);
        for byte in &digest.as_ref()[..12] {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        let candidate = format!("=_saehrimnir_{hex}_=");
        let delimiter = format!("--{candidate}");
        if !children.iter().any(|c| c.contains(&delimiter)) {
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
        let children = vec!["Content-Type: text/plain\r\n\r\nbody".to_string()];
        let first = mint_boundary("mixed", &children);
        let hostile = vec![format!("--{first}\r\n")];
        let reminted = mint_boundary("mixed", &hostile);
        assert!(!hostile[0].contains(&format!("--{reminted}")));
    }
}
