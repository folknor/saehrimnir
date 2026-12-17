//! Graph GAL search over the fixture's account-backed user collection.

use axum::{
    Router,
    extract::{OriginalUri, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};

use super::{AppState, error, odata, ok_json, profile::serialize_user};
use crate::lua::{Override, req_set_str};

const CONTEXT: &str = "https://graph.microsoft.com/v1.0/$metadata#users";

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1.0/users", get(list_users))
        .route("/v1.0/me/users", get(list_users))
}

async fn list_users(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Response {
    let query = odata::OdataQuery::parse(raw.as_deref());
    // Graph v1.0 clients double-encode ampersands in directory search.
    let search = query.search.as_deref().map(|s| s.replace("%26", "&"));
    let filter = query.filter.as_deref();
    let mut consistency = headers.get_all("ConsistencyLevel").iter();
    let level = consistency.next();
    let eventual = level.is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"eventual"))
        && consistency.next().is_none();

    if let Some(dispatcher) = &state.shared.dispatcher
        && let Override::Tagged { status, message } =
            dispatcher.dispatch("graph", "list_users", |req| {
                for (key, value) in [
                    ("search", search.as_deref()),
                    ("filter", filter),
                    ("consistency_level", level.and_then(|h| h.to_str().ok())),
                ] {
                    if let Some(value) = value {
                        req_set_str(req, key, value)?;
                    }
                }
                Ok(())
            })
    {
        let http_status = match status.as_str() {
            "Authorization_RequestDenied" => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_REQUEST,
        };
        return error(http_status, &status, &message);
    }

    let pairs = odata::parse_query_pairs(raw.as_deref().unwrap_or_default());
    for key in ["$search", "$filter"] {
        if pairs.iter().filter(|(name, _)| name == key).count() > 1 {
            return bad_query(&format!("{key} given more than once"));
        }
    }
    if search.is_some() && !eventual {
        return error(
            StatusCode::BAD_REQUEST,
            "Request_UnsupportedQuery",
            "$search requires ConsistencyLevel: eventual",
        );
    }
    let Some(search) = parse_disjunction(search.as_deref(), "OR", search_clause) else {
        return bad_query("Invalid directory $search");
    };
    let Some(filter) = parse_disjunction(filter, "or", filter_clause) else {
        return bad_query("Invalid directory $filter");
    };
    let Some(offset) = query.offset() else {
        return error(
            StatusCode::BAD_REQUEST,
            "InvalidQueryParameter",
            "Invalid $skiptoken",
        );
    };
    let page_size = query.page_size(100, 999);

    let fixture = state.fixture();
    let mut accounts = fixture
        .accounts
        .iter()
        .filter(|account| {
            let name = account.name.to_lowercase();
            matches_any(&search, &name) && matches_any(&filter, &name)
        })
        .skip(offset as usize);
    let value = accounts
        .by_ref()
        .take(page_size as usize)
        .map(serialize_user)
        .collect();
    let next_link = if accounts.next().is_some() {
        offset.checked_add(page_size).map(|next| {
            let host = headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("127.0.0.1");
            odata::build_next_link(host, uri.path(), raw.as_deref(), next)
        })
    } else {
        None
    };
    ok_json(odata::collection_envelope(
        CONTEXT, value, next_link, None, None,
    ))
}

fn bad_query(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "BadRequest", message)
}

enum Match {
    Prefix,
    DisplayName,
    Absent,
}

struct Clause {
    kind: Match,
    term: String,
}

fn matches_any(clauses: &[Clause], name: &str) -> bool {
    clauses.is_empty()
        || clauses.iter().any(|clause| match clause.kind {
            Match::Prefix => name.starts_with(&clause.term),
            Match::DisplayName => {
                name.starts_with(&clause.term) || display_name_words_match(name, &clause.term)
            }
            Match::Absent => false,
        })
}

fn words(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn display_name_words_match(name: &str, term: &str) -> bool {
    let mut needles = words(term).peekable();
    needles.peek().is_some()
        && needles.all(|needle| words(name).any(|word| word.starts_with(needle)))
}

fn parse_disjunction(
    expression: Option<&str>,
    operator: &str,
    parse_clause: fn(&str) -> Option<(Clause, &str)>,
) -> Option<Vec<Clause>> {
    let mut clauses = Vec::new();
    let Some(mut input) = expression else {
        return Some(clauses);
    };
    loop {
        let (clause, rest) = parse_clause(input.trim_start())?;
        clauses.push(clause);
        let rest = rest.trim_start();
        if rest.is_empty() {
            return Some(clauses);
        }
        input = rest.strip_prefix(operator)?;
    }
}

fn search_clause(input: &str) -> Option<(Clause, &str)> {
    let (field, value) = input.strip_prefix('"')?.split_once(':')?;
    let kind = match field {
        "displayName" => Match::DisplayName,
        "mail" | "userPrincipalName" => Match::Prefix,
        // Fixture accounts have an address, with no given name or surname.
        "givenName" | "surname" => Match::Absent,
        _ => return None,
    };

    let mut chars = value.chars();
    let mut term = String::new();
    loop {
        match chars.next()? {
            '"' => break,
            '\\' => match chars.next()? {
                escaped @ ('"' | '\\') => term.push(escaped),
                _ => return None,
            },
            c => term.push(c),
        }
    }
    if term.trim().is_empty() {
        return None;
    }
    Some((
        Clause {
            kind,
            term: term.to_lowercase(),
        },
        chars.as_str(),
    ))
}

fn filter_clause(input: &str) -> Option<(Clause, &str)> {
    let rest = input
        .strip_prefix("startswith")?
        .trim_start()
        .strip_prefix('(')?;
    let (field, rest) = rest.split_once(',')?;
    if !matches!(field.trim(), "displayName" | "mail") {
        return None;
    }

    let mut chars = rest.trim_start().strip_prefix('\'')?.chars();
    let mut term = String::new();
    loop {
        match chars.next()? {
            '\'' if chars.as_str().starts_with('\'') => {
                chars.next();
                term.push('\'');
            }
            '\'' => break,
            c => term.push(c),
        }
    }
    let tail = chars.as_str().trim_start().strip_prefix(')')?;
    Some((
        Clause {
            kind: Match::Prefix,
            term: term.to_lowercase(),
        },
        tail,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_clause_unescapes_literal_quotes_and_backslashes() {
        let (clause, tail) =
            search_clause(r#""mail:A\\B\"&C" OR "mail:d""#).expect("valid directory clause");
        assert_eq!(clause.term, r#"a\b"&c"#);
        assert_eq!(tail, r#" OR "mail:d""#);
    }
}
