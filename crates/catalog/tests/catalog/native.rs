use super::{row, Fixture};
use anyhow::Result;
use pagermaid_catalog::{Catalog, CatalogSource};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

const NAME: &str = "news-clock";
const VERSION: &str = "1.2.3-beta.1+ci.4";
const MANIFEST: &[u8] =
    b"id = 'news-clock'\nversion = '1.2.3-beta.1+ci.4'\napi_version = '1.0.0'\n";
const WASM: &[u8] = b"\0asm\x0d\0\x01\0";

fn native(manifest: &[u8], wasm: &[u8]) -> Value {
    json!({
        "name": NAME, "version": VERSION, "des-short": "clock",
        "manifest_sha256": format!("{:x}", Sha256::digest(manifest)),
        "wasm_sha256": format!("{:X}", Sha256::digest(wasm)),
    })
}

fn catalog(root: &Path, server: &Fixture, native: Value, remotes: Value) -> Result<Catalog> {
    // Both historical feeds also point to the loopback fixture.
    let config = json!({
        "plugin_sources": {
            "pyro": format!("{}/pyro", server.base),
            "modify": format!("{}/modify", server.base),
            "native": native
        },
        "plugin_catalog_remotes": remotes,
    });
    fs::write(root.join("config.yml"), serde_json::to_vec(&config)?)?;
    Catalog::new(root)
}

#[tokio::test]
async fn configured_sources_read_their_supported_rows_and_only_the_fixed_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = Fixture::new().await;
    let primary = format!("{}/mixed", server.base);
    let secondary = format!("{}/more/", server.base);
    let manager = catalog(
        root.path(),
        &server,
        json!(primary),
        json!([
            [primary, "modify"],
            [format!("{primary}///"), "native"],
            [secondary, "native"]
        ]),
    )?;
    let mut entry = native(MANIFEST, WASM);
    entry["des"] = json!("nightly clock");
    entry["manifest"] = json!("../../unexpected.toml");
    entry["wasm"] = json!(format!("{}/unexpected.wasm", server.base));
    entry["remote_source"] = json!(secondary);
    server.feed("mixed", vec![row("old", "2.0"), entry]);
    server.feed("more", vec![native(MANIFEST, WASM)]);
    server.feed("pyro", vec![row("primary", 1)]);
    server.feed("modify", vec![]);
    server.put("/mixed/news-clock/plugin.toml", 200, MANIFEST);
    server.put("/mixed/news-clock/plugin.wasm", 200, WASM);
    assert_eq!(
        manager.native_sources(),
        [format!("{primary}/"), secondary.clone()]
    );
    let listing = manager.native_list().await?;
    assert_eq!(listing.len(), 2);
    assert_eq!(listing[0].name, NAME);
    assert_eq!(listing[0].version, VERSION);
    assert_eq!(listing[0].description, "nightly clock");
    assert_eq!(listing[0].source, format!("{primary}/"));
    assert_eq!(listing[1].source, secondary);
    assert_eq!(listing[1].description, "clock");
    assert_eq!(
        manager.native_download(&listing[0]).await?,
        (MANIFEST.to_vec(), WASM.to_vec())
    );
    assert_eq!(
        *server.requests.lock().unwrap(),
        [
            "/mixed/list.json",
            "/more/list.json",
            "/mixed/news-clock/plugin.toml",
            "/mixed/news-clock/plugin.wasm",
        ]
    );

    assert_eq!(
        manager
            .sources()
            .iter()
            .map(CatalogSource::url)
            .collect::<Vec<_>>(),
        [
            format!("{}/pyro/", server.base),
            format!("{}/modify/", server.base),
            format!("{primary}/"),
        ]
    );
    let old = manager.list().await?;
    assert_eq!(
        old.iter().map(|p| &*p.name).collect::<Vec<_>>(),
        ["primary", "old"]
    );
    assert_eq!(server.count("/more/list.json"), 1);
    let mixed = manager.probe_source(&primary).await?;
    assert!(mixed.historical);
    assert_eq!(mixed.native, listing[..1]);
    assert!(!manager.probe_source(&secondary).await?.historical);
    server.feed("more", vec![row("historical-only", 2)]);
    assert!(manager.native_list().await.is_err());
    server.put("/more/list.json", 503, b"offline");
    assert!(manager.native_list().await.is_err());
    Ok(())
}

