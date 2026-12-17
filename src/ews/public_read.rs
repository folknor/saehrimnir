//! Resolve public content against the Read right on its current folder.

use crate::fixture::{
    Attachment, Fixture, PublicFolder, PublicItem,
    public_pim::{PublicPim, PublicPimData},
};

use super::item_read::ItemSelector;

pub(super) enum ReadError {
    Missing,
    Denied,
}

pub(super) const DENIED_CODE: &str = "ErrorAccessDenied";
pub(super) const DENIED_MESSAGE: &str = "Read right not held";

pub(super) enum Item<'a> {
    Mail(&'a PublicFolder, &'a PublicItem),
    Pim(&'a PublicPim),
}

fn require_read(folder: &PublicFolder) -> Result<&PublicFolder, ReadError> {
    if folder.effective_rights.read {
        Ok(folder)
    } else {
        Err(ReadError::Denied)
    }
}

pub(super) fn folder<'a>(fixture: &'a Fixture, id: &str) -> Result<&'a PublicFolder, ReadError> {
    require_read(fixture.public_folder(id).ok_or(ReadError::Missing)?)
}

pub(super) fn item<'a>(
    fixture: &'a Fixture,
    selector: &ItemSelector,
) -> Result<Item<'a>, ReadError> {
    let id = match selector {
        ItemSelector::Item(id) | ItemSelector::Master(id) => id,
        ItemSelector::Invalid => return Err(ReadError::Missing),
    };
    if let Some((folder, item)) = fixture.public_pim_item(id) {
        require_read(folder)?;
        if matches!(selector, ItemSelector::Master(_)) {
            let PublicPimData::Event(event) = &item.data else {
                return Err(ReadError::Missing);
            };
            let master_id = event
                .fields
                .master_id
                .as_deref()
                .ok_or(ReadError::Missing)?;
            return folder
                .pim_items
                .iter()
                .find(|item| item.id == master_id)
                .map(Item::Pim)
                .ok_or(ReadError::Missing);
        }
        return Ok(Item::Pim(item));
    }
    let item = fixture.public_item(id).ok_or(ReadError::Missing)?;
    let folder = folder(fixture, &item.folder_id)?;
    if matches!(selector, ItemSelector::Master(_)) {
        return Err(ReadError::Missing);
    }
    Ok(Item::Mail(folder, item))
}

pub(super) fn attachment<'a>(fixture: &'a Fixture, id: &str) -> Result<&'a Attachment, ReadError> {
    let (owner, attachment) = fixture.public_attachment(id).ok_or(ReadError::Missing)?;
    folder(fixture, &owner.folder_id)?;
    Ok(attachment)
}
