//! Shared JMAP query arguments, comparator syntax and result windowing.

use std::{cmp::Ordering, ops::Range};

use serde_json::{Map, Value, json};

const MAX_JMAP_INT: i64 = (1 << 53) - 1;
const QUERY_LIMIT_CAP: u64 = 256;
const QUERY_LIMIT_DEFAULT: u64 = 50;

#[derive(Clone, Copy)]
pub(crate) enum Collation {
    UnicodeLowercase,
    AsciiCasemap,
    Octet,
}

pub(crate) const NAMED_COLLATIONS: [(&str, Collation); 2] = [
    ("i;ascii-casemap", Collation::AsciiCasemap),
    ("i;octet", Collation::Octet),
];

impl Collation {
    pub(crate) fn compare(self, a: &str, b: &str) -> Ordering {
        match self {
            Self::UnicodeLowercase => a.to_lowercase().cmp(&b.to_lowercase()),
            Self::AsciiCasemap => a
                .bytes()
                .map(|byte| byte.to_ascii_uppercase())
                .cmp(b.bytes().map(|byte| byte.to_ascii_uppercase())),
            Self::Octet => a.cmp(b),
        }
    }
}

pub(crate) struct Comparator<'a> {
    pub property: &'a str,
    pub ascending: bool,
    pub fields: &'a Map<String, Value>,
    collation: Option<&'a str>,
}

impl<'a> Comparator<'a> {
    pub(crate) fn parse_sort(sort: Option<&'a Value>) -> Result<Vec<Self>, Value> {
        match sort {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(list)) => list.iter().map(Self::parse).collect(),
            Some(_) => Err(invalid("sort must be an array or null")),
        }
    }

    fn parse(value: &'a Value) -> Result<Self, Value> {
        let fields = value
            .as_object()
            .ok_or_else(|| invalid("comparator must be an object"))?;
        let property = fields
            .get("property")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("comparator requires a string property"))?;
        let ascending = boolean(fields.get("isAscending"), "isAscending", true)?;
        let collation = fields
            .get("collation")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| invalid("collation must be a string"))
            })
            .transpose()?;
        Ok(Self {
            property,
            ascending,
            fields,
            collation,
        })
    }

    /// RFC 8620 section 5.5 ignores collation on keys whose type is not String.
    /// Only a comparator that compares text resolves a named algorithm.
    pub(crate) fn text_collation(&self) -> Result<Collation, Value> {
        let Some(name) = self.collation else {
            return Ok(Collation::UnicodeLowercase);
        };
        NAMED_COLLATIONS
            .into_iter()
            .find_map(|(supported, collation)| {
                supported.eq_ignore_ascii_case(name).then_some(collation)
            })
            .ok_or_else(|| unsupported_sort(&format!("unsupported collation {name:?}")))
    }
}

pub(crate) fn unsupported_sort(description: &str) -> Value {
    json!({"type": "unsupportedSort", "description": description})
}

fn boolean(value: Option<&Value>, field: &str, default: bool) -> Result<bool, Value> {
    value.map_or(Ok(default), |value| {
        value
            .as_bool()
            .ok_or_else(|| invalid(&format!("{field} must be a boolean")))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryKind {
    Mailbox,
    Records,
    Submission,
}

pub(crate) struct QueryWindow<'a> {
    kind: QueryKind,
    pub calculate_total: bool,
    position: i64,
    limit: Option<u64>,
    anchor: Option<&'a str>,
    anchor_offset: i64,
}

pub(crate) struct Page {
    pub range: Range<usize>,
    pub position: u64,
    pub reduced_limit: Option<u64>,
}

impl<'a> QueryWindow<'a> {
    pub(crate) fn parse(args: &'a Value, kind: QueryKind) -> Result<Self, Value> {
        let value = |field| args.get(field).filter(|value| !value.is_null());
        let integer = |field| {
            args.get(field)
                .map(|value| {
                    value
                        .as_i64()
                        .filter(|value| (-MAX_JMAP_INT..=MAX_JMAP_INT).contains(value))
                        .ok_or_else(|| invalid(&format!("{field} must be a JMAP Int")))
                })
                .transpose()
                .map(Option::unwrap_or_default)
        };

        let position = integer("position")?;
        let limit = value("limit")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|&value| value <= MAX_JMAP_INT as u64)
                    .ok_or_else(|| invalid("limit must be a JMAP UnsignedInt"))
            })
            .transpose()?;
        let anchor = value("anchor")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| invalid("anchor must be a string"))
            })
            .transpose()?;
        let anchor_offset = integer("anchorOffset")?;
        Ok(Self {
            kind,
            calculate_total: boolean(args.get("calculateTotal"), "calculateTotal", false)?,
            position,
            limit,
            anchor,
            anchor_offset,
        })
    }

    pub(crate) fn resolve<T>(&self, matches: &[T], id: impl Fn(&T) -> &str) -> Result<Page, Value> {
        let total = matches.len();
        let position = if let Some(anchor) = self.anchor {
            // Resolve after filtering, sorting and (for mail) thread collapse.
            // Bifrost resumes after the last id it saw and rejects a repeat.
            let index = matches
                .iter()
                .position(|item| id(item) == anchor)
                .ok_or_else(|| {
                    json!({
                        "type": "anchorNotFound",
                        "description": format!("anchor {anchor:?} is not in the query results"),
                    })
                })?;
            index as i128 + i128::from(self.anchor_offset)
        } else if self.position < 0 {
            total as i128 + i128::from(self.position)
        } else {
            i128::from(self.position)
        };
        // Negative overshoots clamp to the head with the requested page size.
        let position = position.max(0);
        let start = usize::try_from(position).unwrap_or(usize::MAX).min(total);
        let (limit, reduced_limit) = match (self.kind, self.limit) {
            (QueryKind::Submission, limit) => (limit, None),
            (QueryKind::Records, None) => (Some(QUERY_LIMIT_DEFAULT), Some(QUERY_LIMIT_DEFAULT)),
            (_, Some(limit)) if limit > QUERY_LIMIT_CAP => {
                (Some(QUERY_LIMIT_CAP), Some(QUERY_LIMIT_CAP))
            }
            (_, limit) => (limit, None),
        };
        let end = limit.map_or(total, |limit| {
            start
                .saturating_add(usize::try_from(limit).unwrap_or(usize::MAX))
                .min(total)
        });
        let position = if self.kind == QueryKind::Records {
            // Retain the reported position for empty pages beyond the end.
            u64::try_from(position.min(i128::from(MAX_JMAP_INT))).unwrap_or_default()
        } else {
            start as u64
        };
        Ok(Page {
            range: start..end,
            position,
            reduced_limit,
        })
    }
}

fn invalid(description: &str) -> Value {
    json!({"type": "invalidArguments", "description": description})
}

#[cfg(test)]
mod tests {
    use super::Collation;

    #[test]
    fn ascii_casemap_uppercases_only_ascii_before_ordering() {
        let ascii = Collation::AsciiCasemap;
        assert!(ascii.compare("a", "_").is_lt());
        assert!(ascii.compare("A", "a").is_eq());
        assert!(ascii.compare("\u{c9}", "\u{e9}").is_lt());
    }
}