#[tokio::test]
async fn probing_one_candidate_neither_approves_it_nor_treats_a_python_index_as_native(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = Fixture::new().await;
    let manager = server.manager(root.path());
    let url = format!("{}/candidate", server.base);
    server.feed("candidate", vec![native(MANIFEST, WASM)]);
    assert!(manager.native_sources().is_empty());
    assert!(manager.native_list().await?.is_empty());
    let remote = manager.probe_native_source(&url).await?.remove(0);
    assert!(manager.native_download(&remote).await.is_err());
    assert!(manager.native_sources().is_empty());
    server.feed("candidate", vec![row("python", 1)]);
    assert!(manager.probe_native_source(&url).await?.is_empty());
    server.feed("candidate", vec![]);
    assert!(manager.probe_native_source(&url).await.is_err());
    server.feed("candidate", vec![json!({"name": "broken"})]);
    assert!(manager.probe_native_source(&url).await.is_err());
    server.put("/candidate/list.json", 200, b"{}");
    assert!(manager.probe_native_source(&url).await.is_err());
    for bad in [
        "http://example.invalid",
        "https://user:pass@example.invalid",
        "file:///tmp",
        "https://example.invalid/?other",
    ] {
        assert!(manager.probe_native_source(bad).await.is_err());
    }
    assert_eq!(
        *server.requests.lock().unwrap(),
        ["/candidate/list.json"; 5]
    );

    let manager = catalog(
        root.path(),
        &server,
        json!(format!("{}/approved", server.base)),
        json!([]),
    )?;
    let mut forged = remote.clone();
    forged.source = manager.native_sources().remove(0);
    assert!(manager.native_download(&forged).await.is_err());
    let manager = catalog(root.path(), &server, json!(&url), json!([]))?;
    for changed in ["../private", "other"] {
        let mut forged = remote.clone();
        forged.name = changed.into();
        assert!(manager.native_download(&forged).await.is_err());
    }
    let mut forged = remote;
    forged.version = "9.0.0".into();
    assert!(manager.native_download(&forged).await.is_err());
    assert_eq!(server.requests.lock().unwrap().len(), 5);
    Ok(())
}

#[tokio::test]
async fn corrupt_native_entries_fail_the_probe_without_fetching_any_artifact() -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = Fixture::new().await;
    let manager = server.manager(root.path());
    let url = format!("{}/candidate", server.base);
    let valid = native(MANIFEST, WASM);
    for (key, value) in [
        ("name", json!("../private")),
        ("name", json!("con")),
        ("name", json!("upperCase")),
        ("version", json!(1)),
        ("version", json!("1.2")),
        ("manifest_sha256", json!(null)),
        ("wasm_sha256", json!("a".repeat(63))),
        ("wasm_sha256", json!("z".repeat(64))),
    ] {
        let mut bad = valid.clone();
        bad[key] = value;
        server.feed("candidate", vec![row("python", 1), bad]);
        assert!(
            manager.probe_native_source(&url).await.is_err(),
            "accepted invalid {key}"
        );
    }
    let mut partial = valid.clone();
    partial.as_object_mut().unwrap().remove("manifest_sha256");
    server.feed("candidate", vec![partial.clone()]);
    assert!(manager.probe_native_source(&url).await.is_err());
    partial.as_object_mut().unwrap().remove("wasm_sha256");
    server.feed("candidate", vec![partial]);
    assert!(manager.probe_native_source(&url).await.is_err());
    server.feed("candidate", vec![valid.clone(), valid]);
    assert!(manager.probe_native_source(&url).await.is_err());
    assert!(server
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|p| p == "/candidate/list.json"));
    Ok(())
}

