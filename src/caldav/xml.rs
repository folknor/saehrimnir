//! XML emission + request-body parsing for the DAV listeners (CalDAV,
//! and CardDAV through `crate::caldav::xml`).
//!
//! Emission is hand-rolled: the responses are small, well-known, and
//! byte-stable by construction. Parsing goes through `quick-xml`, which
//! reads in one linear pass and never expands a DTD or external entity.
//!
//! PROPFIND and REPORT read namespace-resolved element trees. The legacy
//! MKCALENDAR display name and color reader still uses local names.

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode},
    response::Response,
};
use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

pub(crate) const DAV: &str = "DAV:";
pub(crate) const CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
pub(crate) const CALENDARSERVER: &str = "http://calendarserver.org/ns/";
pub(crate) const APPLE_ICAL: &str = "http://apple.com/ns/ical/";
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
fn element_text(body: &str, local_name: &str) -> Option<String> {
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
                        return Some(value.to_string());
                    }
                }
            }
            Ok(Event::Text(t)) if inside > 0 => {
                push_text(&mut text, t.as_ref())?;
            }
            Ok(Event::GeneralRef(r)) if inside > 0 => text.push(resolve_reference(r.as_ref())?),
            Ok(Event::CData(c)) if inside > 0 => text.push_str(c.as_ref()),
            Ok(Event::Eof) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// The entity-decoded, trimmed text of the first `local_name` element
