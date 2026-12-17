//! CardDAV addressbook-query, including the filter and limit used by
//! directory lookup. The same report operates on ordinary address books.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

use super::{bad_request, contact_etag, segment, vcard, write_card};
use crate::caldav::xml::{CARDDAV, DAV, Element, Multistatus, PropertySelection};
use crate::fixture::{Contact, DirectoryPerson, Fixture};

enum QueryError {
    Malformed(String),
    Unsupported(&'static str),
}

impl From<String> for QueryError {
    fn from(message: String) -> Self {
        Self::Malformed(message)
    }
}

impl QueryError {
    fn respond(self) -> Response {
        match self {
            Self::Malformed(message) => bad_request(&message),
            Self::Unsupported(condition) => (
                StatusCode::FORBIDDEN,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "application/xml; charset=utf-8",
                )],
                format!(
                    r#"<D:error xmlns:D="DAV:" xmlns:C="{CARDDAV}"><C:{condition}/></D:error>"#
                ),
            )
                .into_response(),
        }
    }
}

fn malformed(message: &str) -> QueryError {
    QueryError::Malformed(message.into())
}

#[derive(Clone, Copy)]
enum Test {
    Any,
    All,
}

impl Test {
    fn parse(el: &Element) -> Result<Self, QueryError> {
        match el.attr("test").unwrap_or("anyof") {
            "anyof" => Ok(Self::Any),
            "allof" => Ok(Self::All),
            _ => Err(malformed("test must be anyof or allof")),
        }
    }

    fn holds(self, mut results: impl Iterator<Item = bool>) -> bool {
        match self {
            Self::Any => results.any(|value| value),
            Self::All => results.all(|value| value),
        }
    }
}

enum Collation {
    Octet,
    Ascii,
    Unicode,
}

impl Collation {
    fn fold(&self, value: &str) -> String {
        match self {
            Self::Octet => value.into(),
            Self::Ascii => value.to_ascii_lowercase(),
            Self::Unicode => value.to_lowercase(),
        }
    }
}

enum MatchType {
    Contains,
    Equals,
    StartsWith,
    EndsWith,
}

struct TextMatch {
    collation: Collation,
    kind: MatchType,
    needle: String,
    negate: bool,
}

impl TextMatch {
    fn parse(el: &Element) -> Result<Self, QueryError> {
        let text = el.pcdata()?;
        let kind = match el.attr("match-type").unwrap_or("contains") {
            "contains" => MatchType::Contains,
            "equals" => MatchType::Equals,
            "starts-with" => MatchType::StartsWith,
            "ends-with" => MatchType::EndsWith,
            _ => return Err(malformed("unknown text-match match-type")),
        };
        let negate = match el.attr("negate-condition").unwrap_or("no") {
            "no" => false,
            "yes" => true,
            _ => return Err(malformed("negate-condition must be yes or no")),
        };
        let collation = match el.attr("collation").unwrap_or("i;unicode-casemap") {
            "i;octet" => Collation::Octet,
            "i;ascii-casemap" => Collation::Ascii,
            "i;unicode-casemap" => Collation::Unicode,
            _ => return Err(QueryError::Unsupported("supported-collation")),
        };
        let needle = collation.fold(text);
        Ok(Self {
            collation,
            kind,
            needle,
            negate,
        })
    }

    fn holds(&self, values: &[String]) -> bool {
        values.iter().any(|value| {
            let value = self.collation.fold(value);
            match self.kind {
                MatchType::Contains => value.contains(&self.needle),
                MatchType::Equals => value == self.needle,
                MatchType::StartsWith => value.starts_with(&self.needle),
                MatchType::EndsWith => value.ends_with(&self.needle),
            }
        }) != self.negate
    }
}

enum PropertyTest {
    Defined,
    NotDefined,
    Text(Test, Vec<TextMatch>),
}

struct Filter {
    name: String,
    test: PropertyTest,
}

impl Filter {
    fn parse(el: &Element) -> Result<Self, QueryError> {
        let name = el
            .attr("name")
            .filter(|name| !name.is_empty())
            .ok_or_else(|| malformed("prop-filter requires name"))?
            .to_ascii_uppercase();
        let combine = Test::parse(el)?;
        if !el.text.trim().is_empty() {
            return Err(malformed("prop-filter must contain elements"));
        }
        let not_defined = el.sole_child(CARDDAV, "is-not-defined")?;
        let test = if let Some(child) = not_defined {
            if el.children.len() != 1 || !child.pcdata()?.trim().is_empty() {
                return Err(malformed("is-not-defined must be empty and alone"));
            }
            PropertyTest::NotDefined
        } else if el.children.is_empty() {
            PropertyTest::Defined
        } else {
            let mut tests = Vec::new();
            for child in &el.children {
                if child.is(CARDDAV, "param-filter") {
                    return Err(QueryError::Unsupported("supported-filter"));
                }
                if !child.is(CARDDAV, "text-match") {
                    return Err(malformed("unexpected prop-filter child"));
                }
                tests.push(TextMatch::parse(child)?);
            }
            PropertyTest::Text(combine, tests)
        };
        if !matches!(
            name.as_str(),
            "FN" | "N"
                | "EMAIL"
                | "TEL"
                | "ADR"
                | "ORG"
                | "TITLE"
                | "NOTE"
                | "NICKNAME"
                | "CATEGORIES"
                | "UID"
                | "URL"
        ) {
            return Err(QueryError::Unsupported("supported-filter"));
        }
        Ok(Self { name, test })
    }