#[tokio::test]
async fn artifact_checks_bind_both_digests_manifest_identity_and_response_limits() -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = Fixture::new().await;
    let url = format!("{}/repo/", server.base);
    let manager = catalog(root.path(), &server, json!(url), json!([]))?;
    let manifest_path = "/repo/news-clock/plugin.toml";
    let wasm_path = "/repo/news-clock/plugin.wasm";
    server.feed("repo", vec![native(MANIFEST, WASM)]);
    let remote = manager.native_list().await?.remove(0);
    server.put(manifest_path, 200, b"changed");
    assert!(manager
        .native_download(&remote)
        .await
        .unwrap_err()
        .to_string()
        .contains("plugin.toml SHA-256"));
    for bad in [
        b"id = 'another'\nversion = '1.2.3-beta.1+ci.4'" as &[u8],
        b"id = 'news-clock'\nversion = '2.0.0'",
        b"not TOML",
    ] {
        server.feed("repo", vec![native(bad, WASM)]);
        server.put(manifest_path, 200, bad);
        let misidentified = manager.native_list().await?.remove(0);
        assert!(manager.native_download(&misidentified).await.is_err());
    }
    assert_eq!(server.count(wasm_path), 0);
    server.put(manifest_path, 200, MANIFEST);
    server.put(wasm_path, 200, b"\0asmchanged");
    assert!(manager
        .native_download(&remote)
        .await
        .unwrap_err()
        .to_string()
        .contains("plugin.wasm SHA-256"));
    for (path, limit) in [(wasm_path, 8 * 1024 * 1024), (manifest_path, 32 * 1024)] {
        server.content_length(path, Some(limit + 1));
        let error = manager.native_download(&remote).await.unwrap_err();
        assert!(format!("{error:#}").contains("byte limit"), "{error:#}");
    }
    // A server can omit Content-Length and stream the oversized body.
    server.put(manifest_path, 200, &vec![b'x'; 32 * 1024 + 1]);
    server.content_length(manifest_path, None);
    let error = manager.native_download(&remote).await.unwrap_err();
    assert!(format!("{error:#}").contains("byte limit"), "{error:#}");
    server.content_length("/repo/list.json", Some(8 * 1024 * 1024 + 1));
    let error = manager.native_list().await.unwrap_err();
    assert!(format!("{error:#}").contains("byte limit"), "{error:#}");
    Ok(())
}

#[tokio::test]
async fn invalid_native_settings_are_isolated_from_historical_catalogs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = Fixture::new().await;
    server.feed("pyro", vec![row("python", 1)]);
    server.feed("modify", vec![]);
    for (primary, remotes) in [
        (json!("http://example.invalid"), json!([])),
        (json!([]), json!([[42, "native"]])),
    ] {
        let manager = catalog(root.path(), &server, primary, remotes)?;
        assert!(manager.native_sources().is_empty());
        assert!(manager.native_list().await.is_err());
        assert_eq!(manager.list().await?[0].name, "python");
    }
    assert_eq!(server.count("/pyro/list.json"), 2);
    assert_eq!(server.count("/modify/list.json"), 2);
    Ok(())
}

#[tokio::test]
async fn native_redirects_stop_before_contacting_the_target_and_historical_redirects_still_work(
) -> Result<()> {
    let root = tempfile::tempdir()?;
    let server = Fixture::new().await;
    let target = Fixture::new().await;
    let manager = catalog(
        root.path(),
        &server,
        json!(format!("{}/repo", server.base)),
        json!([]),
    )?;
    let redirect_to = format!("{}/elsewhere/list.json", target.base);
    target.feed("elsewhere", vec![row("python", 1)]);
    server.redirect("/repo/list.json", redirect_to.clone());
    assert!(manager.native_list().await.is_err());
    server.feed("repo", vec![native(MANIFEST, WASM)]);
    let remote = manager.native_list().await?.remove(0);
    server.redirect("/repo/news-clock/plugin.toml", redirect_to.clone());
    assert!(manager.native_download(&remote).await.is_err());
    server.put("/repo/news-clock/plugin.toml", 200, MANIFEST);
    server.redirect("/repo/news-clock/plugin.wasm", redirect_to.clone());
    assert!(manager.native_download(&remote).await.is_err());
    assert!(target.requests.lock().unwrap().is_empty());
    server.redirect("/repo/list.json", redirect_to.clone());
    server.redirect("/pyro/list.json", redirect_to);
    server.feed("modify", vec![]);
    let (native, legacy) = tokio::join!(manager.native_list(), manager.list());
    assert!(native.is_err());
    assert_eq!(legacy?[0].name, "python");
    assert_eq!(target.count("/elsewhere/list.json"), 1);
    Ok(())
}
