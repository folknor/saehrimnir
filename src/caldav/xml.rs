//! XML emission + request-body parsing for the DAV listeners (CalDAV,
//! and CardDAV through `crate::caldav::xml`).
//!
//! Emission is hand-rolled: the responses are small, well-known, and
//! byte-stable by construction. Parsing goes through `quick-xml`, which
//! reads in one linear pass and never expands a DTD or external entity.
//!
//! Two parsing tiers:
//! - the lenient local-name helpers ([`requested_props`],
//!   [`collect_hrefs`], [`text_value`]) for PROPFIND / multiget /
//!   MKCALENDAR bodies, which match by local name, ignore namespaces and
//!   keep whatever they read before a malformation;
//! - [`parse_tree`], a strict namespace-resolved element tree for the
//!   bodies whose structure carries meaning (the CalDAV REPORT root, the
//!   calendar-query filter, sync-collection). A malformed body there is
//!   an error the caller turns into a 400.

use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

pub(crate) const DAV: &str = "DAV:";
pub(crate) const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";

/// Escape `s` for inclusion as XML element text or a quoted attribute
/// value. Replaces `&`, `<`, `>`, `"`, and `'` with their entity
/// references; unescaped runs are copied as slices.
pub(crate) fn escape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut run = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&apos;",
            _ => continue,
        };
        out.push_str(&s[run..i]);
        out.push_str(rep);
        run = i + 1;
    }
    out.push_str(&s[run..]);
    out
}

/// Resolve one entity reference body (`amp`, `#38`, `#x26`). `None` for
/// anything but the five predefined entities and a valid character
/// reference: no DTD is ever consulted.
fn resolve_reference(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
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

/// Append raw text, decoding any entity reference still inside it.
/// `None` on an unknown or unterminated reference.
fn push_text(out: &mut String, raw: &str) -> Option<()> {
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';')?;
        out.push(resolve_reference(&after[..semi])?);
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Some(())
}

fn local_of(qname: &str) -> &str {
    match qname.rfind(':') {
        Some(i) => &qname[i + 1..],
        None => qname,
    }
}

/// A lenient reader over `body`: mismatched end tags are tolerated, so a
/// sloppy client body still yields the names it carried.
fn lenient_reader(body: &str) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(body);
    reader.config_mut().check_end_names = false;
    reader
}

/// Every element local name in the body (namespace prefix stripped).
/// PROPFIND handlers call this once at entry and check membership on
/// the resulting set. Comments, CDATA sections, processing
/// instructions, and `<!DOCTYPE>` declarations are not elements, so a
/// comment containing `<some-prop>` is not a request for that prop.
/// Wrapper elements (`propfind`, `prop`) are included too; harmless,
/// since handlers only look up specific known names. Stops at the first
/// malformation, keeping what it read before it.
pub(crate) fn requested_props(body: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut reader = lenient_reader(body);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) => {
                let qname = e.name();
                let name = local_of(qname.as_ref());
                if !name.is_empty() {
                    out.insert(name.to_string());
                }
            }
            Ok(Event::Eof) | Err(_) => return out,
            Ok(_) => {}
        }
    }
}

/// Returns true if the body contains an element with this local name,
/// regardless of namespace prefix. Wrapper around [`requested_props`]
/// for callers that only need to check one name.
pub(crate) fn body_requests_prop(body: &str, local_name: &str) -> bool {
    requested_props(body).contains(local_name)
}

/// Reduce a DAV `<href>` value to its absolute path.
///
/// RFC 4918 allows an href to be either a path or a full absolute URI,
/// and the CardDAV client's multiget sends the RESOLVED form
/// (`http://host:port/addressbooks/...`) because its listing resolves
/// every href against the response URL. A path-only `parse_path` maps
/// every such href to Unknown, which serves a 404 propstat per resource
/// and reads as "all contacts failed" with no error anywhere - the
/// silent wrong-shape failure mode this repo's lessons warn about.
pub(crate) fn href_path(href: &str) -> &str {
    let Some(scheme_end) = href.find("://") else {
        return href;
    };
    let after_authority = &href[scheme_end + 3..];
    match after_authority.find('/') {
        Some(slash) => &after_authority[slash..],
        None => "/",
    }
}

