//! SOAP item read request and FindItem page framing shared by the public folders.

use std::{collections::BTreeSet, ops::Range};

use axum::response::Response;

use crate::caldav::xml::{Element, parse_tree};

use super::operation_response;

const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
pub(super) const MESSAGES: &str = "http://schemas.microsoft.com/exchange/services/2006/messages";
pub(super) const TYPES: &str = "http://schemas.microsoft.com/exchange/services/2006/types";

pub(super) fn operation(body: &str, name: &str) -> Result<Element, String> {
    let root = parse_tree(body)?;
    if !root.is(SOAP, "Envelope") {
        return Err("expected a SOAP envelope".into());
    }
    root.sole_child(SOAP, "Body")?.ok_or("missing SOAP Body")?;
    let body = root
        .children
        .into_iter()
        .find(|node| node.is(SOAP, "Body"))
        .ok_or("missing SOAP Body")?;
    if matches!(body.children.as_slice(), [op] if op.is(MESSAGES, name)) {
        return body
            .children
            .into_iter()
            .next()
            .ok_or_else(|| format!("missing {name}"));
    }
    Err(format!("expected {name} in SOAP Body"))
}

pub(super) fn parent_folder_id(op: &Element) -> Result<&str, String> {
    if let Some(parent) = op.sole_child(MESSAGES, "ParentFolderIds")?
        && let [node] = parent.children.as_slice()
        && node.is(TYPES, "FolderId")
        && let Some(id) = node.attr("Id")
    {
        return Ok(id);
    }
    Err("FindItem requires exactly one ParentFolderIds/FolderId".into())
}

pub(super) enum ItemSelector {
    Item(String),
    Master(String),
    Invalid,
}

pub(super) struct GetRequest {
    pub shape: Shape,
    pub ids: Vec<ItemSelector>,
}

impl GetRequest {
    pub fn read(body: &str) -> Result<Self, String> {
        let op = operation(body, "GetItem")?;
        let ids = op
            .sole_child(MESSAGES, "ItemIds")?
            .ok_or("missing ItemIds")?;
        let ids = ids
            .children
            .iter()
            .map(|node| {
                if node.is(TYPES, "ItemId")
                    && let Some(id) = node.attr("Id").filter(|id| !id.is_empty())
                {
                    ItemSelector::Item(id.to_string())
                } else if node.is(TYPES, "RecurringMasterItemId")
                    && let Some(id) = node.attr("OccurrenceId").filter(|id| !id.is_empty())
                {
                    ItemSelector::Master(id.to_string())
                } else {
                    ItemSelector::Invalid
                }
            })
            .collect();
        Ok(Self {
            shape: Shape::read(&op)?,
            ids,
        })
    }
}

#[derive(Default)]
pub(super) struct Shape {
    base: Option<String>,
    fields: BTreeSet<String>,
    pub extended: Vec<(String, String)>,
}

impl Shape {
    pub fn read(op: &Element) -> Result<Self, String> {
        let Some(shape) = op.sole_child(MESSAGES, "ItemShape")? else {
            return Ok(Self::default());
        };
        let base = shape
            .sole_child(TYPES, "BaseShape")?
            .map(Element::pcdata)
            .transpose()?
            .map(|s| s.trim().to_string());
        let additional = shape.sole_child(TYPES, "AdditionalProperties")?;
        let fields = additional
            .into_iter()
            .flat_map(|node| node.children_named(TYPES, "FieldURI"))
            .filter_map(|node| node.attr("FieldURI").map(str::to_string))
            .collect();
        let extended = additional
            .into_iter()
            .flat_map(|node| node.children_named(TYPES, "ExtendedFieldURI"))
            .filter_map(|node| {
                Some((
                    node.attr("PropertyTag")?.to_string(),
                    node.attr("PropertyType")?.to_string(),
                ))
            })
            .collect();
        Ok(Self {
            base,
            fields,
            extended,
        })
    }

    pub fn all_properties(&self) -> bool {
        self.base.as_deref() == Some("AllProperties")
    }

    pub fn requests(&self, name: &str) -> bool {
        self.fields.contains(name)
    }

    pub fn wants(&self, name: &str) -> bool {
        self.base.as_deref() != Some("IdOnly") || self.requests(name)
    }
}

pub(super) struct IndexedPage {
    offset: usize,
    cap: usize,
}

impl IndexedPage {
    pub fn read(view: &Element) -> Result<Self, String> {
        if view.attr("BasePoint") != Some("Beginning") {
            return Err("IndexedPageItemView needs BasePoint=Beginning".into());
        }
        let offset = view
            .attr("Offset")
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or("invalid or missing Offset")? as usize;
        Ok(Self {
            offset,
            cap: page_capacity(view)?,
        })
    }

    pub fn select(&self, total: usize) -> Page {
        Page::new(total, self.offset, self.cap, true)
    }
}

pub(super) fn page_capacity(view: &Element) -> Result<usize, String> {
    let cap = view
        .attr("MaxEntriesReturned")
        .and_then(|n| n.parse::<u32>().ok())
        .ok_or("invalid or missing MaxEntriesReturned")?;
    if cap == 0 {
        return Err("MaxEntriesReturned must be positive".into());
    }
    Ok(cap as usize)
}

pub(super) struct Page {
    total: usize,
    pub rows: Range<usize>,
    next_offset: Option<usize>,
}

impl Page {
    pub fn unindexed(total: usize, cap: usize) -> Self {
        Self::new(total, 0, cap, false)
    }

    fn new(total: usize, offset: usize, cap: usize, indexed: bool) -> Self {
        let start = offset.min(total);
        let end = start.saturating_add(cap).min(total);
        Self {
            total,
            rows: start..end,
            next_offset: (indexed && end < total).then_some(end),
        }
    }

    pub fn respond(&self, rows: &str) -> Response {
        let last = self.rows.end == self.total;
        let paging = self.next_offset.map_or_else(String::new, |next| {
            format!(" IndexedPagingOffset=\"{next}\"")
        });
        let total = self.total;
        operation_response(
            "FindItem",
            &format!(
                "<m:FindItemResponseMessage ResponseClass=\"Success\"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder TotalItemsInView=\"{total}\" IncludesLastItemInRange=\"{last}\"{paging}><t:Items>{rows}</t:Items></m:RootFolder></m:FindItemResponseMessage>"
            ),
        )
    }
}
