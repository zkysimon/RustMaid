//! Package commands for an exclusively locked, stopped instance.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use pagermaid_catalog::Catalog;
use serde_json::{json, Value};

use super::{apt::available, Runtime};
use crate::{
    catalog_admin,
    cli::{AptCommand, SourceCommand},
    instance::Instance,
    local_apt, native_apt,
    package_exchange::{self, ArchiveOffer},
    packages::{self, Family},
    replay::Replay,
};

pub(super) async fn execute(
    instance: Instance,
    worker: Option<&Path>,
    operation: AptCommand,
) -> Result<()> {
    let root = &instance.root;
    let operation = match operation {
        AptCommand::Status { json } => return status(instance, worker, json).await,
        AptCommand::Reload => return reload(instance, worker).await,
        AptCommand::Setting {
            plugin,
            key,
            value,
            unset,
        } => {
            let root = root.to_owned();
            let result = tokio::task::spawn_blocking(move || {
                crate::plugin_settings::execute(&root, &plugin, &key, value.as_deref(), unset)
            })
            .await??;
            println!("{result}");
            return Ok(());
        }
        operation => operation,
    };
    let catalog = catalog_admin::open(root).await?;
    match operation {
        AptCommand::Install { targets } => install(root, &catalog, targets).await,
        AptCommand::Fetch { name } => change_named(root, &catalog, &[name], false).await,
        AptCommand::Update { names } => {
            let names = if names.is_empty() {
                available::update_candidates(root, &catalog).await?
            } else {
                names
            };
            change_named(root, &catalog, &names, true).await
        }
        AptCommand::List => list(root, &catalog, None).await,
        AptCommand::Search { query } => list(root, &catalog, Some(&query)).await,
        AptCommand::Show { name } => show(root, &catalog, &name).await,
        AptCommand::Export => export(root, &catalog).await,
        AptCommand::Upload { name } => upload(root, &catalog, &name).await,
        AptCommand::Enable { name } => change_local(root, &catalog, &name, Some(true)).await,
        AptCommand::Disable { name } => change_local(root, &catalog, &name, Some(false)).await,
        AptCommand::Remove { name } => change_local(root, &catalog, &name, None).await,
        AptCommand::Source { operation } => {
            sources(root, &catalog, operation.unwrap_or(SourceCommand::List)).await
        }
        AptCommand::Setting { .. } | AptCommand::Status { .. } | AptCommand::Reload => {
            unreachable!()
        }
    }
}

async fn reload(instance: Instance, worker: Option<&Path>) -> Result<()> {
    let runtime = Runtime::open(instance, worker, Arc::new(Replay::new(None)?))?;
    let loaded = runtime.reload().await;
    let count = runtime.registered().await.len();
    loaded.and(runtime.close_plugins().await)?;
    println!("Validated {count} registrations.");
    Ok(())
}

