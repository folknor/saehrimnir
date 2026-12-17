use std::collections::HashSet;

use crate::fixture::Fixture;

/// Check a prospective single-edge reparenting on the live tree. Callers
/// resolve the source and destination and apply the move under the same guard.
pub(crate) fn check_reparent<'a>(
    fixture: &'a Fixture,
    account_id: &str,
    source_id: &str,
    mut parent_id: Option<&'a str>,
) -> Result<(), &'static str> {
    let mut visited = HashSet::new();
    while let Some(id) = parent_id {
        if id == source_id || !visited.insert(id) {
            return Err("would leave a parent cycle");
        }
        let parent = fixture
            .mailbox_by_id(id)
            .filter(|mailbox| mailbox.account_id == account_id)
            .ok_or("has an invalid parent chain")?;
        parent_id = parent.parent_id.as_deref();
    }
    Ok(())
}
