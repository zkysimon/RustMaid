//! Read helpers used directly by plugins. The Modify callbacks retain SDK
//! entities, requests and in-memory file objects in the plugin's worker.
use super::view;
use crate::item;
use pyo3::{prelude::*, types::PyDict};

mod account;
mod status;
#[cfg(test)]
mod tests;

pub(super) fn install(
    py: Python<'_>,
    modules: &Bound<'_, PyDict>,
    glue: &Bound<'_, PyAny>,
    modify: bool,
) -> PyResult<()> {
    status::install(&view(py, modules, "status")?, glue)?;
    if modify {
        let account = view(py, modules, "account")?;
        account.setattr("lang", item(modules, "pagermaid.utils")?.getattr("lang")?)?;
        account::install(&account, glue)?;
    }
    Ok(())
}