    fn holds(&self, properties: &[(String, Vec<String>)]) -> bool {
        let mut occurrences = properties
            .iter()
            .filter(|(name, _)| *name == self.name)
            .map(|(_, values)| values);
        match &self.test {
            PropertyTest::Defined => occurrences.next().is_some(),
            PropertyTest::NotDefined => occurrences.next().is_none(),
            PropertyTest::Text(combine, tests) => {
                occurrences.any(|values| combine.holds(tests.iter().map(|test| test.holds(values))))
            }
        }
    }
}

fn report_properties(root: &Element) -> Result<PropertySelection, QueryError> {
    let selection = PropertySelection::from_root(root)?.unwrap_or_else(|| {
        PropertySelection::explicit(&[(DAV, "getetag"), (CARDDAV, "address-data")])
    });
    for data in super::xml::selected_properties(root).filter(|el| el.is(CARDDAV, "address-data")) {
        if !data.text.trim().is_empty()
            || data.attr("version").is_some_and(|v| v != "3.0")
            || data
                .attr("content-type")
                .is_some_and(|t| !t.eq_ignore_ascii_case("text/vcard"))
            || data.children.len() > 1
            || data.children.first().is_some_and(|el| {
                !el.is(CARDDAV, "allprop") || !el.children.is_empty() || !el.text.trim().is_empty()
            })
        {
            return Err(QueryError::Unsupported("supported-address-data"));
        }
    }
    Ok(selection)
}

pub(super) fn multiget_properties(root: &Element) -> Result<PropertySelection, Response> {
    if !root.text.trim().is_empty()
        || root
            .children
            .iter()
            .any(|el| !PropertySelection::is_selector(el) && !el.is(DAV, "href"))
        || root.children_named(DAV, "href").next().is_none()
    {
        return Err(bad_request(
            "addressbook-multiget requires direct DAV:href elements and optional property selection",
        ));
    }
    report_properties(root).map_err(QueryError::respond)
}

struct Query {
    properties: PropertySelection,
    test: Test,
    filters: Vec<Filter>,
    limit: Option<usize>,
}

impl Query {
    fn parse(root: &Element) -> Result<Self, QueryError> {
        if !root.text.trim().is_empty()
            || root.children.iter().any(|child| {
                !PropertySelection::is_selector(child)
                    && !child.is(CARDDAV, "filter")
                    && !child.is(CARDDAV, "limit")
            })
        {
            return Err(malformed("unexpected addressbook-query content"));
        }
        let properties = report_properties(root)?;
        let filter = root
            .sole_child(CARDDAV, "filter")?
            .ok_or_else(|| malformed("addressbook-query requires filter"))?;
        if !filter.text.trim().is_empty()
            || filter
                .children
                .iter()
                .any(|el| !el.is(CARDDAV, "prop-filter"))
        {
            return Err(malformed("filter must contain prop-filter elements"));
        }
        let test = Test::parse(filter)?;
        let filters = filter
            .children
            .iter()
            .map(Filter::parse)
            .collect::<Result<_, _>>()?;
        let limit = root
            .sole_child(CARDDAV, "limit")?
            .map(parse_limit)
            .transpose()?;
        Ok(Self {
            properties,
            test,
            filters,
            limit,
        })
    }

    fn matches(&self, body: &str) -> bool {
        if self.filters.is_empty() {
            return true;
        }
        // A deliberately malformed fixture card must reach hydration, so
        // the client can record its failed id instead of missing it silently.
        let Some(properties) = vcard::search_values(body) else {
            return true;
        };
        self.test
            .holds(self.filters.iter().map(|filter| filter.holds(&properties)))
    }
}

fn parse_limit(limit: &Element) -> Result<usize, QueryError> {
    let [value] = limit.children.as_slice() else {
        return Err(malformed("limit requires one nresults"));
    };
    if !value.is(CARDDAV, "nresults") || !limit.text.trim().is_empty() {
        return Err(malformed("limit requires one nresults"));
    }
    let digits = value.pcdata()?.trim();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(malformed("nresults must be an unsigned integer"));
    }
    digits
        .parse()
        .map_err(|_| malformed("nresults must be an unsigned integer"))
}

pub(super) enum Card<'a> {
    Personal(&'a Contact),
    Directory(&'a DirectoryPerson),
}

impl Card<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Personal(contact) => &contact.id,
            Self::Directory(person) => &person.id,
        }
    }

    fn body(&self) -> String {
        match self {
            Self::Personal(contact) => vcard::contact_to_vcard(contact),
            Self::Directory(person) => vcard::directory_to_vcard(person),
        }
    }

    fn etag(&self, fixture: &Fixture, body: &str) -> String {
        match self {
            Self::Personal(contact) => contact_etag(fixture, &contact.id),
            Self::Directory(_) => {
                use graviola::hashing::{Hash, Sha256};
                let digest = Sha256::hash(body.as_bytes());
                format!("\"directory-{}\"", crate::b64::encode_url(digest.as_ref()))
            }
        }
    }
}

pub(super) fn report<'a>(
    fixture: &Fixture,
    cards: impl IntoIterator<Item = Card<'a>>,
    collection_href: &str,
    request_path: &str,
    root: &Element,
) -> Response {
    let query = match Query::parse(root) {
        Ok(query) => query,
        Err(error) => return error.respond(),
    };
    let mut cards: Vec<_> = cards.into_iter().collect();
    cards.sort_unstable_by(|a, b| a.id().cmp(b.id()));
    let mut ms = Multistatus::new(CARDDAV);
    let mut remaining = query.limit.unwrap_or(usize::MAX);
    for card in cards {
        let body = card.body();
        if !query.matches(&body) {
            continue;
        }
        if remaining == 0 {
            ms.truncated(request_path);
            break;
        }
        remaining -= 1;
        write_card(
            &mut ms,
            &format!("{collection_href}{}.vcf", segment(card.id())),
            &query.properties,
            || card.etag(fixture, &body),
            &body,
        );
    }
    ms.respond()
}