/// The decoded, trimmed text of every element with `local_name`, in
/// document order. Empty values are skipped.
fn element_texts(body: &str, local_name: &str, first_only: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut reader = lenient_reader(body);
    // Depth inside a matching element; text is collected while > 0.
    let mut inside = 0usize;
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if inside > 0 {
                    inside += 1;
                } else if local_of(e.name().as_ref()) == local_name {
                    inside = 1;
                    text.clear();
                }
            }
            Ok(Event::End(_)) if inside > 0 => {
                inside -= 1;
                if inside == 0 {
                    let value = text.trim();
                    if !value.is_empty() {
                        out.push(value.to_string());
                        if first_only {
                            return out;
                        }
                    }
                }
            }
            Ok(Event::Text(t)) if inside > 0 => {
                if push_text(&mut text, t.as_ref()).is_none() {
                    return out;
                }
            }
            Ok(Event::GeneralRef(r)) if inside > 0 => match resolve_reference(r.as_ref()) {
                Some(c) => text.push(c),
                None => return out,
            },
            Ok(Event::CData(c)) if inside > 0 => text.push_str(c.as_ref()),
            Ok(Event::Eof) | Err(_) => return out,
            Ok(_) => {}
        }
    }
}

/// Every `<href>` element value in the body, regardless of namespace
/// prefix, entity-decoded and trimmed. Used by the multiget REPORTs to
/// read the requested resource URLs.
pub(crate) fn collect_hrefs(body: &str) -> Vec<String> {
    element_texts(body, "href", false)
}

/// The entity-decoded, trimmed text of the first `local_name` element
/// in `body`, ignoring namespace prefixes. `None` when the element is
/// absent, self-closing or empty. Used by MKCALENDAR to read
/// `displayname` / `calendar-color` out of the request body.
pub(crate) fn text_value(body: &str, local_name: &str) -> Option<String> {
    element_texts(body, local_name, true).pop()
}

/// One element of a strictly parsed request body: resolved namespace,
/// local name, unprefixed attributes (entity-decoded), child elements,
/// and its own character data (text and CDATA, in order, untrimmed).
#[derive(Debug, Default)]
pub(crate) struct Element {
    pub ns: Option<String>,
    pub local: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Element>,
    pub text: String,
}

impl Element {
    pub(crate) fn is(&self, ns: &str, local: &str) -> bool {
        self.local == local && self.ns.as_deref() == Some(ns)
    }

    /// Child elements named `{ns}local`.
    pub(crate) fn children_named<'a>(
        &'a self,
        ns: &'a str,
        local: &'a str,
    ) -> impl Iterator<Item = &'a Element> + use<'a> {
        self.children.iter().filter(move |c| c.is(ns, local))
    }

    /// The child named `{ns}local` when the grammar allows at most one:
    /// `Err` when it appears twice, rather than silently reading the
    /// first.
    pub(crate) fn sole_child(&self, ns: &str, local: &str) -> Result<Option<&Element>, String> {
        let mut found = self.children.iter().filter(|c| c.is(ns, local));
        let first = found.next();
        if found.next().is_some() {
            return Err(format!("{local} appears more than once"));
        }
        Ok(first)
    }

    /// Character data of a PCDATA-only element: `Err` when it holds
    /// child elements, which its grammar does not allow.
    pub(crate) fn pcdata(&self) -> Result<&str, String> {
        if self.children.is_empty() {
            Ok(&self.text)
        } else {
            Err(format!("{} must hold text only", self.local))
        }
    }

    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

fn resolved_ns(resolved: &ResolveResult<'_>) -> Result<Option<String>, String> {
    match resolved {
        ResolveResult::Bound(ns) => Ok(Some(ns.as_ref().to_string())),
        ResolveResult::Unbound => Ok(None),
        ResolveResult::Unknown(prefix) => Err(format!("undeclared namespace prefix {prefix:?}")),
    }
}

fn open_element(
    resolved: &ResolveResult<'_>,
    e: &quick_xml::events::BytesStart<'_>,
) -> Result<Element, String> {
    let mut attrs = Vec::new();
    for attr in e.attributes() {
        let attr = attr.map_err(|err| format!("malformed attribute: {err}"))?;
        let key: &str = attr.key.as_ref();
        // Namespace declarations are not data; prefixed attributes are
        // not part of any grammar read here.
        if key == "xmlns" || key.contains(':') {
            continue;
        }
        let mut value = String::new();
        push_text(&mut value, &attr.value).ok_or("malformed attribute value")?;
        attrs.push((key.to_string(), value));
    }
    Ok(Element {
        ns: resolved_ns(resolved)?,
        local: local_of(e.name().as_ref()).to_string(),
        attrs,
        ..Element::default()
    })
}