async fn status(instance: Instance, worker: Option<&Path>, as_json: bool) -> Result<()> {
    let runtime = Runtime::open(instance, worker, Arc::new(Replay::new(None)?))?;
    runtime.start_plugins().await?;
    let issues = runtime.issues().await;
    let rows = runtime.plugin_index().await?;
    if as_json {
        let report = json!({
            "plugins": rows,
            "registrations": runtime.registered().await,
            "load_errors": issues,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if rows.is_empty() {
        println!("No packages installed.");
    } else {
        println!("NAME\tSTATE");
        for row in rows {
            let name = row["name"].as_str().context("missing package name")?;
            let state = row["state"].as_str().context("missing package state")?;
            if let Some(error) = row["error"].as_str() {
                println!("{name}\t{state}\t{error}");
            } else {
                println!("{name}\t{state}");
            }
        }
    }
    runtime.close_plugins().await?;
    ensure!(
        issues.is_empty(),
        "one or more installed plugins failed to load"
    );
    Ok(())
}

fn is_local_path(target: &Path) -> bool {
    let Some(name) = target.to_str() else {
        return true;
    };
    if matches!(
        name.split_once(':'),
        Some(("pm" | "pyro" | "modify" | "legacy", _))
    ) {
        return false;
    }
    // Explicit paths always stay local. A bare missing filename can still be a
    // catalog name (historical indexes allow names containing dots).
    target.file_name() != Some(target.as_os_str())
        || (target.is_file()
            && (name.ends_with(".py")
                || name.ends_with(".py.disabled")
                || name.ends_with(".tar.gz")))
        || target.join("plugin.toml").is_file()
        || target.join("__init__.py").is_file()
}

async fn install(root: &Path, catalog: &Catalog, targets: Vec<PathBuf>) -> Result<()> {
    if let [source] = targets.as_slice() {
        if is_local_path(source) {
            ensure!(
                source.try_exists()?,
                "package path {} does not exist",
                source.display()
            );
            let (name, changed) = install_local(root, catalog, source).await?;
            print_change(&name, changed, false);
            return Ok(());
        }
    } else {
        ensure!(
            targets.iter().all(|p| p.file_name() == Some(p.as_os_str())),
            "apt install takes one local path or one or more package names"
        );
    }
    let names = targets
        .into_iter()
        .map(|p| {
            p.into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("expected a UTF-8 package name"))
        })
        .collect::<Result<Vec<_>>>()?;
    change_named(root, catalog, &names, false).await
}

async fn install_local(root: &Path, catalog: &Catalog, source: &Path) -> Result<(String, bool)> {
    let path = std::path::absolute(source)?;
    let is_directory = path.is_dir();
    let filename = path.file_name().and_then(|name| name.to_str());
    // An explicitly supplied file can approve a new local distribution. A name
    // already installed from HTTP must retain its original catalog provenance.
    if let Some(actual) = filename.filter(|_| !is_directory) {
        let wire = actual.strip_suffix(".disabled").unwrap_or(actual);
        if let Some(name) = wire.strip_suffix(".py") {
            if pagermaid_catalog::local_versions(root)?.contains_key(name) {
                ensure!(
                    !local_apt::managed_names(root)?.contains(name),
                    "conflicting package installation records"
                );
                let (actual, wire) = (actual.to_owned(), wire.to_owned());
                let bytes =
                    tokio::task::spawn_blocking(move || read_document(&path, &actual)).await??;
                let applied =
                    package_exchange::install_catalog_document(root, catalog, &wire, &bytes)
                        .await?;
                let changed = applied.changed();
                return Ok((applied.accept().name, changed));
            }
        }
    }
    let archive = !is_directory && filename.is_some_and(|name| name.ends_with(".tar.gz"));
    let local_root = root.to_owned();
    let offer = tokio::task::spawn_blocking(move || -> Result<_> {
        if archive {
            return package_exchange::explicit_archive(&path);
        }
        if is_directory && path.join("plugin.toml").is_file() {
            return Ok(ArchiveOffer::Native(native_apt::Offer::from_path(&path)?));
        }
        if !is_directory && path.extension().is_some_and(|extension| extension == "py") {
            let name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .context("invalid package filename")?;
            if local_apt::managed_names(&local_root)?.contains(name) {
                let filename = format!("{name}.py");
                let bytes = read_document(&path, &filename)?;
                let approved =
                    package_exchange::match_local_document(&local_root, &filename, &bytes)?
                        .context("the installed package source is unavailable")?;
                return Ok(ArchiveOffer::Python(approved));
            }
        }
        Ok(ArchiveOffer::Python(local_apt::Offer::from_path(&path)?))
    })
    .await??;
    match offer {
        ArchiveOffer::Native(offer) => {
            let change = native_apt::stage(root, catalog, &offer, false).await?;
            let changed = change.changed();
            change.accept();
            Ok((offer.name, changed))
        }
        ArchiveOffer::Python(offer) => {
            let root = root.to_owned();
            tokio::task::spawn_blocking(move || {
                let change = local_apt::stage(&root, &offer, false)?;
                let changed = change.changed();
                change.accept();
                Ok((offer.name, changed))
            })
            .await?
        }
    }
}

fn read_document(path: &Path, filename: &str) -> Result<Vec<u8>> {
    let directory = packages::open_directory(path.parent().context("missing package parent")?)?;
    packages::read_file(&directory, filename, package_exchange::LIMIT)
}

async fn upload(root: &Path, catalog: &Catalog, name: &str) -> Result<()> {
    let document = package_exchange::export(root, catalog, name).await?;
    let path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let path = PathBuf::from(&document.filename);
        ensure!(
            path.file_name() == Some(path.as_os_str()),
            "invalid package filename"
        );
        let mut staged = tempfile::NamedTempFile::new_in(".")?;
        staged.write_all(&document.bytes)?;
        staged.as_file().sync_all()?;
        staged.persist_noclobber(&path).with_context(|| {
            format!(
                "create {} without overwriting existing files",
                path.display()
            )
        })?;
        Ok(path)
    })
    .await??;
    println!("Wrote {}", path.display());
    Ok(())
}

async fn sources(root: &Path, catalog: &Catalog, operation: SourceCommand) -> Result<()> {
    match operation {
        SourceCommand::List => println!(
            "{}",
            serde_json::to_string_pretty(&available::source_urls(catalog))?
        ),
        SourceCommand::Add { url, kind } => {
            ensure!(
                available::add_source(root, catalog, &url, kind.as_deref()).await?,
                "source {url} is already configured"
            );
            println!("Added {url}");
        }
        SourceCommand::Del { url } => {
            ensure!(
                available::remove_source(root, catalog, &url).await?,
                "source {url} is not a custom source"
            );
            println!("Removed {url}");
        }
    }
    Ok(())
}

