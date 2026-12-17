//! Calendar scheduling addresses have their own URI syntax and identity.

use crate::addr_spec::AddrSpec;

const MAILBOX_KEY_ENCODE: &percent_encoding::AsciiSet = &MAILTO_ENCODE.add(b'@');

const MAILTO_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'!')
    .remove(b'$')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b':')
    .remove(b'@');

#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Mailbox(String),
    Uri(String),
}

/// A calendar address, with its display name and optional CalDAV spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarAddress {
    target: Target,
    pub name: Option<String>,
    dav_uri: Option<String>,
}

impl CalendarAddress {
    pub fn from_mailbox(email: String, name: Option<String>) -> Option<Self> {
        AddrSpec::parse(&email)?;
        Some(Self {
            target: Target::Mailbox(email),
            name,
            dav_uri: None,
        })
    }

    pub(crate) fn from_uri(value: &str, name: Option<String>) -> Option<Self> {
        let (scheme, target) = value.split_once(':')?;
        if scheme.eq_ignore_ascii_case("mailto") {
            if target.contains(['?', '#', ',']) || !valid_escapes(target) {
                return None;
            }
            let email = percent_encoding::percent_decode_str(target)
                .decode_utf8()
                .ok()?;
            Self::from_mailbox(email.into_owned(), name)
        } else {
            if !scheme
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                || !scheme
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
                || target.is_empty()
                || !target
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&c))
                || !valid_escapes(target)
            {
                return None;
            }
            Some(Self {
                target: Target::Uri(value.to_owned()),
                name,
                dav_uri: None,
            })
        }
    }

    pub(crate) fn from_dav(value: &str, name: Option<String>) -> Option<Self> {
        if let Some(mut address) = Self::from_uri(value, name.clone()) {
            if matches!(address.target, Target::Mailbox(_)) {
                let (_, target) = value.split_once(':')?;
                // Preserve the written spelling of legal ASCII URI tokens.
                if target
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'"' | b'<' | b'>'))
                {
                    let written = format!("mailto:{target}");
                    if written != address.uri() {
                        address.dav_uri = Some(written);
                    }
                }
            }
            Some(address)
        } else {
            Self::from_mailbox(value.to_owned(), name)
        }
    }

    pub(crate) fn mailbox(&self) -> Option<&str> {
        match &self.target {
            Target::Mailbox(email) => Some(email),
            Target::Uri(_) => None,
        }
    }

    pub(crate) fn uri(&self) -> String {
        match &self.target {
            Target::Mailbox(email) => mailto_address(email),
            Target::Uri(uri) => uri.clone(),
        }
    }

    pub(crate) fn dav_uri(&self) -> String {
        self.dav_uri.clone().unwrap_or_else(|| self.uri())
    }

    pub(crate) fn carry_dav_spelling(&mut self, prior: &Self) {
        if self.dav_uri.is_none() && self.key() == prior.key() {
            self.dav_uri.clone_from(&prior.dav_uri);
        }
    }

    /// RFC 5321 mailbox equality for mailto. Other schemes get generic
    /// syntax normalization without scheme-specific equivalences.
    pub(crate) fn key(&self) -> String {
        match &self.target {
            Target::Mailbox(email) => {
                let Some(spec) = AddrSpec::parse(email) else {
                    return mailto_address(email);
                };
                format!(
                    "mailto:{}@{}",
                    percent_encoding::utf8_percent_encode(spec.local(), MAILBOX_KEY_ENCODE),
                    spec.domain().to_ascii_lowercase()
                )
            }
            Target::Uri(uri) => {
                let Some((scheme, target)) = uri.split_once(':') else {
                    return uri.clone();
                };
                let target = normalize_escapes(target);
                if let Some(authority_and_path) = target.strip_prefix("//") {
                    let (authority, rest) = authority_and_path.split_at(
                        authority_and_path
                            .find(['/', '?', '#'])
                            .unwrap_or(authority_and_path.len()),
                    );
                    let (userinfo, host) = authority
                        .rsplit_once('@')
                        .map_or(("", authority), |(user, host)| (user, host));
                    let host = host.to_ascii_lowercase();
                    if userinfo.is_empty() {
                        format!("{}://{host}{rest}", scheme.to_ascii_lowercase())
                    } else {
                        format!("{}://{userinfo}@{host}{rest}", scheme.to_ascii_lowercase())
                    }
                } else {
                    format!("{}:{target}", scheme.to_ascii_lowercase())
                }
            }
        }
    }

    /// Account lookup keeps the mock's case-insensitive username convention.
    pub(crate) fn matches_account(&self, account: &str) -> bool {
        let Some((actual, principal)) = self
            .mailbox()
            .and_then(AddrSpec::parse)
            .zip(AddrSpec::parse(account))
        else {
            return false;
        };
        actual.local().eq_ignore_ascii_case(principal.local())
            && actual.domain().eq_ignore_ascii_case(principal.domain())
    }
}

pub(crate) fn mailto_address(email: &str) -> String {
    format!(
        "mailto:{}",
        percent_encoding::utf8_percent_encode(email, MAILTO_ENCODE)
    )
}

fn valid_escapes(value: &str) -> bool {
    value.split('%').skip(1).all(|tail| {
        tail.as_bytes()
            .get(..2)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    })
}

fn normalize_escapes(value: &str) -> String {
    let mut output = String::new();
    let mut pieces = value.split('%');
    output.push_str(pieces.next().unwrap_or_default());
    for piece in pieces {
        // Checked at construction, so the first two bytes are ASCII hex.
        let (hex, rest) = piece.split_at(2);
        let decoded = u8::from_str_radix(hex, 16).ok();
        if let Some(byte) = decoded.filter(|b| b.is_ascii_alphanumeric() || b"-._~".contains(b)) {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push_str(&hex.to_ascii_uppercase());
        }
        output.push_str(rest);
    }
    output
}