/// Deepest element nesting [`parse_tree`] accepts. Every DAV request
/// grammar read here is under ten levels; the bound exists because an
/// `Element` tree is dropped recursively, so unbounded nesting in a
/// small body would overflow the stack.
const MAX_DEPTH: usize = 64;

/// Parse `body` into its root element, strictly: well-formed, exactly
/// one root, every prefix declared, end tags matching, only predefined
/// and character entity references, nesting at most [`MAX_DEPTH`].
/// Comments, processing instructions and a DOCTYPE declaration are
/// skipped (never expanded).
pub(crate) fn parse_tree(body: &str) -> Result<Element, String> {
    let mut reader = NsReader::from_str(body);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    loop {
        let (resolved, event) = reader
            .read_resolved_event()
            .map_err(|err| format!("malformed XML: {err}"))?;
        if matches!(event, Event::Start(_) | Event::Empty(_)) && stack.len() >= MAX_DEPTH {
            return Err(format!("elements nested deeper than {MAX_DEPTH}"));
        }
        match event {
            Event::Start(e) => {
                if root.is_some() {
                    return Err("content after the root element".into());
                }
                stack.push(open_element(&resolved, &e)?);
            }
            Event::Empty(e) => {
                if root.is_some() {
                    return Err("content after the root element".into());
                }
                let el = open_element(&resolved, &e)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(el),
                    None => root = Some(el),
                }
            }
            Event::End(_) => {
                let el = stack.pop().ok_or("unbalanced end tag")?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(el),
                    None => root = Some(el),
                }
            }
            Event::Text(t) => match stack.last_mut() {
                Some(cur) => push_text(&mut cur.text, t.as_ref()).ok_or("malformed text")?,
                None => {
                    let s: &str = t.as_ref();
                    if !s.trim().is_empty() {
                        return Err("text outside the root element".into());
                    }
                }
            },
            Event::GeneralRef(r) => {
                let c = resolve_reference(r.as_ref()).ok_or("unknown entity reference")?;
                stack
                    .last_mut()
                    .ok_or("reference outside the root element")?
                    .text
                    .push(c);
            }
            Event::CData(c) => {
                let s: &str = c.as_ref();
                stack
                    .last_mut()
                    .ok_or("CDATA outside the root element")?
                    .text
                    .push_str(s);
            }
            Event::Eof => {
                if !stack.is_empty() {
                    return Err("unclosed element".into());
                }
                return root.ok_or_else(|| "empty body".into());
            }
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) | Event::DocType(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_requests_prop_matches_self_closing_with_prefix() {
        let body = r#"<D:propfind xmlns:D="DAV:"><D:prop><D:current-user-principal/></D:prop></D:propfind>"#;
        assert!(body_requests_prop(body, "current-user-principal"));
        assert!(!body_requests_prop(body, "calendar-home-set"));
    }

    #[test]
    fn body_requests_prop_matches_bare_open_close() {
        let body = r#"<propfind xmlns="DAV:"><prop><current-user-principal></current-user-principal></prop></propfind>"#;
        assert!(body_requests_prop(body, "current-user-principal"));
    }

    #[test]
    fn href_path_strips_scheme_and_authority() {
        assert_eq!(
            href_path("http://127.0.0.1:12345/addressbooks/u/book/c.vcf"),
            "/addressbooks/u/book/c.vcf"
        );
        assert_eq!(
            href_path("https://dav.example.test/calendars/u/cal/"),
            "/calendars/u/cal/"
        );
        assert_eq!(
            href_path("/addressbooks/u/book/c.vcf"),
            "/addressbooks/u/book/c.vcf"
        );
        assert_eq!(href_path("https://dav.example.test"), "/");
    }

    #[test]
    fn collect_hrefs_returns_each_href_in_order() {
        let body = r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
  <D:href>/calendars/u/cal/a.ics</D:href>
  <D:href>/calendars/u/cal/b&amp;c.ics</D:href>
</C:calendar-multiget>"#;
        let hrefs = collect_hrefs(body);
        assert_eq!(
            hrefs,
            vec![
                "/calendars/u/cal/a.ics".to_string(),
                "/calendars/u/cal/b&c.ics".to_string(),
            ]
        );
    }

    #[test]
    fn text_value_decodes_entities_and_skips_self_closing() {
        let body = r#"<C:mkcalendar xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:set><D:prop><D:displayname>Plan &amp; meet</D:displayname><D:empty/></D:prop></D:set></C:mkcalendar>"#;
        assert_eq!(
            text_value(body, "displayname").as_deref(),
            Some("Plan & meet")
        );
        assert_eq!(text_value(body, "empty"), None);
        assert_eq!(text_value(body, "missing"), None);
    }

    #[test]
    fn escape_handles_ampersand_and_tags() {
        assert_eq!(escape("a & b"), "a &amp; b");
        assert_eq!(escape("<b>"), "&lt;b&gt;");
        assert_eq!(escape("plain"), "plain");
        assert_eq!(escape("\"x'"), "&quot;x&apos;");
    }

    #[test]
    fn requested_props_skips_xml_comments() {
        // Substring-only matchers used to false-positive when a
        // prop name appeared inside a comment.
        let body = r#"<D:propfind xmlns:D="DAV:">
            <!-- earlier draft asked for <D:current-user-principal/> -->
            <D:prop><D:displayname/></D:prop>
        </D:propfind>"#;
        let props = requested_props(body);
        assert!(props.contains("displayname"));
        assert!(
            !props.contains("current-user-principal"),
            "comment-resident prop name leaked into the requested set: {props:?}"
        );
    }

    #[test]
    fn requested_props_skips_processing_instructions_and_doctype() {
        let body = r#"<?xml version="1.0"?>
            <!DOCTYPE propfind PUBLIC "ignored" "ignored">
            <D:propfind xmlns:D="DAV:"><D:prop><D:displayname/></D:prop></D:propfind>"#;
        let props = requested_props(body);
        assert!(props.contains("displayname"));
    }

    #[test]
    fn requested_props_handles_namespace_prefixes_and_no_prefix() {
        let body = r#"<propfind xmlns="DAV:"><prop>
            <displayname/>
            <D:getctag xmlns:D="DAV:"/>
        </prop></propfind>"#;
        let props = requested_props(body);
        assert!(props.contains("displayname"));
        assert!(props.contains("getctag"));
    }

    /// The old scanners searched for a namespace colon from every `<`
    /// to the next colon anywhere in the body, so a colon-free run of
    /// `<` cost O(n^2). The reader is one pass; this would take minutes
    /// on the old code and is instant now.
    #[test]
    fn colon_free_angle_runs_are_linear() {
        let body = "<".repeat(2_000_000);
        assert!(requested_props(&body).is_empty());
        assert!(collect_hrefs(&body).is_empty());
        assert!(parse_tree(&body).is_err());
    }

    #[test]
    fn parse_tree_resolves_namespaces_and_rejects_malformed_bodies() {
        let root = parse_tree(
            r#"<?xml version="1.0"?><D:sync-collection xmlns:D="DAV:"><D:sync-token>a&amp;b</D:sync-token><D:sync-level>1</D:sync-level><D:prop><D:getetag/></D:prop></D:sync-collection>"#,
        )
        .expect("well-formed body parses");
        assert!(root.is(DAV, "sync-collection"));
        let token = root.sole_child(DAV, "sync-token").unwrap().unwrap();
        assert_eq!(token.pcdata().unwrap(), "a&b");
        let prop = root.sole_child(DAV, "prop").unwrap().unwrap();
        assert!(prop.sole_child(DAV, "getetag").unwrap().is_some());

        assert!(parse_tree("<X:a/>").is_err(), "undeclared prefix");
        assert!(
            parse_tree(r#"<a xmlns="DAV:"><b></a>"#).is_err(),
            "mismatched end"
        );
        assert!(parse_tree(r#"<a xmlns="DAV:"/><b/>"#).is_err(), "two roots");
        assert!(
            parse_tree(r#"<a xmlns="DAV:">&ent;</a>"#).is_err(),
            "unknown entity"
        );
        assert!(parse_tree("").is_err(), "empty");
    }

    #[test]
    fn parse_tree_bounds_nesting_depth() {
        let nested = |n: usize| {
            format!(
                r#"<a xmlns="DAV:">{}{}</a>"#,
                "<b>".repeat(n - 1),
                "</b>".repeat(n - 1)
            )
        };
        assert!(parse_tree(&nested(MAX_DEPTH)).is_ok());
        assert!(parse_tree(&nested(MAX_DEPTH + 1)).is_err());
        assert!(parse_tree(&"<b xmlns=\"DAV:\">".repeat(100_000)).is_err());
    }
}
