//! Public-mail FindItem restrictions, sorting and row projection.
//!
//! Legacy public items inherit their wire type from the folder. Only
//! Message rows can carry From and IsRead, even when explicitly requested.

use std::fmt::Write;

use crate::web::Response;
use jiff::Timestamp;

use crate::caldav::xml::Element;
use crate::fixture::{Fixture, PublicFolder, PublicItem};

use super::item_read::{IndexedPage, MESSAGES, Page, Shape, TYPES};
use super::{item_change_key, item_class_for, item_state_xml, xml};

const ARTICLE_URI: &str = r#"<t:ExtendedFieldURI PropertyTag="0x0E23" PropertyType="Integer"/>"#;

fn is_article_field(tag: &str, property_type: &str) -> bool {
    let tag = tag.trim();
    let hex = tag.strip_prefix("0x").or_else(|| tag.strip_prefix("0X"));
    let number = match hex {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => tag.parse(),
    };
    property_type == "Integer" && number == Ok(0x0E23)
}

#[derive(Clone, Copy)]
enum Field {
    Received,
    Created,
    ArticleNumber,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Value {
    Time(Timestamp),
    Number(i64),
}

impl Field {
    fn read(node: &Element) -> Result<Self, String> {
        if node.is(TYPES, "FieldURI") {
            match node.attr("FieldURI") {
                Some("item:DateTimeReceived") => return Ok(Self::Received),
                Some("item:DateTimeCreated") => return Ok(Self::Created),
                _ => {}
            }
        }
        if node.is(TYPES, "ExtendedFieldURI")
            && let (Some(tag), Some(property_type)) =
                (node.attr("PropertyTag"), node.attr("PropertyType"))
            && is_article_field(tag, property_type)
        {
            return Ok(Self::ArticleNumber);
        }
        Err("unsupported public mail field".into())
    }

    fn value(self, item: &PublicItem) -> Option<Value> {
        match self {
            Self::Received => item.received_at.map(Value::Time),
            Self::Created => item.created_at.map(Value::Time),
            Self::ArticleNumber => item.article_number.map(|n| Value::Number(i64::from(n))),
        }
    }

    fn bound(self, value: &str) -> Result<Value, String> {
        match self {
            Self::Received | Self::Created => {
                crate::timeutil::parse_wire_instant(value).map(Value::Time)
            }
            Self::ArticleNumber => value
                .parse()
                .map(Value::Number)
                .map_err(|_| "invalid article number bound".into()),
        }
    }
}

enum Restriction {
    And(Vec<Self>),
    Not(Box<Self>),
    Exists(Field),
    AtLeast(Field, Value),
}

impl Restriction {
    fn read(node: &Element) -> Result<Self, String> {
        let children = node.children.as_slice();
        if node.is(TYPES, "And") && !children.is_empty() {
            return children
                .iter()
                .map(Self::read)
                .collect::<Result<_, _>>()
                .map(Self::And);
        }
        if let [child] = children {
            if node.is(TYPES, "Not") {
                return Ok(Self::Not(Box::new(Self::read(child)?)));
            }
            if node.is(TYPES, "Exists") {
                return Ok(Self::Exists(Field::read(child)?));
            }
        }
        if node.is(TYPES, "IsGreaterThanOrEqualTo")
            && let [uri, operand] = children
            && operand.is(TYPES, "FieldURIOrConstant")
            && let [constant] = operand.children.as_slice()
            && constant.is(TYPES, "Constant")
            && let Some(value) = constant.attr("Value")
        {
            let field = Field::read(uri)?;
            return Ok(Self::AtLeast(field, field.bound(value)?));
        }
        Err("unsupported public mail restriction".into())
    }