/// in `body`, ignoring namespace prefixes. `None` when the element is
/// absent, self-closing or empty. Used by MKCALENDAR to read
/// `displayname` / `calendar-color` out of the request body.
pub(crate) fn text_value(body: &str, local_name: &str) -> Option<String> {
    element_text(body, local_name)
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

/// The direct DAV property selector shared by PROPFIND and CardDAV query.
#[derive(Default)]
pub(crate) enum PropertySelection {
    #[default]
    All,
    Names,
    Explicit(Vec<(String, String)>),
    AllWith(Vec<(String, String)>),
}

impl PropertySelection {
    pub(crate) fn propfind(body: &str) -> Result<Self, String> {
        if body.is_empty() {
            return Ok(Self::All);
        }
        let root = parse_tree(body)?;
        if !root.is(DAV, "propfind")
            || !root.text.trim().is_empty()
            || root.children.is_empty()
            || root.children.iter().any(|el| !Self::is_selector(el))
        {
            return Err("expected DAV:propfind with a property selector".into());
        }
        Ok(Self::from_root(&root)?.unwrap_or_default())
    }

    pub(crate) fn is_selector(el: &Element) -> bool {
        el.ns.as_deref() == Some(DAV)
            && matches!(
                el.local.as_str(),
                "prop" | "allprop" | "propname" | "include"
            )
    }

    pub(crate) fn from_root(root: &Element) -> Result<Option<Self>, String> {
        let prop = root.sole_child(DAV, "prop")?;
        let all = root.sole_child(DAV, "allprop")?;
        let names = root.sole_child(DAV, "propname")?;
        let include = root.sole_child(DAV, "include")?;
        let property_names = |el: &Element| -> Result<Vec<_>, String> {
            if !el.text.trim().is_empty() {
                return Err(format!("{} must hold property elements", el.local));
            }
            let mut names = Vec::new();
            for child in &el.children {
                let name = (child.ns.clone().unwrap_or_default(), child.local.clone());
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            Ok(names)
        };
        for el in [all, names].into_iter().flatten() {
            if !el.pcdata()?.trim().is_empty() {
                return Err(format!("{} must be empty", el.local));
            }
        }
        match (prop, all, names, include) {
            (None, None, None, None) => Ok(None),
            (Some(el), None, None, None) => Ok(Some(Self::Explicit(property_names(el)?))),
            (None, Some(_), None, None) => Ok(Some(Self::All)),
            (None, Some(_), None, Some(el)) => Ok(Some(Self::AllWith(property_names(el)?))),
            (None, None, Some(_), None) => Ok(Some(Self::Names)),
            _ => Err("conflicting DAV property selectors".into()),
        }
    }

    pub(crate) fn explicit(names: &[(&str, &str)]) -> Self {
        Self::Explicit(
            names
                .iter()
                .map(|(ns, name)| (ns.to_string(), name.to_string()))
                .collect(),
        )
    }

    pub(crate) fn requests(&self, ns: &str, name: &str) -> bool {
        self.requested().iter().any(|(n, l)| n == ns && l == name)
    }

    fn requested(&self) -> &[(String, String)] {
        match self {
            Self::Explicit(names) | Self::AllWith(names) => names,
            Self::All | Self::Names => &[],
        }
    }
}

/// Walk explicitly requested property elements after validating the selector.
pub(crate) fn selected_properties(root: &Element) -> impl Iterator<Item = &Element> {
    root.children_named(DAV, "prop")
        .chain(root.children_named(DAV, "include"))
        .flat_map(|selector| &selector.children)
}

/// A resource's defined properties, rendered lazily when the selection needs
/// their values. An unavailable property is simply never registered.
pub(crate) struct Properties<'a> {
    selection: &'a PropertySelection,
    found: String,
    registered: Vec<(&'static str, &'static str)>,
}

impl<'a> Properties<'a> {
    pub(crate) fn new(selection: &'a PropertySelection) -> Self {
        Self {
            selection,
            found: String::new(),
            registered: Vec::new(),
        }
    }

    pub(crate) fn add(
        &mut self,
        ns: &'static str,
        name: &'static str,
        render: impl FnOnce() -> String,
    ) {
        self.registered.push((ns, name));
        if matches!(self.selection, PropertySelection::Names) {
            self.found.push_str(&empty_property(ns, name));
            return;
        }
        // Base DAV properties are returned by allprop. Extension properties
        // are selected explicitly or through DAV:include.
        let allprop = ns == DAV
            && !matches!(
                name,
                "current-user-privilege-set" | "supported-report-set" | "sync-token"
            );
        if (allprop
            && matches!(
                self.selection,
                PropertySelection::All | PropertySelection::AllWith(_)
            ))
            || self.selection.requests(ns, name)
        {
            self.found.push_str(&render());
        }
    }

    pub(crate) fn write(self, ms: &mut Multistatus, href: &str) {
        let missing: String = self
            .selection
            .requested()
            .iter()
            .filter(|(ns, name)| !self.registered.contains(&(ns.as_str(), name.as_str())))
            .map(|(ns, name)| empty_property(ns, name))
            .collect();
        ms.props(href, &self.found, &missing);
    }
}

fn empty_property(ns: &str, name: &str) -> String {
    format!(r#"<{name} xmlns="{}"/>"#, escape(ns))
}

/// A 207 Multi-Status body written row by row into one buffer. Three
/// row shapes: properties found (a 200 propstat, plus a 404 propstat
/// naming requested properties the resource does not have), and a
/// status-only row (a multiget href that names nothing, a sync-collection
/// member that is gone). Hrefs are XML-escaped here; callers pass them
/// already percent-encoded.
pub(crate) struct Multistatus {
    out: String,
}

impl Multistatus {
    pub(crate) fn new(namespace: &str) -> Self {
        let mut out = String::new();
        out.push_str(r#"<?xml version="1.0" encoding="utf-8"?>"#);
        out.push('\n');
        out.push_str(&format!(
            r#"<D:multistatus xmlns:D="DAV:" xmlns:C="{namespace}" xmlns:CS="http://calendarserver.org/ns/" xmlns:IC="http://apple.com/ns/ical/">"#,
        ));
        Self { out }
    }

    pub(crate) fn props(&mut self, href: &str, found: &str, missing: &str) {
        self.out.push_str("<D:response><D:href>");
        self.out.push_str(&escape(href));
        self.out.push_str("</D:href>");
        if !found.is_empty() || missing.is_empty() {
            self.out.push_str("<D:propstat><D:prop>");
            self.out.push_str(found);
            self.out
                .push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>");
        }
        if !missing.is_empty() {
            self.out.push_str("<D:propstat><D:prop>");
            self.out.push_str(missing);
            self.out
                .push_str("</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>");
        }
        self.out.push_str("</D:response>");
    }

    pub(crate) fn status(&mut self, href: &str, status: &str) {
        self.out.push_str("<D:response><D:href>");
        self.out.push_str(&escape(href));
        self.out.push_str("</D:href><D:status>");
        self.out.push_str(status);
        self.out.push_str("</D:status></D:response>");
    }

    pub(crate) fn truncated(&mut self, href: &str) {
        self.out.push_str("<D:response><D:href>");
        self.out.push_str(&escape(href));
        self.out.push_str(
            "</D:href><D:status>HTTP/1.1 507 Insufficient Storage</D:status><D:error><D:number-of-matches-within-limits/></D:error></D:response>",
        );
    }

    /// Close the envelope after a trailing document-level element (the
    /// sync-collection `<D:sync-token>`).
    pub(crate) fn respond_with(mut self, trailer: &str) -> Response {
        self.out.push_str(trailer);
        self.respond()
    }

    pub(crate) fn respond(mut self) -> Response {
        self.out.push_str("</D:multistatus>");
        multistatus(self.out)
    }
}

/// Build a 207 Multi-Status response with the given XML body.
pub(crate) fn multistatus(body: String) -> Response {
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml; charset=utf-8"),
        )
        .body(Body::from(body))
        .expect("static multistatus response builds")
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn selector_rejects_conflicts_and_wrong_namespaces() {
        for body in [
            r#"<propfind xmlns="DAV:"><prop/><allprop/></propfind>"#,
            r#"<propfind xmlns="DAV:"><include/></propfind>"#,
            r#"<propfind xmlns="DAV:"><propname/><include/></propfind>"#,
            r#"<propfind xmlns="DAV:"><prop xmlns=""/></propfind>"#,
            r#"<propfind xmlns="DAV:"><prop>text</prop></propfind>"#,
            r#"<propfind xmlns="DAV:"><prop></propfind>"#,
        ] {
            assert!(PropertySelection::propfind(body).is_err(), "{body}");
        }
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
