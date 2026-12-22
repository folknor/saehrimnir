//! Scenario = fixture data + optional reactive-callback dispatcher.
//!
//! `scenario::load_with_files` also records the inputs for `run.rs`.
//! It dispatches by extension: `.lua` files go through the dellingr
//! loader (which retains the VM as a [`Dispatcher`] for callbacks);
//! everything else parses as TOML. Both support change scripts and
//! announce triggers. Only Lua provides reactive callbacks.

use std::path::Path;
use std::sync::Arc;

use crate::fixture;
use crate::lua::{self, Dispatcher};
use crate::shared::{self, FixtureHandle};

/// Protocols share the validated fixture and, for Lua, one callback VM.
#[derive(Clone)]
pub struct Scenario {
    pub fixture: FixtureHandle,
    pub dispatcher: Option<Arc<Dispatcher>>,
}

/// Load a scenario from a path. `.lua` extensions go through the
/// dellingr-backed loader; everything else parses as TOML and the
/// dispatcher is `None`.
pub fn load(path: &Path) -> Result<Scenario, String> {
    load_with_files(path, &mut fixture::FixtureFiles::for_source(path))
}

pub(crate) fn load_with_files(
    path: &Path,
    files: &mut fixture::FixtureFiles,
) -> Result<Scenario, String> {
    if path.extension().is_some_and(|e| e == "lua") {
        let (fixture, dispatcher) = lua::load_with_dispatcher(path, files)?;
        Ok(Scenario {
            fixture: shared::handle(fixture),
            dispatcher: Some(Arc::new(dispatcher)),
        })
    } else {
        let fixture = fixture::load_toml(path, files)?;
        Ok(Scenario {
            fixture: shared::handle(fixture),
            dispatcher: None,
        })
    }
}