    fn matches(&self, item: &PublicItem) -> bool {
        match self {
            Self::And(clauses) => clauses.iter().all(|clause| clause.matches(item)),
            Self::Not(clause) => !clause.matches(item),
            Self::Exists(field) => field.value(item).is_some(),
            Self::AtLeast(field, bound) => field.value(item).is_some_and(|value| value >= *bound),
        }
    }
}

fn restriction(node: &Element) -> Result<Restriction, String> {
    match node.children.as_slice() {
        [child] => Restriction::read(child),
        _ => Err("Restriction requires a single expression".into()),
    }
}

fn sort_field(node: &Element) -> Result<Field, String> {
    if let [order] = node.children.as_slice()
        && order.is(TYPES, "FieldOrder")
        && order.attr("Order") == Some("Ascending")
        && let [uri] = order.children.as_slice()
    {
        return Field::read(uri);
    }
    Err("SortOrder requires a single Ascending FieldOrder".into())
}

pub(super) fn find(
    fixture: &Fixture,
    folder: &PublicFolder,
    op: &Element,
) -> Result<Response, String> {
    let view = op
        .sole_child(MESSAGES, "IndexedPageItemView")?
        .map(IndexedPage::read)
        .transpose()?;
    let filter = op
        .sole_child(MESSAGES, "Restriction")?
        .map(restriction)
        .transpose()?;
    let sort = op
        .sole_child(MESSAGES, "SortOrder")?
        .map(sort_field)
        .transpose()?;
    let shape = Shape::read(op)?;
    let article_requested = shape
        .extended
        .iter()
        .any(|(tag, property_type)| is_article_field(tag, property_type));
    let mut items: Vec<_> = fixture
        .public_items_in(&folder.id)
        .filter(|item| filter.as_ref().is_none_or(|filter| filter.matches(item)))
        .collect();
    if let Some(field) = sort {
        items.sort_by_key(|item| {
            let value = field.value(item);
            (value.is_none(), value)
        });
    }
    let count = items.len();
    let page = view.map_or_else(|| Page::unindexed(count, count), |view| view.select(count));
    let (class, element) = item_class_for(&folder.folder_class);
    let include_from = fixture.quirks.ews.message_addresses(element) && shape.wants("message:From");
    let rows = items[page.rows.clone()]
        .iter()
        .map(|item| {
            row(
                item,
                &class,
                element,
                &shape,
                article_requested,
                include_from,
            )
        })
        .collect::<String>();
    Ok(page.respond(&rows))
}

pub(super) fn timestamp_xml(name: &str, timestamp: Option<Timestamp>) -> String {
    timestamp.map_or_else(String::new, |timestamp| {
        format!("<t:{name}>{timestamp}</t:{name}>")
    })
}

fn row(
    item: &PublicItem,
    class: &str,
    element: &str,
    shape: &Shape,
    article_requested: bool,
    include_from: bool,
) -> String {
    let ck = item_change_key(item);
    let mut row = format!(
        "<t:{element}><t:ItemId Id=\"{}\" ChangeKey=\"{ck}\"/>",
        xml::escape(&item.id)
    );
    if shape.wants("item:ItemClass") {
        let _ = write!(row, "<t:ItemClass>{}</t:ItemClass>", xml::escape(class));
    }
    if shape.wants("item:Subject") {
        let _ = write!(row, "<t:Subject>{}</t:Subject>", xml::escape(&item.subject));
    }
    if shape.wants("item:DateTimeReceived") {
        row.push_str(&timestamp_xml("DateTimeReceived", item.received_at));
    }
    let (categories, flag, is_read) = item_state_xml(item, element);
    if shape.wants("item:Categories") {
        row.push_str(&categories);
    }
    if shape.all_properties() || shape.requests("item:DateTimeCreated") {
        row.push_str(&timestamp_xml("DateTimeCreated", item.created_at));
    }
    if article_requested && let Some(number) = item.article_number {
        let _ = write!(
            row,
            "<t:ExtendedProperty>{ARTICLE_URI}<t:Value>{number}</t:Value></t:ExtendedProperty>"
        );
    }
    if shape.wants("item:Flag") {
        row.push_str(&flag);
    }
    if include_from {
        let _ = write!(
            row,
            "<t:From><t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox></t:From>",
            xml::escape(&item.from.email)
        );
    }
    if shape.wants("message:IsRead") {
        row.push_str(&is_read);
    }
    let _ = write!(row, "</t:{element}>");
    row
}
