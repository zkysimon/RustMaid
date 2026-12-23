use super::*;
use pagermaid_catalog::{LocalPlugin, RemotePlugin};
use pyo3::types::PyTuple;

fn split(name: &str) -> Option<(Option<&str>, &str)> {
    let (dialect, bare) = match name.split_once(':') {
        Some((kind @ ("modify" | "pyro"), bare)) => (Some(kind), bare),
        Some(_) => return None,
        None => (None, name),
    };
    models::valid_name(bare).then_some((dialect, bare))
}

fn path(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    extension: &str,
) -> PyResult<PathBuf> {
    let name = this.getattr("name")?.extract::<String>()?;
    if !models::valid_name(&name) {
        return Err(PyValueError::new_err("invalid plugin filename"));
    }
    Ok(instance(module)?
        .root
        .join("plugins")
        .join(format!("{name}{extension}")))
}
#[pyfunction(pass_module)]
fn normal_path(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<PathBuf> {
    path(module, this, ".py")
}
#[pyfunction(pass_module)]
fn disabled_path(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<PathBuf> {
    path(module, this, ".py.disabled")
}
#[pyfunction(pass_module)]
fn load_status(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<bool> {
    module
        .getattr("_loaded")?
        .getattr("plugin_list")?
        .contains(this.getattr("name")?)
}

fn toggle(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    selector: String,
    enabled: bool,
) -> PyResult<bool> {
    let name = this.getattr("name")?.extract::<String>()?;
    if versions::enabled(module, &name)? == enabled
        || !versions::file_exists(module, &name, if enabled { ".py.disabled" } else { ".py" })?
    {
        return Ok(false);
    }
    let expected_source = this
        .getattr("remote_source")
        .ok()
        .map(|v| v.extract::<String>())
        .transpose()?;
    let selector = if expected_source.is_some() {
        qualified_name(this)?
    } else {
        selector
    };
    let local = instance(module)?.local()?;
    let found = run(module.py(), async move {
        if let Some(url) = expected_source {
            if !local.discover().await?.iter().any(|p| {
                p.name == name && p.origin.as_ref().and_then(|o| o.url.as_deref()) == Some(&url)
            }) {
                return Ok(None);
            }
        }
        Ok(Some(local.set_enabled(&selector, enabled).await?))
    })?;
    let Some(found) = found else {
        return Ok(false);
    };
    this.setattr("status", found.status)?;
    Ok(true)
}

#[pyfunction(pass_module)]
fn enable(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<bool> {
    toggle(module, this, this.getattr("name")?.extract()?, true)
}
#[pyfunction(pass_module)]
fn disable(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<bool> {
    toggle(module, this, this.getattr("name")?.extract()?, false)
}
#[pyfunction(pass_module)]
fn remove(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<()> {
    let name = this
        .getattr("qualified_name")
        .or_else(|_| this.getattr("name"))?
        .extract::<String>()?;
    let expected_source = this
        .getattr("remote_source")
        .ok()
        .map(|v| v.extract::<String>())
        .transpose()?;
    if remove_current(module, &name, expected_source)? {
        load_local_plugins(module, &module.getattr("plugin_manager")?)?;
    }
    Ok(())
}

fn remove_current(
    module: &Bound<'_, PyModule>,
    name: &str,
    source: Option<String>,
) -> PyResult<bool> {
    let Some((dialect, bare)) = split(name) else {
        return Ok(false);
    };
    let catalog = if source.is_some() {
        remote_catalog(module, &module.getattr("plugin_manager")?)?
    } else {
        instance(module)?.local()?
    };
    let name = name.to_owned();
    let bare = bare.to_owned();
    let kind = dialect.map(str::to_owned);
    run(module.py(), async move {
        let plugins = catalog.discover().await?;
        if !plugins.iter().any(|p| {
            p.name == bare
                && kind.as_deref().is_none_or(|d| local_dialect(p) == Some(d))
                && source
                    .as_deref()
                    .is_none_or(|url| p.origin.as_ref().and_then(|o| o.url.as_deref()) == Some(url))
        }) {
            return Ok(false);
        }
        if source.is_some() {
            catalog.remove_reversible(&name).await?.accept();
        } else {
            catalog.remove(&name).await?;
        }
        Ok(true)
    })
}
fn local_dialect(plugin: &LocalPlugin) -> Option<&str> {
    plugin
        .origin
        .as_ref()
        .filter(|o| o.url.is_some())
        .map(|o| o.dialect.as_str())
        .or(plugin.dialect.map(|d| d.as_str()))
        .or_else(|| plugin.origin.as_ref().map(|o| o.dialect.as_str()))
}

fn local_model<'py>(
    module: &Bound<'py, PyModule>,
    plugin: LocalPlugin,
) -> PyResult<Bound<'py, PyAny>> {
    let kw = PyDict::new(module.py());
    kw.set_item("name", &plugin.name)?;
    kw.set_item("version", plugin.version)?;
    kw.set_item("status", plugin.status)?;
    kw.set_item("installed", plugin.installed)?;
    let model = module.getattr("LocalPlugin")?.call((), Some(&kw))?;
    model.setattr("_dialect", local_dialect(&plugin))?;
    model.setattr("_source", plugin.origin.and_then(|o| o.url))?;
    Ok(model)
}

#[pyfunction]
fn initialize(this: &Bound<'_, PyAny>, remote_manager: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = this.py();
    this.setattr("remote_manager", remote_manager)?;
    for attr in ["version_map", "remote_version_map", "_loaded_versions"] {
        this.setattr(attr, PyDict::new(py))?;
    }
    for attr in ["plugins", "remote_plugins"] {
        this.setattr(attr, PyList::empty(py))?;
    }
    this.setattr(
        "unavailable_sources",
        py.import("builtins")?.call_method0("set")?,
    )
}

#[pyfunction(pass_module)]
fn load_local_plugins<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let catalog = instance(module)?.local()?;
    let rows = run(module.py(), async move { catalog.discover().await })?;
    versions::load_local_version_map(module, this)?;
    let list = PyList::empty(module.py());
    for row in rows {
        list.append(local_model(module, row)?)?;
    }
    this.setattr("plugins", &list)?;
    Ok(list)
}

#[pyfunction]
fn get_local_plugin<'py>(
    this: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Some((dialect, bare)) = split(name) else {
        return Ok(None);
    };
    for p in this.getattr("plugins")?.try_iter()? {
        let p = p?;
        if p.getattr("name")?.extract::<String>()? == bare
            && (dialect.is_none()
                || p.getattr("_dialect")?
                    .extract::<Option<String>>()?
                    .as_deref()
                    == dialect)
        {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

#[pyfunction(pass_module)]
fn remove_plugin(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<bool> {
    if remove_current(module, name, None)? {
        load_local_plugins(module, this)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn set_enabled(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
    enabled: bool,
) -> PyResult<bool> {
    let Some(p) = get_local_plugin(this, name)? else {
        return Ok(false);
    };
    toggle(module, &p, name.to_owned(), enabled)
}
#[pyfunction(pass_module)]
fn enable_plugin(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<bool> {
    set_enabled(module, this, name, true)
}
#[pyfunction(pass_module)]
fn disable_plugin(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<bool> {
    set_enabled(module, this, name, false)
}

#[pyfunction(pass_module)]
fn get_plugins_status<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyTuple>> {
    let active = module.getattr("_loaded")?.getattr("plugin_list")?;
    let failed = PyList::empty(module.py());
    let disabled = PyList::empty(module.py());
    for plugin in this.getattr("plugins")?.try_iter()? {
        let p = plugin?;
        if !p.getattr("status")?.is_truthy()? {
            disabled.append(p)?;
        } else if !active.contains(p.getattr("name")?)? {
            failed.append(p)?;
        }
    }
    PyTuple::new(
        module.py(),
        [active, failed.into_any(), disabled.into_any()],
    )
}

#[pyfunction]
fn qualified_name(this: &Bound<'_, PyAny>) -> PyResult<String> {
    Ok(format!(
        "{}:{}",
        this.getattr("dialect")?.extract::<String>()?,
        this.getattr("name")?.extract::<String>()?
    ))
}

fn remote_model<'py>(
    module: &Bound<'py, PyModule>,
    plugin: RemotePlugin,
) -> PyResult<Bound<'py, PyAny>> {
    let kw = PyDict::new(module.py());
    let (_, bare) = split(&plugin.qualified_name)
        .ok_or_else(|| PyValueError::new_err("invalid catalog name"))?;
    kw.set_item("name", bare)?;
    kw.set_item("status", plugin.status)?;
    kw.set_item("installed", plugin.installed)?;
    kw.set_item("version", plugin.version)?;
    kw.set_item("remote_source", &plugin.remote_source)?;
    kw.set_item("section", &plugin.section)?;
    kw.set_item("size", &plugin.size)?;
    kw.set_item("maintainer", &plugin.maintainer)?;
    kw.set_item("supported", plugin.supported)?;
    kw.set_item("des", &plugin.des)?;
    kw.set_item("des_short", &plugin.des_short)?;
    let model = module.getattr("RemotePlugin")?.call((), Some(&kw))?;
    model.setattr("dialect", plugin.dialect.as_str())?;
    model.setattr("catalog_name", plugin.catalog_name)?;
    Ok(model)
}

fn remote_catalog(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<Catalog> {
    let sources = remotes::sources(module, &this.getattr("remote_manager")?)?;
    instance(module)?.catalog(sources)
}
#[pyfunction(pass_module)]
fn catalog_sources(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
) -> PyResult<Vec<(String, String)>> {
    Ok(remotes::sources(module, &this.getattr("remote_manager")?)?
        .into_iter()
        .map(|s| (s.url().to_owned(), s.dialect.as_str().to_owned()))
        .collect())
}
#[pyfunction(pass_module,signature=(this, enable_cache=true))]
fn load_remote_plugins<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
    enable_cache: bool,
) -> PyResult<Bound<'py, PyList>> {
    let py = module.py();
    let sources = remotes::sources(module, &this.getattr("remote_manager")?)?;
    let catalog = instance(module)?.catalog(sources.clone())?;
    let (rows, unavailable, failure) = run(py, async move {
        let fetched = if enable_cache {
            catalog.list().await
        } else {
            catalog.refresh().await
        };
        match fetched {
            Ok(rows) => Ok((rows, catalog.unavailable_sources().await, None)),
            Err(error) => {
                // The historical API isolates failing feeds, even when all fail.
                // A corrupt local inventory is a different error and must surface.
                catalog.discover().await?;
                Ok((vec![], sources, Some(format!("{error:#}"))))
            }
        }
    })?;
    if let Some(error) = failure {
        module.getattr("logs")?.call_method1("warning", (error,))?;
    }
    let unavailable: Vec<_> = unavailable
        .into_iter()
        .map(|s| s.url().to_owned())
        .collect();
    let remote_manager = this.getattr("remote_manager")?;
    for row in remote_manager.call_method0("get_remotes")?.try_iter()? {
        let row = row?;
        let url = row.getattr("url")?.extract::<String>()?;
        let ok = !unavailable.contains(&url);
        if row.getattr("status")?.is_truthy()? != ok {
            remote_manager.call_method1(
                if ok {
                    "enable_remote"
                } else {
                    "disable_remote"
                },
                (url,),
            )?;
        }
    }
    let list = PyList::empty(py);
    let versions = PyDict::new(py);
    for row in rows {
        let plugin = remote_model(module, row)?;
        versions.set_item(plugin.getattr("catalog_name")?, plugin.getattr("version")?)?;
        list.append(plugin)?;
    }
    this.setattr("remote_plugins", &list)?;
    load_local_plugins(module, this)?;
    for p in list.iter() {
        let name = p.getattr("name")?.extract::<String>()?;
        if !versions.contains(&name)? {
            if let Some(selected) = get_remote_plugin(module, this, &name)? {
                versions.set_item(name, selected.getattr("version")?)?;
            }
        }
    }
    this.setattr("remote_version_map", versions)?;
    this.setattr(
        "unavailable_sources",
        py.import("builtins")?.call_method1("set", (unavailable,))?,
    )?;
    Ok(list)
}
#[pyfunction(pass_module)]
fn load_remote_plugins_cache<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    load_remote_plugins(module, this, true)
}
#[pyfunction(pass_module)]
fn load_remote_plugins_no_cache<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    load_remote_plugins(module, this, false)
}

#[pyfunction(pass_module)]
fn get_remote_plugin<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
    name: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Some((qualifier, bare)) = split(name) else {
        return Ok(None);
    };
    let local = get_local_plugin(this, bare)?;
    let origin = local
        .as_ref()
        .map(|p| p.getattr("_source")?.extract::<Option<String>>())
        .transpose()?
        .flatten();
    let preferred = local
        .as_ref()
        .map(|p| p.getattr("_dialect")?.extract::<Option<String>>())
        .transpose()?
        .flatten()
        .or(module
            .getattr("Config")?
            .getattr("PLUGIN_DIALECTS")?
            .call_method1("get", (bare,))?
            .extract()?);
    let mut first = None;
    for p in this.getattr("remote_plugins")?.try_iter()? {
        let p = p?;
        if p.getattr("name")?.extract::<String>()? != bare {
            continue;
        }
        let d = p.getattr("dialect")?.extract::<String>()?;
        if let Some(dialect) = qualifier {
            if d == dialect {
                return Ok(Some(p));
            }
            continue;
        }
        if let Some(url) = &origin {
            if p.getattr("remote_source")?.extract::<String>()? == *url {
                return Ok(Some(p));
            }
            continue;
        }
        if preferred.as_deref() == Some(&d) || p.getattr("installed")?.is_truthy()? {
            return Ok(Some(p));
        }
        if first.is_none() {
            first = Some(p);
        }
    }
    Ok(first)
}

#[pyfunction(pass_module)]
fn installed_dialect(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<String> {
    if let Some(local) = get_local_plugin(this, name)? {
        if let Some(kind) = local.getattr("_dialect")?.extract::<Option<String>>()? {
            return Ok(kind);
        }
    }
    if let Some(p) = get_remote_plugin(module, this, name)? {
        return p.getattr("dialect")?.extract();
    }
    if let Some(d) = module
        .getattr("Config")?
        .getattr("PLUGIN_DIALECTS")?
        .call_method1("get", (name,))?
        .extract::<Option<String>>()?
    {
        return Ok(d);
    }
    Ok(
        remotes::sources(module, &this.getattr("remote_manager")?)?[0]
            .dialect
            .as_str()
            .to_owned(),
    )
}
#[pyfunction(pass_module)]
fn is_installed_source(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    plugin: &Bound<'_, PyAny>,
) -> PyResult<bool> {
    let name = plugin.getattr("name")?.extract::<String>()?;
    if let Some(local) = get_local_plugin(this, &name)? {
        if let Some(url) = local.getattr("_source")?.extract::<Option<String>>()? {
            return Ok(plugin.getattr("remote_source")?.extract::<String>()? == url);
        }
    }
    Ok(get_remote_plugin(module, this, &name)?.is_some_and(|p| p.is(plugin)))
}

#[pyfunction(pass_module)]
fn plugin_need_update(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<bool> {
    let Some(p) = get_remote_plugin(module, this, name)? else {
        return Ok(false);
    };
    let bare = p.getattr("name")?.extract::<String>()?;
    let Some(selected) = get_remote_plugin(module, this, &bare)? else {
        return Ok(false);
    };
    if !selected.is(&p) {
        return Ok(false);
    }
    let local = versions::get_local_version(this, &bare)?.unwrap_or(0.);
    Ok(local != 0.
        && p.getattr("version")?
            .extract::<Option<f64>>()?
            .is_some_and(|v| v > local))
}

fn write_remote(
    module: &Bound<'_, PyModule>,
    manager: &Bound<'_, PyAny>,
    p: &Bound<'_, PyAny>,
    update: bool,
) -> PyResult<bool> {
    let catalog = remote_catalog(module, manager)?;
    let selector = qualified_name(p)?;
    let url = p.getattr("remote_source")?.extract::<String>()?;
    let name = p.getattr("name")?.extract::<String>()?;
    let changed = run(module.py(), async move {
        // A constructed or stale RemotePlugin cannot redirect an install to a
        // different mirror. The canonical install also checks file ownership.
        let current = catalog.list().await?;
        if !current
            .iter()
            .any(|r| r.qualified_name == selector && r.remote_source == url)
        {
            return Ok(false);
        }
        let applied = if update {
            catalog.update_reversible(&selector).await?
        } else {
            // A catalog object can describe an alternate source, but its
            // install method may act only on the same winner as a bare name.
            let Some(entry) = catalog.lookup(&name).await? else {
                return Ok(false);
            };
            if entry.qualified_name != selector || entry.remote_source != url {
                return Ok(false);
            }
            catalog.install_reversible(&name).await?
        };
        if applied
            .plugin
            .origin
            .as_ref()
            .and_then(|o| o.url.as_ref())
            .is_some_and(|actual| actual != &url)
        {
            applied.rollback().await?;
            return Ok(false);
        }
        let changed = applied.changed();
        applied.accept();
        Ok(!update || changed)
    })?;
    if changed {
        load_local_plugins(module, manager)?;
        let local = get_local_plugin(manager, &p.getattr("name")?.extract::<String>()?)?;
        p.setattr("installed", true)?;
        if let Some(local) = local {
            p.setattr("status", local.getattr("status")?)?;
        }
    }
    Ok(changed)
}
#[pyfunction(pass_module)]
fn install_model(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<bool> {
    write_remote(module, &module.getattr("plugin_manager")?, this, false)
}
#[pyfunction(pass_module)]
fn install_remote_plugin(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<bool> {
    if pagermaid_catalog::check_install_selector(name).is_err() {
        return Ok(false);
    }
    let Some(p) = get_remote_plugin(module, this, name)? else {
        return Ok(false);
    };
    write_remote(module, this, &p, false)
}
#[pyfunction(pass_module)]
fn update_remote_plugin(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    name: &str,
) -> PyResult<bool> {
    if !plugin_need_update(module, this, name)? {
        return Ok(false);
    }
    let p = get_remote_plugin(module, this, name)?.expect("selected with GIL held");
    write_remote(module, this, &p, true)
}
#[pyfunction(pass_module)]
fn update_all_remote_plugin<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let result = PyList::empty(module.py());
    let names = this.getattr("version_map")?.call_method0("keys")?;
    let names: Vec<String> = module
        .py()
        .import("builtins")?
        .call_method1("list", (names,))?
        .extract()?;
    for name in names {
        if update_remote_plugin(module, this, &name)? {
            if let Some(p) = get_remote_plugin(module, this, &name)? {
                result.append(p)?;
            }
        }
    }
    Ok(result)
}

fn document(candidate: &Bound<'_, PyAny>, modify: bool) -> PyResult<bool> {
    if modify {
        let Some(attrs) = candidate
            .getattr("media")
            .and_then(|m| m.getattr("document"))
            .and_then(|d| d.getattr("attributes"))
            .ok()
        else {
            return Ok(false);
        };
        for attr in attrs.try_iter()? {
            if attr?
                .getattr("file_name")
                .ok()
                .and_then(|v| v.extract::<String>().ok())
                .is_some_and(|n| n.strip_suffix(".py").is_some_and(models::valid_name))
            {
                return Ok(true);
            }
        }
        Ok(false)
    } else {
        Ok(candidate
            .getattr("document")
            .and_then(|v| v.getattr("file_name"))
            .ok()
            .and_then(|v| v.extract::<String>().ok())
            .is_some_and(|n| n.strip_suffix(".py").is_some_and(models::valid_name)))
    }
}
#[pyfunction]
fn modify_download<'py>(
    message: &Bound<'py, PyAny>,
    reply: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if document(reply, true)? {
        message
            .getattr("client")?
            .call_method1("download_media", (reply,))
    } else if document(message, true)? {
        message.call_method0("download_media")
    } else {
        Ok(message.py().None().into_bound(message.py()))
    }
}
#[pyfunction(pass_module)]
fn download_from_message<'py>(
    module: &Bound<'py, PyModule>,
    message: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if module.getattr("_dialect")?.extract::<String>()? == "modify" {
        let next = py
            .import("functools")?
            .call_method1("partial", (wrap_pyfunction!(modify_download, py)?, message))?;
        return module
            .getattr("_async")?
            .call_method1("then", (message.call_method0("get_reply_message")?, next));
    }
    for candidate in [message.getattr("reply_to_message")?, message.clone()] {
        if document(&candidate, false)? {
            return candidate.call_method0("download");
        }
    }
    Ok(py.None().into_bound(py))
}

pub(super) fn install(
    module: &Bound<'_, PyModule>,
    modules: &Bound<'_, PyDict>,
    shared: &Bound<'_, PyDict>,
) -> PyResult<()> {
    module.setattr("client", item(shared, "client")?)?;
    module.setattr("logs", item(shared, "logs")?)?;
    module.setattr("_loaded", item(modules, "pagermaid.modules")?)?;
    module.setattr("plugins_path", instance(module)?.root.join("plugins"))?;
    module.setattr(
        "dialects_path",
        instance(module)?.root.join("data/plugin_dialects.json"),
    )?;
    module.setattr(
        "cache",
        item(modules, "pagermaid.common.cache")?.getattr("cache")?,
    )?;
    let ty = models::fields(
        module,
        "LocalPlugin",
        None,
        &[
            ("name", "str", None),
            ("status", "bool", None),
            ("installed", "bool", Some("false")),
            ("version", "number", None),
        ],
    )?;
    module.setattr("Plugin", &ty)?;
    macro_rules! add {
        ($owner:expr,$func:ident,$kind:ident) => {
            bind(
                module,
                $owner,
                stringify!($func),
                wrap_pyfunction!($func, module)?,
                Call::$kind,
            )?
        };
    }
    add!(&ty, normal_path, Property);
    add!(&ty, disabled_path, Property);
    add!(&ty, load_status, Property);
    add!(&ty, enable, Method);
    add!(&ty, disable, Method);
    add!(&ty, remove, Method);
    let remote = models::fields(
        module,
        "RemotePlugin",
        Some(&ty),
        &[
            ("section", "str", None),
            ("maintainer", "str", None),
            ("size", "str", None),
            ("supported", "bool", None),
            ("des", "str", Some("")),
            ("des_short", "str", Some("")),
            ("remote_source", "str", None),
        ],
    )?;
    add!(&remote, qualified_name, Property);
    bind(
        module,
        &remote,
        "install",
        wrap_pyfunction!(install_model, module)?,
        Call::Threaded,
    )?;
    bind(
        module,
        &remote,
        "download",
        wrap_pyfunction!(remotes::download, module)?,
        Call::Async,
    )?;
    remotes::install(module)?;
    let manager = plain_class(module, "PluginManager")?;
    bind(
        module,
        &manager,
        "__init__",
        wrap_pyfunction!(initialize, module)?,
        Call::Method,
    )?;
    use remotes::fetch_remote_url;
    use versions::{
        get_local_version, get_plugin_install_status, get_plugin_load_status,
        load_local_version_map, save_local_version_map, set_local_version,
    };
    add!(&manager, load_local_version_map, Method);
    add!(&manager, save_local_version_map, Method);
    add!(&manager, set_local_version, Method);
    add!(&manager, get_local_version, Method);
    add!(&manager, get_plugin_install_status, Method);
    add!(&manager, get_plugin_load_status, Static);
    add!(&manager, load_local_plugins, Method);
    add!(&manager, get_local_plugin, Method);
    add!(&manager, remove_plugin, Method);
    add!(&manager, enable_plugin, Method);
    add!(&manager, disable_plugin, Method);
    add!(&manager, get_plugins_status, Method);
    use super::attachment::install_attachment;
    add!(&manager, install_attachment, Method);
    add!(&manager, installed_dialect, Method);
    add!(&manager, is_installed_source, Method);
    add!(&manager, catalog_sources, Method);
    add!(&manager, fetch_remote_url, AsyncStatic);
    add!(&manager, load_remote_plugins, Threaded);
    add!(&manager, load_remote_plugins_cache, Threaded);
    add!(&manager, load_remote_plugins_no_cache, Threaded);
    add!(&manager, get_remote_plugin, Method);
    add!(&manager, plugin_need_update, Method);
    add!(&manager, install_remote_plugin, Threaded);
    add!(&manager, update_remote_plugin, Threaded);
    add!(&manager, update_all_remote_plugin, Threaded);
    add!(&manager, download_from_message, AsyncStatic);
    module.setattr(
        "plugin_manager",
        manager.call1((module.getattr("plugin_remote_manager")?,))?,
    )
}
