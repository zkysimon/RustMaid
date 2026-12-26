use super::*;
use pagermaid_catalog::{Dialect, MODIFY_SOURCE, PYRO_SOURCE};
use pyo3::types::PyBytes;
use rusqlite::{OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

const KEY: &str = "plugins_remotes";

fn known_dialect(url: &str) -> Option<Dialect> {
    let lower = url.trim_end_matches('/').to_ascii_lowercase();
    let parts: Vec<_> = lower.split('/').collect();
    if lower == MODIFY_SOURCE.trim_end_matches('/')
        || (parts.contains(&"pagermaid_plugins") && !parts.contains(&"v2"))
    {
        Some(Dialect::Modify)
    } else if lower == PYRO_SOURCE.trim_end_matches('/')
        || parts.contains(&"pagermaid_plugins_pyro")
        || (parts.contains(&"pagermaid_plugins") && parts.contains(&"v2"))
    {
        Some(Dialect::Pyro)
    } else {
        None
    }
}
pub(super) fn inferred(url: &str) -> Dialect {
    known_dialect(url).unwrap_or(Dialect::Pyro)
}

pub(super) fn source(url: &str, dialect: Dialect) -> PyResult<CatalogSource> {
    CatalogSource::new(dialect, url).map_err(|e| PyValueError::new_err(e.to_string()))
}
fn dialect(name: &str) -> PyResult<Dialect> {
    match name {
        "pyro" => Ok(Dialect::Pyro),
        "modify" => Ok(Dialect::Modify),
        _ => Err(PyValueError::new_err("expected pyro or modify")),
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct Remote {
    url: String,
    status: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dialect: Option<Dialect>,
}

impl Remote {
    fn normalize(&mut self) -> PyResult<()> {
        self.url = source(
            &self.url,
            self.dialect.unwrap_or_else(|| inferred(&self.url)),
        )?
        .url()
        .to_owned();
        Ok(())
    }
}

fn decode(bytes: Option<Vec<u8>>) -> PyResult<Vec<Remote>> {
    let mut rows: Vec<Remote> = bytes
        .map(|v| serde_pickle::from_slice(&v, Default::default()))
        .transpose()
        .map_err(|e| PyValueError::new_err(format!("invalid plugins_remotes record: {e}")))?
        .unwrap_or_default();
    for row in &mut rows {
        row.normalize()?;
    }
    Ok(rows)
}

// The key belongs to SqliteDict. Decode only typed data and keep the entire
// read/modify/write inside SQLite's writer transaction across worker generations.
fn change<T>(
    module: &Bound<'_, PyModule>,
    edit: impl FnOnce(&mut Vec<Remote>) -> PyResult<T>,
) -> PyResult<T> {
    let state = instance(module)?;
    state.services()?;
    let mut db =
        pagermaid_sqlite::open(state.root.join("data/data.sqlite")).map_err(service_error)?;
    let sql_err = |e: rusqlite::Error| PyRuntimeError::new_err(e.to_string());
    db.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(sql_err)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")
        .map_err(sql_err)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_err)?;
    let bytes = tx
        .query_row("SELECT value FROM unnamed WHERE key=?1", [KEY], |r| {
            r.get(0)
        })
        .optional()
        .map_err(sql_err)?;
    let mut rows = decode(bytes)?;
    let original = rows.clone();
    let result = edit(&mut rows)?;
    if rows != original {
        let data = serde_pickle::to_vec(&rows, Default::default())
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO unnamed (key,value) VALUES (?1,?2)",
            rusqlite::params![KEY, data],
        )
        .map_err(sql_err)?;
    }
    tx.commit().map_err(sql_err)?;
    Ok(result)
}

#[pyfunction]
fn initialize(this: &Bound<'_, PyAny>) -> PyResult<()> {
    this.setattr("key", KEY)
}

#[pyfunction]
fn text(this: &Bound<'_, PyAny>) -> PyResult<String> {
    Ok(format!(
        "{} {}",
        if this.getattr("status")?.is_truthy()? {
            "✅"
        } else {
            "❌"
        },
        this.getattr("url")?.extract::<String>()?
    ))
}

#[pyfunction(pass_module)]
fn get_remotes<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let _ = this;
    let py = module.py();
    let rows = decode(
        instance(module)?
            .services()?
            .legacy_get_raw(KEY)
            .map_err(service_error)?,
    )?;
    let result = PyList::empty(py);
    let ty = module.getattr("PluginRemote")?;
    for row in rows {
        let opts = PyDict::new(py);
        opts.set_item("url", row.url)?;
        opts.set_item("status", row.status)?;
        let obj = ty.call((), Some(&opts))?;
        obj.setattr("dialect", row.dialect.map(|d| d.as_str()))?;
        result.append(obj)?;
    }
    Ok(result)
}