async fn change_local(
    root: &Path,
    catalog: &Catalog,
    selector: &str,
    enabled: Option<bool>,
) -> Result<()> {
    let directory = root.join("plugins");
    let requested = selector.split_once(':');
    let lookup = match requested {
        Some(("pyro" | "modify", name)) => format!("legacy:{name}"),
        Some(("native", name)) => format!("pm:{name}"),
        _ => selector.to_owned(),
    };
    let package = packages::find(&directory, &lookup)?;
    let managed =
        package.family == Family::Legacy && local_apt::managed_names(root)?.contains(&package.name);
    let historical = package.family == Family::Legacy && package.path.is_file() && !managed;
    ensure!(
        historical || !matches!(requested, Some(("pyro" | "modify", _))),
        "package {selector:?} does not belong to that source"
    );
    if historical {
        let name = selector.strip_prefix("legacy:").unwrap_or(selector);
        let change = match enabled {
            Some(enabled) => catalog.set_enabled_reversible(name, enabled).await?,
            None => catalog.remove_local_reversible(name).await?,
        };
        change.accept();
    } else if let Some(enabled) = enabled {
        packages::set_enabled(&directory, &lookup, enabled)?;
    } else if managed {
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let change = local_apt::stage_remove(&root, &package.name)?
                .context("package source changed before removal")?;
            change.accept();
            Ok(())
        })
        .await??;
    } else {
        packages::Removal::stage(&directory, &lookup)?.commit()?;
    }
    Ok(())
}

fn details(offer: &available::Offer, catalog: &Catalog) -> Value {
    json!({
        "name": offer.name(),
        "version": offer.version(),
        "description": offer.description(),
        "source": offer.source(catalog),
    })
}

async fn list(root: &Path, catalog: &Catalog, query: Option<&str>) -> Result<()> {
    let offers = available::list(root, catalog, query).await?;
    let rows: Vec<_> = offers.iter().map(|offer| details(offer, catalog)).collect();
    println!("{}", serde_json::to_string_pretty(&rows)?);
    Ok(())
}

async fn show(root: &Path, catalog: &Catalog, name: &str) -> Result<()> {
    let offer = available::lookup(root, catalog, name)
        .await?
        .with_context(|| format!("package {name:?} is unavailable"))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&details(&offer, catalog))?
    );
    Ok(())
}

async fn change_named(
    root: &Path,
    catalog: &Catalog,
    names: &[String],
    update: bool,
) -> Result<()> {
    if !update {
        for name in names {
            pagermaid_catalog::check_install_selector(name)?;
        }
    }
    let mut changes = catalog_admin::Changes::default();
    let mut results = Vec::new();
    for name in names {
        let changed = available::stage(root, catalog, name, update, &mut changes)
            .await
            .with_context(|| {
                format!(
                    "{} package {name:?}",
                    if update { "update" } else { "install" }
                )
            })?;
        results.push((available::bare_name(name), changed));
    }
    // The instance lock excludes a live generation. Keep the whole batch reversible until
    // every named package has been verified and staged, including its catalog metadata.
    changes.activate(|| async { Ok(()) }).await?;
    if results.is_empty() {
        println!("No packages to update.");
    }
    for (name, changed) in results {
        print_change(name, changed, update);
    }
    Ok(())
}

fn print_change(name: &str, changed: bool, update: bool) {
    match (update, changed) {
        (_, false) => println!("{name} is already current."),
        (false, true) => println!("Installed {name}"),
        (true, true) => println!("Updated {name}"),
    }
}

fn command_argument(name: &str) -> String {
    if name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return name.to_owned();
    }
    #[cfg(windows)]
    let escaped = {
        // PowerShell also treats typographic single quotes as quoting characters.
        let mut escaped = String::new();
        for c in name.chars() {
            if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
                escaped.push(c);
            }
            escaped.push(c);
        }
        escaped
    };
    #[cfg(not(windows))]
    let escaped = name.replace('\'', "'\\''");
    format!("'{escaped}'")
}

async fn export(root: &Path, catalog: &Catalog) -> Result<()> {
    let names = available::installed_names(root, catalog).await?;
    if names.is_empty() {
        println!("No catalog packages to export.");
    } else {
        let flags = if names.iter().any(|n| n.starts_with('-')) {
            " --"
        } else {
            ""
        };
        let names: Vec<_> = names.iter().map(|n| command_argument(n)).collect();
        println!("rustmaid apt install{flags} {}", names.join(" "));
    }
    Ok(())
}
