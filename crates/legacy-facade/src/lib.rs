//! Rust/PyO3 facade for a single legacy worker generation.
//!
//! [`install`] takes the instance directory containing `plugins/` and `data/`,
//! and a bridge whose `pyro` and `modify` attributes are the real SDK clients.
//! It loads active Python files and packages. Dialect overrides in
//! `data/plugin_dialects.json` take precedence over saved origins and source detection.
//!
//! `registrations()` returns JSON-compatible dictionaries with a plugin ID,
//! string handler ID, dialect, command (or None), event kind, priority, and
//! permission metadata. `issues()` lists failed entrypoints and import dependents
//! by family, plugin ID, and error. The host authorizes a route and constructs its SDK
//! event, then awaits `dispatch(plugin, handler, event)`. True stops delivery,
//! False reports a handled direct callback, and "continue" and "skipped" preserve
//! explicit continuation and filter misses. For a Pyrogram raw route pass
//! `(raw_update, users_by_id, chats_by_id)`. A Telethon raw route takes the TL update.
//!
//! Await `startup()` and `shutdown()` for the shared services and lifecycle hooks.
//! When `bridge.pyro._pagermaid_dialogs.pending` is true, forward each new
//! message once to its awaitable `observe(message)`. The optional event field
//! `_pagermaid_match = (matched_prefix, matched_command)` carries live router aliases.
pub use pagermaid_legacy_services::WebChange;
use pyo3::prelude::*;
use std::path::Path;

mod conversation;
mod dialect;
mod imports;
mod message;
mod registration;
mod sdk_methods;
mod sdk_types;
mod services;
mod startup;

pub fn install(py: Python<'_>, root: &Path, bridge: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    imports::load(py, root, bridge)
}

#[cfg(test)]
mod tests;