#[pyfunction(pass_module)]
fn set_remotes(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    remotes: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let _ = this;
    let mut updated = Vec::new();
    for item in remotes.try_iter()? {
        let item = item?;
        let mut row = Remote {
            url: item.getattr("url")?.extract()?,
            status: item.getattr("status")?.extract()?,
            dialect: item
                .getattr("dialect")?
                .extract::<Option<String>>()?
                .as_deref()
                .map(dialect)
                .transpose()?,
        };
        row.normalize()?;
        if updated.iter().any(|r: &Remote| r.url == row.url) {
            return Err(PyValueError::new_err("duplicate catalog source"));
        }
        updated.push(row);
    }
    change(module, |rows| {
        *rows = updated;
        Ok(())
    })
}

// The unified manager accepts an explicit source dialect while retaining the
// public 1.5.14 introspection contract used by old SDK clients.
#[pyfunction(pass_module, signature=(this,remote_url,dialect=None),text_signature="($module, self, remote_url)")]
fn add_remote(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    remote_url: &str,
    dialect: Option<&str>,
) -> PyResult<bool> {
    let _ = this;
    let mut row = Remote {
        url: remote_url.to_owned(),
        status: true,
        dialect: dialect.map(self::dialect).transpose()?,
    };
    row.normalize()?;
    change(module, |rows| {
        if rows.iter().any(|r| r.url == row.url) {
            return Ok(false);
        }
        rows.push(row);
        Ok(true)
    })
}

#[pyfunction(pass_module)]
fn remove_remote(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    remote_url: &str,
) -> PyResult<bool> {
    let _ = this;
    let source = source(remote_url, inferred(remote_url))?;
    change(module, |rows| {
        let before = rows.len();
        rows.retain(|r| r.url != source.url());
        Ok(rows.len() != before)
    })
}
fn flag(module: &Bound<'_, PyModule>, url: &str, status: bool) -> PyResult<bool> {
    let source = source(url, inferred(url))?;
    change(module, |rows| {
        let Some(row) = rows.iter_mut().find(|r| r.url == source.url()) else {
            return Ok(false);
        };
        row.status = status;
        Ok(true)
    })
}
#[pyfunction(pass_module)]
fn enable_remote(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    remote_url: &str,
) -> PyResult<bool> {
    let _ = this;
    flag(module, remote_url, true)
}
#[pyfunction(pass_module)]
fn disable_remote(
    module: &Bound<'_, PyModule>,
    this: &Bound<'_, PyAny>,
    remote_url: &str,
) -> PyResult<bool> {
    let _ = this;
    flag(module, remote_url, false)
}

pub(super) fn sources(
    module: &Bound<'_, PyModule>,
    manager: &Bound<'_, PyAny>,
) -> PyResult<Vec<CatalogSource>> {
    let cfg = module.getattr("Config")?;
    let mirrors = cfg.getattr("PLUGIN_SOURCES")?.downcast_into::<PyDict>()?;
    let mut configured = Vec::new();
    for (key, url) in mirrors.iter() {
        let key = key.extract::<String>()?;
        if matches!(key.as_str(), "pyro" | "modify") {
            configured.push(source(&url.extract::<String>()?, dialect(&key)?)?);
        }
    }
    let mut primary = cfg.getattr("GIT_SOURCE")?.extract::<String>()?;
    if let Some(d) = [
        (PYRO_SOURCE, Dialect::Pyro),
        (MODIFY_SOURCE, Dialect::Modify),
    ]
    .into_iter()
    .find(|(url, _)| url.trim_end_matches('/') == primary.trim_end_matches('/'))
    .map(|(_, d)| d)
    {
        if let Some(s) = configured.iter().find(|s| s.dialect == d) {
            primary = s.url().to_string();
        }
    }
    let primary = source(
        &primary,
        configured
            .iter()
            .find(|s| s.url().trim_end_matches('/') == primary.trim_end_matches('/'))
            .map(|s| s.dialect)
            .or_else(|| known_dialect(&primary))
            .unwrap_or(dialect(
                &cfg.getattr("PLUGIN_DEFAULT_DIALECT")?.extract::<String>()?,
            )?),
    )?;
    let default = primary.dialect;
    let mut list = vec![primary];
    if let Some(migrated) = cfg
        .getattr("PLUGIN_MIGRATED_SOURCE")?
        .extract::<Option<String>>()?
    {
        list.push(source(
            &migrated,
            known_dialect(&migrated).unwrap_or(default),
        )?);
    }
    list.extend(configured);
    // Include feeds explicitly approved in the instance config by the parent.
    // The parent's catalog never infers trust from the worker's optional SqliteDict entries.
    let settings = instance(module)?;
    let config = settings.services()?.config().map_err(service_error)?;
    if let Some(extra) = config.get("plugin_catalog_remotes") {
        let rows: Vec<(String, String)> = serde_json::from_value(extra.clone())
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        for (url, kind) in rows {
            // The Python manager reads only the Python entries of a mixed apt source.
            if kind != "native" {
                list.push(source(&url, dialect(&kind)?)?);
            }
        }
    }
    for row in manager.call_method0("get_remotes")?.try_iter()? {
        let row = row?;
        let url = row.getattr("url")?.extract::<String>()?;
        let d = row
            .getattr("dialect")?
            .extract::<Option<String>>()?
            .as_deref()
            .map(dialect)
            .transpose()?
            .or_else(|| known_dialect(&url))
            .unwrap_or(default);
        list.push(source(&url, d)?);
    }
    let mut seen = std::collections::BTreeSet::new();
    list.retain(|s| seen.insert(s.url().to_owned()));
    CatalogSource::prioritize(&mut list, config["plugin_preferred_source"].as_str());
    Ok(list)
}

