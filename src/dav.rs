//! Inbound URL, principal discovery and text matching rules shared by DAV listeners.

use std::borrow::Cow;

use axum::http::{HeaderMap, Uri, header, uri::Authority};

use crate::{fixture::Fixture, oauth};

pub(crate) fn requesting_account(
    fixture: &Fixture,
    store: &oauth::TokenStore,
    headers: &HeaderMap,
) -> String {
    basic_account(fixture, headers)
        .unwrap_or_else(|| oauth::account_from_bearer(fixture, store, headers))
}

fn basic_account(fixture: &Fixture, headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Basic") {
        return None;
    }
    let decoded = crate::imap::sasl_decode_b64(encoded.trim())?;
    let (user, _) = std::str::from_utf8(&decoded).ok()?.split_once(':')?;
    fixture.account(user).map(|account| account.id.clone())
}

/// Split before decoding so an encoded slash stays inside its segment.
pub(crate) fn path_segments(path: &str) -> Option<Vec<Cow<'_, str>>> {
    let path = path.strip_prefix('/')?;
    path.strip_suffix('/')
        .unwrap_or(path)
        .split('/')
        .map(|segment| {
            if segment.is_empty() {
                return None;
            }
            decode_segment(segment)
        })
        .collect()
}

pub(crate) fn member_id<'a>(path: &str, file_name: &'a str, suffix: &str) -> Option<&'a str> {
    let id = file_name.strip_suffix(suffix).unwrap_or(file_name);
    (!path.ends_with('/') && crate::fixture::valid_collection_segment(id)).then_some(id)
}

pub(crate) fn decode_segment(segment: &str) -> Option<Cow<'_, str>> {
    let bytes = segment.as_bytes();
    if segment.match_indices('%').any(|(i, _)| {
        !bytes
            .get(i + 1..i + 3)
            .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
    }) {
        return None;
    }
    percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .ok()
}

pub(crate) fn request_authority(uri: &Uri, headers: &HeaderMap) -> Option<Authority> {
    uri.authority()
        .cloned()
        .or_else(|| headers.get(header::HOST)?.to_str().ok()?.parse().ok())
}

#[derive(Debug)]
pub(crate) enum HrefError {
    Malformed,
    OtherOrigin,
}

/// Resolve a path-absolute or same-origin reference without normalizing its
/// path. Both DAV listeners use HTTP and compare authority's effective port.
pub(crate) fn local_href(raw: &str, request: Option<&Authority>) -> Result<Uri, HrefError> {
    if raw.contains(['?', '#']) || raw.starts_with("//") {
        return Err(HrefError::Malformed);
    }
    let uri: Uri = raw.parse().map_err(|_| HrefError::Malformed)?;
    if uri
        .path()
        .split('/')
        .any(|segment| decode_segment(segment).is_none())
    {
        return Err(HrefError::Malformed);
    }
    if raw.starts_with('/') {
        return Ok(uri);
    }
    let scheme = uri.scheme_str().ok_or(HrefError::Malformed)?;
    let (host, port) = uri
        .authority()
        .and_then(authority_parts)
        .ok_or(HrefError::Malformed)?;
    if !scheme.eq_ignore_ascii_case("http")
        || !request
            .and_then(authority_parts)
            .is_some_and(|(request_host, request_port)| {
                host.eq_ignore_ascii_case(request_host) && port == request_port
            })
    {
        return Err(HrefError::OtherOrigin);
    }
    Ok(uri)
}

fn authority_parts(authority: &Authority) -> Option<(&str, u16)> {
    let host = authority.host();
    let raw = authority.as_str();
    if host.is_empty() || raw.contains('@') {
        return None;
    }
    let port = if raw == host || raw.strip_prefix(host) == Some(":") {
        80
    } else {
        authority.port_u16()?
    };
    Some((host, port))
}

pub(crate) enum Collation {
    Octet,
    Ascii,
    Unicode,
}

impl Collation {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "i;octet" => Some(Self::Octet),
            "i;ascii-casemap" => Some(Self::Ascii),
            "i;unicode-casemap" => Some(Self::Unicode),
            _ => None,
        }
    }

    pub(crate) fn key(&self, value: &str) -> String {
        match self {
            Self::Octet => value.to_owned(),
            Self::Ascii => value.to_ascii_lowercase(),
            Self::Unicode => {
                // RFC 5051 uses the simple titlecase field from UnicodeData
                // before compatibility decomposition. Full casing and
                // locale-sensitive titlecasing produce different keys.
                let case = icu_casemap::CaseMapperBorrowed::new();
                let titlecased: String =
                    value.chars().map(|ch| case.simple_titlecase(ch)).collect();
                icu_normalizer::DecomposingNormalizerBorrowed::new_nfkd()
                    .normalize(&titlecased)
                    .into_owned()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collation_keys_use_simple_titlecase_then_nfkd() {
        let key = |value| Collation::Unicode.key(value);
        // RFC 5051 section 2's titlecase digraph example.
        assert_eq!(key("\u{01C4}"), "Dz\u{030C}");
        assert_eq!(key("\u{01C4}"), key("\u{01C5}"));
        assert_eq!(key("\u{00E9}"), key("e\u{0301}"));
        assert!(key("\u{00E9}").contains(&key("e")));
        assert!(!key("\u{00E9}").ends_with(&key("e")));
        assert_ne!(key("\u{1E9E}"), key("\u{00DF}"));
    }

    #[test]
    fn href_resolution_checks_origin_and_preserves_encoded_paths() {
        let authority = "dav.example.test:".parse().ok();
        let path = "/calendars/u%2Fa/c/a%25z.ics";
        for prefix in ["", "HTTP://DAV.example.test", "http://dav.example.test:80"] {
            assert_eq!(
                local_href(&format!("{prefix}{path}"), authority.as_ref())
                    .as_ref()
                    .map(Uri::path)
                    .ok(),
                Some(path)
            );
        }
        assert!(matches!(
            local_href("http://dav.example.test:81/a", authority.as_ref()),
            Err(HrefError::OtherOrigin)
        ));
        assert!(matches!(
            local_href("http://dav.example.test/a", None),
            Err(HrefError::OtherOrigin)
        ));
        for href in [
            "/a/%z",
            "/a/%FF",
            "/a?query",
            "/a#fragment",
            "//dav.example.test/a",
            "http://dav.example.test:wrong/a",
            "http://user@dav.example.test/a",
        ] {
            assert!(
                matches!(
                    local_href(href, authority.as_ref()),
                    Err(HrefError::Malformed)
                ),
                "{href}"
            );
        }
        assert_eq!(decode_segment("a%25z").as_deref(), Some("a%z"));
        assert_eq!(decode_segment("u%2Fa").as_deref(), Some("u/a"));
    }
}
