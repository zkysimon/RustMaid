use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use flate2::read::GzDecoder;
use serde::Deserialize;
use serde_json::{json, Value};

pub const PYRO_CATALOG: &[u8] = include_bytes!("../../../tests/unified/catalog/pyro-v1.5.14.json");
pub const MODIFY_CATALOG: &[u8] =
    include_bytes!("../../../tests/unified/catalog/modify-v1.5.14.json");

pub type Rows = BTreeMap<String, Value>;
pub type Groups = BTreeMap<String, Rows>;
pub type References = BTreeMap<String, Reference>;

#[derive(Deserialize)]
struct Catalog {
    upstream_commit: String,
    sdk_version: String,
    restored: Vec<String>,
    reference_signatures: Rows,
    exports: Rows,
}

#[derive(Deserialize)]
struct Inventory {
    modules: Rows,
    symbols: Rows,
}

#[derive(Deserialize)]
struct Surface {
    commit: String,
    python: String,
    platform: String,
    sdk_version: String,
    declared: Inventory,
    sdk: Inventory,
}

pub struct Reference {
    pub metadata: Value,
    pub groups: Groups,
}

impl Reference {
    /// Pass only lookup paths to the fixtures. The Rust process retains the oracle.
    pub fn plan(&self) -> BTreeMap<&str, Vec<&str>> {
        self.groups
            .iter()
            .map(|(name, rows)| (name.as_str(), rows.keys().map(String::as_str).collect()))
            .collect()
    }
}

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn check_module(module: &str, roots: &[&str]) -> Result<()> {
    ensure!(
        roots.contains(&module.split('.').next().unwrap_or_default())
            && module
                .split('.')
                .all(|name| identifier(name) && name != "__main__"),
        "unexpected reference module {module:?}"
    );
    Ok(())
}

fn add_inventory(
    groups: &mut Groups,
    name: &str,
    inventory: Inventory,
    roots: &[&str],
) -> Result<()> {
    for (module, error) in &inventory.modules {
        check_module(module, roots)?;
        // A null reference means import success. It does not identify the implementation module.
        ensure!(
            error.is_null(),
            "unmeasured reference module {module}: {error}"
        );
    }
    for (key, shape) in &inventory.symbols {
        let (module, member) = key.split_once(':').context("expected module:member")?;
        ensure!(
            inventory.modules.contains_key(module)
                && member.split('.').all(identifier)
                && shape["kind"].is_string(),
            "invalid reference symbol {key}"
        );
    }
    groups.insert(format!("{name}_modules"), inventory.modules);
    groups.insert(format!("{name}_symbols"), inventory.symbols);
    Ok(())
}

pub fn load() -> Result<References> {
    let compressed = include_bytes!("../../../tests/unified/surface_v1514.json.gz");
    let mut surfaces: BTreeMap<String, Surface> =
        serde_json::from_reader(GzDecoder::new(compressed.as_slice()))
            .context("decode checked-in surface_v1514.json.gz")?;
    let mut references = References::new();
    for (dialect, sdk, bytes, counts) in [
        ("pyro", "pyrogram", PYRO_CATALOG, [156, 88, 525, 3, 1110]),
        ("modify", "telethon", MODIFY_CATALOG, [155, 83, 427, 4, 232]),
    ] {
        let catalog: Catalog =
            serde_json::from_slice(bytes).context("decode checked-in catalog")?;
        let surface = surfaces
            .remove(dialect)
            .with_context(|| format!("missing {dialect} surface"))?;
        ensure!(
            catalog.upstream_commit == surface.commit && catalog.sdk_version == surface.sdk_version,
            "{dialect} catalog and surface provenance disagree"
        );
        ensure!(
            [
                catalog.exports.len(),
                surface.declared.modules.len(),
                surface.declared.symbols.len(),
                surface.sdk.modules.len(),
                surface.sdk.symbols.len()
            ] == counts,
            "incomplete {dialect} v1.5.14 reference"
        );
        let mut identities = Rows::new();
        for (key, expected) in &catalog.exports {
            let (module, attr) = key
                .split_once(':')
                .context("expected catalog module:attribute")?;
            check_module(module, &["pagermaid", "pyromod", sdk, "httpx", "httpx2"])?;
            ensure!(
                (attr.is_empty() || identifier(attr)) && expected.is_object(),
                "invalid catalog target {key}"
            );
            if module.split('.').next() == Some(sdk) {
                identities.insert(key.clone(), json!(true));
            }
        }
        let roles = json!({
            "assigned_dialect": dialect,
            "sdk_version": catalog.sdk_version,
            "native_bot_and_root_alias": true,
            "version_flags": [dialect == "pyro", dialect == "modify"],
            "permission_names": ["modules.sample", "system.sample", "plugins.sample", "plugins_root.sample"],
            "peer_sqlite_read_after_write": dialect,
            "shared_scheduler": true,
            "shared_http_client": true,
            "shared_read_context": true,
            "scoped_pagermaid_modules": true,
            "worker_registrations": [{"dialect": dialect, "command": format!("compat_probe_{dialect}"), "kind": "message"}]
        });
        let metadata = json!({
            "framework_commit":surface.commit, "python":surface.python, "platform":surface.platform,
            "sdk":sdk, "sdk_version":surface.sdk_version,
            "catalog_restored_targets":catalog.restored,
            "catalog_callables_without_recorded_signature":catalog.exports.iter()
                .filter(|(_, shape)| shape.get("async").is_some() && shape.get("signature").is_none())
                .map(|(key, _)| key).collect::<Vec<_>>()
        });
        let mut groups = Groups::from([
            ("catalog".into(), catalog.exports),
            ("native_identities".into(), identities),
            ("decorator_signatures".into(), catalog.reference_signatures),
            ("roles".into(), serde_json::from_value(roles)?),
        ]);
        add_inventory(
            &mut groups,
            "declared",
            surface.declared,
            &["pagermaid", "pyromod"],
        )?;
        add_inventory(&mut groups, "sdk", surface.sdk, &["pagermaid", sdk])?;
        references.insert(dialect.to_owned(), Reference { metadata, groups });
    }
    ensure!(surfaces.is_empty(), "unexpected extra dialect in reference");
    Ok(references)
}