#[pyfunction]
fn checked_list<'py>(response: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyList>> {
    response.call_method0("raise_for_status")?;
    response
        .call_method0("json")?
        .get_item("list")?
        .downcast_into::<PyList>()
        .map_err(Into::into)
}
#[pyfunction(pass_module)]
pub(super) fn fetch_remote_url<'py>(
    module: &Bound<'py, PyModule>,
    url: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let s = source(url, inferred(url))?;
    let pending = module
        .getattr("client")?
        .call_method1("get", (format!("{}list.json", s.url()),))?;
    module.getattr("_async")?.call_method1(
        "then",
        (pending, wrap_pyfunction!(checked_list, module.py())?),
    )
}

#[pyfunction]
fn checked_source<'py>(response: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = response.py();
    if response.getattr("status_code")?.extract::<i32>()? != 200 {
        return Ok(py.None().into_bound(py));
    }
    Ok(PyBytes::new(
        py,
        response.getattr("text")?.extract::<String>()?.as_bytes(),
    )
    .into_any())
}
#[pyfunction(pass_module)]
fn fallback<'py>(
    module: &Bound<'py, PyModule>,
    base: &str,
    response: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    if response.getattr("status_code")?.extract::<u16>()? != 404 {
        return checked_source(response);
    }
    let pending = module
        .getattr("client")?
        .call_method1("get", (format!("{base}.py"),))?;
    module.getattr("_async")?.call_method1(
        "then",
        (pending, wrap_pyfunction!(checked_source, module.py())?),
    )
}
#[pyfunction(pass_module)]
pub(super) fn download<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let name = this.getattr("name")?.extract::<String>()?;
    if !models::valid_name(&name) {
        return Err(PyValueError::new_err("invalid plugin filename"));
    }
    let url = this.getattr("remote_source")?.extract::<String>()?;
    let s = source(&url, inferred(&url))?;
    let name = py
        .import("urllib.parse")?
        .call_method1("quote", (name, ""))?
        .extract::<String>()?;
    let base = format!("{}{name}", s.url());
    let pending = module
        .getattr("client")?
        .call_method1("get", (format!("{base}/main.py"),))?;
    let next = py
        .import("functools")?
        .call_method1("partial", (wrap_pyfunction!(fallback, module)?, base))?;
    module
        .getattr("_async")?
        .call_method1("then", (pending, next))
}

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let ty = models::fields(
        module,
        "PluginRemote",
        None,
        &[("url", "str", None), ("status", "bool", None)],
    )?;
    bind(
        module,
        &ty,
        "text",
        wrap_pyfunction!(text, module)?,
        Call::Property,
    )?;
    let ty = plain_class(module, "PluginRemoteManager")?;
    bind(
        module,
        &ty,
        "__init__",
        wrap_pyfunction!(initialize, module)?,
        Call::Method,
    )?;
    macro_rules! add {
        ($func:ident) => {
            bind(
                module,
                &ty,
                stringify!($func),
                wrap_pyfunction!($func, module)?,
                Call::Method,
            )?
        };
    }
    add!(get_remotes);
    add!(set_remotes);
    add!(add_remote);
    add!(remove_remote);
    add!(enable_remote);
    add!(disable_remote);
    module.setattr("plugin_remote_manager", ty.call0()?)
}
