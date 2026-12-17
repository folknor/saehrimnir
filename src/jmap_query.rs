//! Resolve query windows once the matching ids are in wire order.

use std::ops::Range;

use serde_json::{Value, json};

const QUERY_LIMIT_CAP: u64 = 256;
const QUERY_LIMIT_DEFAULT: u64 = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryKind {
    Mailbox,
    Records,
    Submission,
}

pub(crate) struct QueryWindow<'a> {
    kind: QueryKind,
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
            value(field)
                .map(|value| {
                    value
                        .as_i64()
                        .ok_or_else(|| invalid(&format!("{field} must be an integer")))
                })
                .transpose()
                .map(Option::unwrap_or_default)
        };

        let position = integer("position")?;
        if position < 0 && kind == QueryKind::Records {
            return Err(invalid("negative position not supported in v0"));
        }
        let limit = value("limit")
            .map(|value| {
                value
                    .as_u64()
                    .ok_or_else(|| invalid("limit must be a non-negative integer"))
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
            (QueryKind::Records, None) => (Some(QUERY_LIMIT_DEFAULT), None),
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
            u64::try_from(position.min(i128::from(i64::MAX))).unwrap_or_default()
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
