use std::{
    collections::{BTreeMap, HashSet},
    ffi::CString,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use pyo3::{
    exceptions::{PyImportError, PyModuleNotFoundError},
    prelude::*,
    types::{PyBytes, PyDict, PyList, PyModule},
};

use crate::{
    dialect,
    registration::{Facade, Owner},
    services,
    startup::{self, Journal, Startup, Tracking},
};

static GENERATION: AtomicU64 = AtomicU64::new(0);

fn missing(name: &str) -> PyErr {
    let error = PyModuleNotFoundError::new_err(format!("No module named '{name}'"));
    Python::with_gil(|py| {
        let _ = error.value(py).setattr("name", name);
    });
    error
}

/// These are instance dictionary overrides during synchronous module initialization.
/// In particular, no handlers are enqueued on the SDK's own asynchronous dispatcher.
#[derive(Default)]
struct Patches<'py>(Vec<(Bound<'py, PyDict>, &'static str, Option<Bound<'py, PyAny>>)>);

impl<'py> Patches<'py> {
    fn set(
        &mut self,
        target: &Bound<'py, PyAny>,
        key: &'static str,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<()> {
        let dict = target.getattr("__dict__")?.downcast_into::<PyDict>()?;
        let previous = dict.get_item(key)?;
        dict.set_item(key, value)?;
        self.0.push((dict, key, previous));
        Ok(())
    }
}

impl Patches<'_> {
    fn restore(&mut self) -> PyResult<()> {
        while let Some((dict, key, previous)) = self.0.pop() {
            if let Some(previous) = previous {
                dict.set_item(key, previous)?;
            } else if dict.contains(key)? {
                dict.del_item(key)?;
            }
        }
        Ok(())
    }
}

impl Drop for Patches<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[pyclass]
struct Scope {
    directory: PathBuf,
    state: Arc<Startup>,
    private: String,
    entry_path: PathBuf,
    source: Vec<u8>,
    owners: Py<PyDict>,
    owner: Py<Owner>,
    views: Py<PyDict>,
    loaded: Py<PyDict>,
    imported_roots: Py<PyDict>,
    builtins: Py<PyDict>,
    sys_modules: Py<PyDict>,
    native_import: Py<PyAny>,
    dynamic_import: Py<PyAny>,
    resolve_name: Py<PyAny>,
}

impl Scope {
    fn real_name(&self, canonical: &str) -> String {
        format!(
            "{}{}",
            self.private,
            canonical.strip_prefix("plugins").unwrap()
        )
    }

    fn canonical(&self, name: &str) -> String {
        if name == self.private {
            return "plugins".to_owned();
        }
        match name
            .strip_prefix(&self.private)
            .filter(|tail| tail.starts_with('.'))
        {
            Some(tail) => format!("plugins{tail}"),
            None => name.to_owned(),
        }
    }

    fn path(&self, name: &str) -> Option<(PathBuf, bool)> {
        let mut parts = name.strip_prefix("plugins.")?.split('.').peekable();
        let first = parts.peek().copied()?;
        let own = self.entry_path.file_name().and_then(|v| v.to_str())?;
        let package = own == "__init__.py";
        let stem = if package {
            self.entry_path.parent()?.file_name()?.to_str()?
        } else {
            self.entry_path.file_stem()?.to_str()?
        };
        let mut path = self.directory.clone();
        if first == stem {
            parts.next();
            if parts.peek().is_none() {
                return Some((self.entry_path.clone(), package));
            }
            if !package {
                return None;
            }
            path.push(first);
        } else if self.directory.join(first).join("plugin.toml").is_file() {
            let file = self.directory.join(format!("{first}.py"));
            return (parts.count() == 1 && file.is_file()).then_some((file, false));
        }
        for part in parts {
            if part.is_empty() || part.contains(['/', '\\', ':', '\0']) {
                return None;
            }
            path.push(part);
        }
        if path.join("__init__.py").is_file() {
            return Some((path.join("__init__.py"), true));
        }
        if path.with_extension("py").is_file() {
            return Some((path.with_extension("py"), false));
        }
        if path.is_dir() {
            return Some((path, true));
        }
        None
    }

    fn capture<'py>(&self, py: Python<'py>) -> PyResult<Patches<'py>> {
        let owner = self.owner.bind(py);
        let bound = owner.borrow();
        let client = bound.client.bind(py);
        let mut patches = Patches::default();
        if bound.dialect == dialect::Dialect::Pyro {
            let view = Facade::registration_dispatcher(
                bound.facade.bind(py),
                &client.getattr("dispatcher")?,
            )?;
            patches.set(client, "dispatcher", &view)?;
            patches.set(client, "add_handler", &owner.getattr("add_handler")?)?;
            patches.set(
                &view,
                "remove_all_handlers",
                &crate::registration::import_clear(owner, &view)?,
            )?;
            patches.set(
                &view,
                "_pagermaid_add_handler",
                &owner.getattr("add_dispatcher_handler")?,
            )?;
        } else {
            patches.set(
                client,
                "add_event_handler",
                &owner.getattr("add_event_handler")?,
            )?;
        }
        Ok(patches)
    }

    fn import_entry(&self, py: Python<'_>) -> PyResult<()> {
        let name = format!("plugins.{}", self.owner.borrow(py).id);
        self.load_local(py, &name, Some(&self.source))?;
        Ok(())
    }

    fn load_local<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let loaded = self.loaded.bind(py);
        let owner = self.owner.borrow(py);
        let own_id = &owner.id;
        self.state.check(own_id)?;
        if name == "plugins" {
            return loaded.get_item(name)?.ok_or_else(|| missing(name));
        }
        let root = name
            .strip_prefix("plugins.")
            .and_then(|s| s.split('.').next())
            .ok_or_else(|| missing(name))?;
        if root != own_id {
            if let Some(other) = self.owners.bind(py).get_item(root)? {
                self.state.dependency(own_id, root);
                self.state.check(root)?;
                let other = other.downcast::<Scope>()?.borrow();
                let imported = other.load_local(py, name, None)?;
                let package = other
                    .loaded
                    .bind(py)
                    .get_item(format!("plugins.{root}"))?
                    .ok_or_else(|| missing(root))?;
                loaded
                    .get_item("plugins")?
                    .ok_or_else(|| missing("plugins"))?
                    .setattr(root, &package)?;
                self.imported_roots.bind(py).set_item(root, package)?;
                return Ok(imported);
            }
        }
        if let Some(module) = loaded.get_item(name)? {
            return Ok(module);
        }
        if root != own_id && self.state.failed(root) {
            self.state.dependency(own_id, root);
            self.state.check(root)?;
        }
        let (parent, leaf) = name.rsplit_once('.').ok_or_else(|| missing(name))?;
        let parent = self.load_local(py, parent, None)?;
        // A package initializer may have just imported this very submodule.
        self.state.check(own_id)?;
        if let Some(module) = loaded.get_item(name)? {
            return Ok(module);
        }
        let (path, is_package) = self.path(name).ok_or_else(|| missing(name))?;
        if let Some(previous) = self.state.file_error(&path) {
            if self.state.loading() {
                self.state
                    .record(own_id, format!("import of {name} failed: {previous}"));
            }
            return Err(PyImportError::new_err(previous));
        }
        let real = self.real_name(name);
        let module = if path.is_dir() {
            let module = PyModule::new(py, real.as_str())?;
            module.setattr("__path__", PyList::new(py, [&path])?)?;
            module.setattr("__package__", real.as_str())?;
            module.into_any()
        } else {
            let util = py.import("importlib.util")?;
            let spec = util.call_method1("spec_from_file_location", (&real, &path))?;
            util.call_method1("module_from_spec", (spec,))?
        };
        module.setattr(
            "__pagermaid_dialect__",
            self.owner.borrow(py).dialect.name(),
        )?;
        module.setattr("__builtins__", self.builtins.bind(py).copy()?)?;
        module.setattr("__pagermaid_owner__", self.owner.bind(py))?;
        self.sys_modules.bind(py).set_item(&real, &module)?;
        loaded.set_item(name, &module)?;
        // A cyclic relative import must see the same partially initialized module.
        parent.setattr(leaf, &module)?;
        let result = if path.is_dir() {
            Ok(())
        } else {
            (|| {
                let bytes;
                let source = match source {
                    Some(source) => source,
                    None if name.strip_prefix("plugins.") == Some(own_id.as_str()) => &self.source,
                    None => {
                        bytes = fs::read(&path)?;
                        &bytes
                    }
                };
                let ops = py.import("builtins")?;
                let code =
                    ops.call_method1("compile", (PyBytes::new(py, source), &path, "exec"))?;
                let _executing = self.state.enter(own_id);
                let mut patches = self
                    .capture(py)
                    .map_err(|e| self.state.infrastructure(py, e))?;
                let result = ops
                    .call_method1("exec", (code, module.getattr("__dict__")?))
                    .and_then(|_| {
                        if owner.dialect == dialect::Dialect::Pyro {
                            self.collect_smart_handlers(py, &module, &real)?;
                        }
                        Ok(())
                    });
                patches
                    .restore()
                    .map_err(|e| self.state.infrastructure(py, e))?;
                result
            })()
        };
        if let Err(err) = result {
            if self.state.loading() {
                if startup::ordinary(py, &err) {
                    self.state.record_file(own_id, &path, &err);
                    if root != own_id && self.state.knows(root) {
                        self.state.record_file(root, &path, &err);
                    }
                } else {
                    let _ = self.state.infrastructure(py, err.clone_ref(py));
                }
            }
            self.unpublish(py, Some(name))
                .map_err(|e| self.state.infrastructure(py, e))?;
            return Err(err);
        }
        // Python normally gives a package only to __init__.py. Keep the SDK's
        // generated spec (including the physical source path) for real files.
        debug_assert!(!is_package || module.hasattr("__path__").unwrap_or(false));
        Ok(module)
    }

    fn collect_smart_handlers(
        &self,
        py: Python<'_>,
        module: &Bound<'_, PyAny>,
        name: &str,
    ) -> PyResult<()> {
        let dict = module.getattr("__dict__")?.downcast_into::<PyDict>()?;
        let mut seen = HashSet::new();
        for object in dict.values() {
            if !seen.insert(object.as_ptr()) || !object.is_instance_of::<pyo3::types::PyFunction>()
            {
                continue;
            }
            if object
                .getattr("__module__")?
                .extract::<Option<String>>()?
                .as_deref()
                != Some(name)
            {
                continue;
            }
            if let Ok(handlers) = object.getattr("handlers") {
                for pair in handlers.try_iter()? {
                    let (handler, group): (Bound<'_, PyAny>, i32) = pair?.extract()?;
                    self.owner
                        .bind(py)
                        .call_method1("add_handler", (handler, group))?;
                }
            }
        }
        Ok(())
    }

    fn local_name(&self, name: &str, package: &str) -> Option<String> {
        let canonical = self.canonical(name);
        if canonical == "plugins" || canonical.starts_with("plugins.") {
            return Some(canonical);
        }
        let package = self.canonical(package);
        let first = name.split('.').next()?;
        for parent in [package.as_str(), "plugins"] {
            if parent == "plugins" || parent.starts_with("plugins.") {
                if self.path(&format!("{parent}.{first}")).is_some()
                    || (parent == "plugins" && self.state.knows(first))
                {
                    return Some(format!("{parent}.{name}"));
                }
            }
        }
        None
    }

    /// Remove only bindings that still point to the objects we published. Keep
    /// parents accessible until every matching child has been detached.
    fn unpublish(&self, py: Python<'_>, subtree: Option<&str>) -> PyResult<()> {
        let loaded = self.loaded.bind(py);
        let registry = self.sys_modules.bind(py);
        let mut remove = Vec::new();
        for (key, module) in loaded.iter() {
            let name = key.extract::<String>()?;
            if !subtree.is_none_or(|root| {
                name == root
                    || name
                        .strip_prefix(root)
                        .is_some_and(|rest| rest.starts_with('.'))
            }) {
                continue;
            }
            let real = self.real_name(&name);
            if registry
                .get_item(&real)?
                .is_some_and(|current| current.is(&module))
            {
                registry.del_item(real)?;
            }
            if let Some((parent, leaf)) = name.rsplit_once('.') {
                if let Some(parent) = loaded.get_item(parent)? {
                    let attrs = parent.getattr("__dict__")?.downcast_into::<PyDict>()?;
                    if attrs.get_item(leaf)?.is_some_and(|v| v.is(&module)) {
                        attrs.del_item(leaf)?;
                    }
                }
            }
            remove.push(key);
        }
        for name in remove {
            loaded.del_item(name)?;
        }
        Ok(())
    }

    fn cleanup(&self, py: Python<'_>) -> PyResult<()> {
        let links = self.imported_roots.bind(py);
        if let Some(root) = self.loaded.bind(py).get_item("plugins")? {
            let attrs = root.getattr("__dict__")?.downcast_into::<PyDict>()?;
            for (name, module) in links.iter() {
                if attrs.get_item(&name)?.is_some_and(|v| v.is(&module)) {
                    attrs.del_item(name)?;
                }
            }
        }
        links.clear();
        self.unpublish(py, None)?;
        let owners = self.owners.bind(py);
        let id = &self.owner.borrow(py).id;
        if owners.contains(id)? {
            owners.del_item(id)?;
        }
        self.builtins.bind(py).clear();
        self.views.bind(py).clear();
        Ok(())
    }
}

#[pymethods]
impl Scope {
    fn detach(&self, py: Python<'_>) -> PyResult<()> {
        self.cleanup(py)
    }

    #[pyo3(signature=(name, globals=None, locals=None, fromlist=None, level=0))]
    fn import_name<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        globals: Option<&Bound<'py, PyDict>>,
        locals: Option<&Bound<'py, PyAny>>,
        fromlist: Option<&Bound<'py, PyAny>>,
        level: usize,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.state.check(&self.owner.borrow(py).id)?;
        let names: Vec<String> = fromlist
            .filter(|v| !v.is_none())
            .map(|v| v.extract())
            .transpose()?
            .unwrap_or_default();
        let package: String = globals
            .map(|g| g.get_item("__package__"))
            .transpose()?
            .flatten()
            .filter(|v| !v.is_none())
            .map(|v| v.extract())
            .transpose()?
            .unwrap_or_default();
        let absolute: String = if level == 0 {
            name.to_owned()
        } else {
            self.resolve_name
                .bind(py)
                .call1((format!("{}{name}", ".".repeat(level)), &package))?
                .extract()?
        };
        let root = absolute.split('.').next().unwrap_or("");
        let views = self.views.bind(py);
        if matches!(root, "pagermaid" | "pyromod") {
            let target = views
                .get_item(&absolute)?
                .ok_or_else(|| missing(&absolute))?;
            return if names.is_empty() {
                Ok(views.get_item(root)?.unwrap())
            } else {
                Ok(target)
            };
        }
        if root == "httpx" {
            if let Some(httpx) = views.get_item("httpx")? {
                if absolute == root {
                    return Ok(httpx);
                }
                let imported = py.import(format!(
                    "{}{}",
                    httpx.getattr("__name__")?.extract::<String>()?,
                    &absolute[5..]
                ))?;
                return if names.is_empty() {
                    Ok(httpx)
                } else {
                    Ok(imported.into_any())
                };
            }
        }
        if absolute == "pyrogram.raw.types"
            && self.owner.borrow(py).dialect == dialect::Dialect::Pyro
        {
            if let (Some(predicate), Some(globals)) =
                (self.views.bind(py).get_item("_status_predicate")?, globals)
            {
                if let Some(bindings) = globals.get_item("__builtins__")? {
                    let bindings = bindings.downcast::<PyDict>()?;
                    for name in ["EmojiStatus", "EmojiStatusUntil"] {
                        if names.iter().any(|n| n == name) {
                            bindings.set_item(format!("_pagermaid_named_{name}"), true)?;
                        }
                    }
                    if bindings.contains("_pagermaid_named_EmojiStatus")?
                        && bindings.contains("_pagermaid_named_EmojiStatusUntil")?
                    {
                        bindings.set_item("isinstance", predicate)?;
                    }
                }
            }
        }
        if matches!(root, "builtins" | "sys" | "pyrogram" | "telethon") {
            return self
                .native_import
                .bind(py)
                .call1((name, globals, locals, fromlist, level));
        }
        if root == "importlib" {
            let real = self
                .native_import
                .bind(py)
                .call1((name, globals, locals, fromlist, level))?;
            let overlay = views.get_item("importlib")?.unwrap();
            if absolute == "importlib" || names.is_empty() {
                for attr in names
                    .iter()
                    .map(String::as_str)
                    .chain(absolute.split('.').skip(1).take(1))
                {
                    if attr != "*" && !overlay.hasattr(attr)? {
                        if let Ok(value) = real.getattr(attr) {
                            overlay.setattr(attr, value)?;
                        }
                    }
                }
                return Ok(overlay);
            }
            return Ok(real);
        }
        if let Some(local) = self.local_name(&absolute, &package) {
            let target = self.load_local(py, &local, None)?;
            for attr in &names {
                if local == "plugins"
                    && self.state.failed(attr)
                    && !self.loaded.bind(py).contains(format!("plugins.{attr}"))?
                {
                    self.state.dependency(&self.owner.borrow(py).id, attr);
                    self.state.check(attr)?;
                }
                if attr == "*" || target.hasattr(attr.as_str())? {
                    continue;
                }
                let child = format!("{local}.{attr}");
                if self.path(&child).is_some() {
                    self.load_local(py, &child, None)?;
                }
            }
            if names.is_empty() && level == 0 {
                if root == "plugins" {
                    return Ok(self.loaded.bind(py).get_item("plugins")?.unwrap());
                }
                if let Some(first) = self.local_name(root, &package) {
                    return self.load_local(py, &first, None);
                }
            }
            return Ok(target);
        }
        self.native_import
            .bind(py)
            .call1((name, globals, locals, fromlist, level))
    }

    #[pyo3(signature=(name, package=None))]
    fn import_module<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        package: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.state.check(&self.owner.borrow(py).id)?;
        let absolute: String = self
            .resolve_name
            .bind(py)
            .call1((name, package))?
            .extract()?;
        if let Some(module) = self.views.bind(py).get_item(&absolute)? {
            return Ok(module);
        }
        if matches!(
            absolute.split('.').next(),
            Some("builtins" | "sys" | "pyrogram" | "telethon")
        ) {
            return self.dynamic_import.bind(py).call1((name, package));
        }
        if let Some(local) = self.local_name(&absolute, package.unwrap_or("plugins")) {
            return self.load_local(py, &local, None);
        }
        if matches!(absolute.split('.').next(), Some("pagermaid" | "pyromod")) {
            return Err(missing(&absolute));
        }
        self.dynamic_import.bind(py).call1((name, package))
    }
}

fn scope<'py>(
    py: Python<'py>,
    directory: &Path,
    private: String,
    entry_path: PathBuf,
    source: Vec<u8>,
    owners: Py<PyDict>,
    owner: Py<Owner>,
    views: Bound<'py, PyDict>,
) -> PyResult<Bound<'py, Scope>> {
    let builtins = py.import("builtins")?.dict().copy()?;
    let package = PyModule::new(py, private.as_str())?;
    package.setattr("__package__", &private)?;
    package.setattr("__path__", PyList::new(py, [directory])?)?;
    let loaded = PyDict::new(py);
    loaded.set_item("plugins", &package)?;
    let sys_modules = py
        .import("sys")?
        .getattr("modules")?
        .downcast_into::<PyDict>()?;
    sys_modules.set_item(&private, &package)?;
    let state = owner.borrow(py).facade.borrow(py).state.clone();
    let scope = Bound::new(
        py,
        Scope {
            directory: directory.to_owned(),
            state,
            private,
            entry_path,
            source,
            owners,
            owner,
            views: views.clone().unbind(),
            loaded: loaded.unbind(),
            imported_roots: PyDict::new(py).unbind(),
            builtins: builtins.clone().unbind(),
            sys_modules: sys_modules.unbind(),
            native_import: py.import("builtins")?.getattr("__import__")?.unbind(),
            dynamic_import: py.import("importlib")?.getattr("import_module")?.unbind(),
            resolve_name: py
                .import("importlib.util")?
                .getattr("resolve_name")?
                .unbind(),
        },
    )?;
    builtins.set_item("__import__", scope.getattr("import_name")?)?;
    let importlib = py.import("importlib")?;
    let overlay = PyModule::new(py, "importlib")?;
    overlay.dict().update(importlib.dict().as_mapping())?;
    overlay.setattr("import_module", scope.getattr("import_module")?)?;
    views.set_item("importlib", overlay)?;
    Ok(scope)
}

fn valid_entry_id(id: &str) -> bool {
    !id.is_empty() && !id.contains(['.', '/', '\\', ':']) && !id.chars().any(char::is_control)
}

// Resolve only physical directory entries. A name from the mutable public
// list is a lookup key, never a path component.
fn find_entries(
    directory: &Path,
    selected: Option<&HashSet<String>>,
) -> PyResult<BTreeMap<String, PyResult<PathBuf>>> {
    let mut entries: BTreeMap<String, PyResult<PathBuf>> = BTreeMap::new();
    if !directory.exists() {
        return Ok(entries);
    }
    for item in fs::read_dir(directory)? {
        let item = item?;
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || name.ends_with(".disabled") {
            continue;
        }
        let kind = item.file_type()?;
        let path = item.path();
        let (id, file) = if kind.is_dir()
            && !path.join("plugin.toml").is_file()
            && path.join("__init__.py").is_file()
        {
            (name, path.join("__init__.py"))
        } else if kind.is_file() {
            let Some(stem) = name.strip_suffix(".py") else {
                continue;
            };
            if stem.is_empty() || stem.ends_with("__init__") {
                continue;
            }
            (stem, path)
        } else {
            continue;
        };
        if selected.is_some_and(|names| !names.contains(id)) {
            continue;
        }
        let found = if !valid_entry_id(id) {
            Err(PyImportError::new_err(format!(
                "ambiguous Python entrypoint {}: {id:?} must name a single module",
                file.display()
            )))
        } else if let Some(Ok(other)) = entries.get(id) {
            Err(PyImportError::new_err(format!(
                "ambiguous Python entrypoint {id:?}: both {} and {} are active",
                other.display(),
                file.display()
            )))
        } else {
            Ok(file)
        };
        entries.insert(id.to_owned(), found);
    }
    Ok(entries)
}

pub(crate) fn entries(directory: &Path) -> PyResult<BTreeMap<String, PathBuf>> {
    find_entries(directory, None)?
        .into_iter()
        .map(|(id, found)| Ok((id, found?)))
        .collect()
}

#[pyfunction]
fn scan_plugins(directory: PathBuf) -> PyResult<Vec<String>> {
    Ok(entries(&directory)?.into_keys().collect())
}

pub(crate) struct Loader {
    root: PathBuf,
    directory: PathBuf,
    generation: u64,
    next_scope: AtomicU64,
    journal: Py<Journal>,
    pub bridge: Py<PyAny>,
    predicate: Option<Py<PyAny>>,
}

impl Loader {
    fn new(
        py: Python<'_>,
        root: PathBuf,
        bridge: &Bound<'_, PyAny>,
        state: Arc<Startup>,
    ) -> PyResult<Self> {
        Ok(Self {
            directory: root.join("plugins"),
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
            next_scope: AtomicU64::new(0),
            journal: Py::new(py, Journal::new(state))?,
            root,
            bridge: bridge.clone().unbind(),
            predicate: crate::sdk_types::install(py)?.map(Bound::unbind),
        })
    }

    fn make_scope<'py>(
        &self,
        facade: &Bound<'py, Facade>,
        id: String,
        path: PathBuf,
        source: Vec<u8>,
        dialect: dialect::Dialect,
    ) -> PyResult<Bound<'py, Scope>> {
        let py = facade.py();
        let runtime = facade.borrow();
        let shared = runtime.shared.bind(py);
        let base = pagermaid_legacy_services::service_modules(
            py,
            &self.root,
            self.bridge.bind(py),
            dialect.name(),
            shared,
        )?;
        let views = services::modules(py, base.bind(py), shared, dialect)?;
        let services_view = views
            .get_item("pagermaid.services")?
            .expect("services module installed");
        pagermaid_legacy_services::bind_plugin_settings(&services_view, shared, &id)?;
        let state = views.get_item("pagermaid.static")?.unwrap();
        if let Some(predicate) = &self.predicate {
            views.set_item("_status_predicate", predicate)?;
        }
        if let Some(hook) = views.get_item("pagermaid.hook")? {
            shared.set_item("hooks", hook.getattr("HookRunner")?)?;
        }
        let owner = Bound::new(
            py,
            Owner {
                id,
                dialect,
                facade: facade.clone().unbind(),
                client: self.bridge.bind(py).getattr(dialect.name())?.unbind(),
                services: views.get_item("pagermaid.services")?.unwrap().unbind(),
                commands: views
                    .get_item("pagermaid.enums.command")?
                    .unwrap()
                    .downcast_into::<PyModule>()?
                    .unbind(),
                messages: crate::message::new(py, dialect, &views)?,
                permission_name: views
                    .get_item("pagermaid.utils.listener")?
                    .unwrap()
                    .getattr("get_permission_name")?
                    .unbind(),
                active: shared
                    .get_item("read_context")?
                    .unwrap()
                    .downcast_into::<PyDict>()?
                    .unbind(),
                claims: state
                    .getattr("_context_owners")?
                    .downcast_into::<PyDict>()?
                    .unbind(),
                lock: state.getattr("_context_lock")?.unbind(),
                alias: views
                    .get_item("pagermaid.utils")?
                    .unwrap()
                    .getattr("alias_command")?
                    .unbind(),
                hooks: views
                    .get_item("pagermaid.hook")?
                    .map(|m| m.getattr("HookRunner"))
                    .transpose()?
                    .map(|v| v.unbind()),
            },
        )?;
        views
            .get_item("pagermaid.listener")?
            .unwrap()
            .setattr("_lock", owner.borrow().lock.bind(py))?;
        services::attach(py, &views, &owner)?;
        crate::sdk_methods::attach(
            py,
            dialect,
            owner.borrow().client.bind(py),
            owner.borrow().messages.bind(py),
            &views,
            shared,
            runtime.glue.bind(py),
        )?;
        if dialect == dialect::Dialect::Pyro {
            crate::conversation::attach(
                py,
                owner.borrow().client.bind(py),
                shared,
                &views.get_item("pyromod.utils.errors")?.unwrap(),
                runtime.glue.bind(py),
                &views
                    .get_item("pagermaid.static")?
                    .unwrap()
                    .getattr("_async")?,
            )?;
        }
        scope(
            py,
            &self.directory,
            format!(
                "_pagermaid_plugins_{}_{}",
                self.generation,
                self.next_scope.fetch_add(1, Ordering::Relaxed)
            ),
            path,
            source,
            runtime.scopes.clone_ref(py),
            owner.unbind(),
            views,
        )
    }
}

fn cached_root(owners: &Bound<'_, PyDict>, id: &str) -> PyResult<bool> {
    let name = format!("plugins.{id}");
    for scope in owners.values() {
        if scope
            .downcast::<Scope>()?
            .borrow()
            .loaded
            .bind(owners.py())
            .contains(&name)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Analyze and allocate every new owner before executing the first body. Both
/// cold discovery and explicit list additions share the same import transaction.
fn import_entries(facade: &Bound<'_, Facade>, files: Vec<(String, PathBuf)>) -> PyResult<()> {
    let py = facade.py();
    let runtime = facade.borrow();
    let state = &runtime.state;
    let owners = runtime.scopes.bind(py);
    let shared = runtime.shared.bind(py);
    let loader = runtime.loader()?;
    let overrides = dialect::settings(&loader.root)?;
    let names: Vec<_> = files.iter().map(|(id, _)| id.clone()).collect();
    state.begin(names.iter().cloned())?;
    let mut scopes = Vec::new();
    let mut tracking = None;
    let imported = (|| -> PyResult<()> {
        let mut inputs = Vec::new();
        let mut referenced = HashSet::new();
        for (id, path) in files {
            let analysis = (|| -> PyResult<_> {
                let source = fs::read(&path)?;
                let mut evidence = dialect::inspect(py, &source, &path)?;
                if path.file_name().is_some_and(|n| n == "__init__.py") {
                    dialect::inspect_package(py, &path, &mut evidence)?;
                }
                Ok((source, evidence))
            })();
            let (source, evidence) = match analysis {
                Ok(input) => input,
                Err(error)
                    if error.is_instance_of::<pyo3::exceptions::PySyntaxError>(py)
                        || error.is_instance_of::<pyo3::exceptions::PyOSError>(py)
                        || error.is_instance_of::<pyo3::exceptions::PyValueError>(py)
                        || error.is_instance_of::<pyo3::exceptions::PyRecursionError>(py) =>
                {
                    state.record_file(&id, &path, &error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let dialect = overrides
                .get(&id)
                .copied()
                .unwrap_or_else(|| evidence.dialect());
            referenced.extend(evidence.dependencies.into_iter().filter(|name| name != &id));
            let declared = evidence.declares || overrides.contains_key(&id);
            inputs.push((id, path, source, dialect, declared));
        }
        for (id, path, source, dialect, declared) in inputs {
            if !declared && referenced.contains(&id) {
                continue;
            }
            let scoped = loader.make_scope(facade, id.clone(), path, source, dialect)?;
            owners.set_item(id, &scoped)?;
            scopes.push(scoped);
        }
        tracking = if let Some(first) = scopes.first() {
            let hook = first
                .borrow()
                .views
                .bind(py)
                .get_item("pagermaid.hook")?
                .unwrap()
                .getattr("Hook")?;
            Some(Tracking::start(
                py,
                loader.journal.bind(py).clone(),
                shared,
                &hook,
            )?)
        } else {
            None
        };
        for scope in &scopes {
            let scope = scope.borrow();
            let id = &scope.owner.borrow(py).id;
            if state.failed(id) {
                continue;
            }
            if let Err(err) = scope.import_entry(py) {
                state.check_infrastructure(py)?;
                if !startup::ordinary(py, &err) {
                    return Err(err);
                }
                state.record_file(id, &scope.entry_path, &err);
            }
            state.check_infrastructure(py)?;
            state.propagate();
        }
        Ok(())
    })();
    if let Err(error) = &imported {
        // A broken SDK binding or a fatal Python exception aborts this batch.
        for id in names {
            state.record(&id, format!("legacy import batch aborted: {error}"));
        }
    }
    state.propagate();
    let clean = (|| -> PyResult<()> {
        let failed: Vec<_> = scopes
            .iter()
            .filter(|s| state.failed(&s.borrow().owner.borrow(py).id))
            .collect();
        let failed_owners = failed
            .iter()
            .map(|s| s.borrow().owner.as_ptr() as usize)
            .collect();
        if let Some(tracking) = tracking {
            tracking.finish(shared, &failed_owners)?;
        }
        runtime.discard_failed(py, &failed_owners)?;
        runtime.finish_dispatcher_clears(py)?;
        for scope in failed {
            scope.borrow().cleanup(py)?;
        }
        if shared.contains("_sdk_pyro")?
            && !owners.values().iter().any(|scope| {
                scope
                    .downcast::<Scope>()
                    .expect("registered scope")
                    .borrow()
                    .owner
                    .borrow(py)
                    .dialect
                    == dialect::Dialect::Pyro
            })
        {
            runtime.detach_dispatcher(py)?;
            if let Some(dialogs) = shared.get_item("_dialogs")? {
                dialogs.call_method0("detach")?;
                shared.del_item("_dialogs")?;
            }
            crate::sdk_methods::release_pyro(shared)?;
        }
        Ok(())
    })();
    state.finish();
    clean?;
    imported
}

fn load_listed(facade: &Bound<'_, Facade>) -> PyResult<()> {
    let py = facade.py();
    let runtime = facade.borrow();
    let active = runtime.active_plugins(py)?;
    let copy = active.get_slice(0, active.len());
    let mut selected = HashSet::new();
    let mut names = Vec::new();
    let mut unavailable = HashSet::new();
    for entry in copy {
        let id = entry.str()?.to_str()?.to_owned();
        if runtime.state.failed(&id) {
            unavailable.insert(id);
        } else if !runtime.state.knows(&id) && selected.insert(id.clone()) {
            // A new spelling in the list may already be a scoped helper, even
            // if the source has since moved. Keep its existing module identity.
            if valid_entry_id(&id) && cached_root(runtime.scopes.bind(py), &id)? {
                runtime.state.remember_cached(id);
            } else {
                names.push(id);
            }
        }
    }
    let mut files = Vec::new();
    if !names.is_empty() {
        let mut found = find_entries(&runtime.loader()?.directory, Some(&selected))?;
        for id in names {
            match found
                .remove(&id)
                .unwrap_or_else(|| Err(missing(&format!("plugins.{id}"))))
            {
                Ok(path) => files.push((id, path)),
                Err(error) => {
                    py.import("logging")?
                        .call_method1("getLogger", ("pagermaid",))?
                        .call_method1(
                            "warning",
                            (format!("Cannot load listed plugin {id:?}: {error}"),),
                        )?;
                    unavailable.insert(id);
                }
            }
        }
    }
    if !unavailable.is_empty() {
        runtime.prune_plugins(py, |id| unavailable.contains(id))?;
    }
    if files.is_empty() {
        return Ok(());
    }
    let snapshot = || (runtime.entries.bind(py).len(), runtime.state.issue_count());
    let before = snapshot();
    let result = import_entries(facade, files);
    if snapshot() != before {
        runtime.revision.fetch_add(1, Ordering::Relaxed);
    }
    result
}

pub(crate) fn refresh_plugins(facade: &Bound<'_, Facade>, phase: &str) -> PyResult<()> {
    if phase == "load_all" {
        load_listed(facade)?;
    }
    let py = facade.py();
    let mut managers = BTreeMap::new();
    for scope in facade.borrow().scopes.bind(py).values() {
        let scope = scope.downcast::<Scope>()?.borrow();
        if phase != "load_all" {
            scope.import_entry(py)?;
        }
        let dialect = scope.owner.borrow(py).dialect.name();
        if let std::collections::btree_map::Entry::Vacant(slot) = managers.entry(dialect) {
            let plugin = scope
                .views
                .bind(py)
                .get_item("pagermaid.common.plugin")?
                .unwrap();
            slot.insert(plugin.getattr("plugin_manager")?);
        }
    }
    for manager in managers.values() {
        manager.call_method0("load_local_plugins")?;
        if phase == "reloaded" {
            manager.call_method0("save_local_version_map")?;
        }
    }
    Ok(())
}

pub(crate) fn load(py: Python<'_>, root: &Path, bridge: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    let glue = PyModule::from_code(
        py,
        &CString::new(include_str!("../../../compat/python/glue.py")).unwrap(),
        pyo3::ffi::c_str!("pagermaid_legacy_glue.py"),
        pyo3::ffi::c_str!("_pagermaid_legacy_glue"),
    )?;
    let shared = PyDict::new(py);
    let root = root.canonicalize()?;
    let files = entries(&root.join("plugins"))?;
    let state = Arc::new(Startup::default());
    let loader = Loader::new(py, root, bridge, state.clone())?;
    shared.set_item("_legacy_scan_plugins", wrap_pyfunction!(scan_plugins, py)?)?;
    shared.set_item("_legacy_active_plugins", PyList::new(py, files.keys())?)?;
    shared.set_item("read_context", PyDict::new(py))?;
    let facade = Bound::new(
        py,
        Facade {
            dispatcher: Default::default(),
            entries: PyList::empty(py).unbind(),
            state,
            loader: Some(loader),
            revision: AtomicU64::new(0),
            published: AtomicU64::new(0),
            next_handler: AtomicU64::new(0),
            lifecycle_lock: py.import("asyncio")?.getattr("Lock")?.call0()?.unbind(),
            lifecycle_context: py
                .import("contextvars")?
                .getattr("ContextVar")?
                .call1(("pagermaid_plugin_lifecycle",))?
                .unbind(),
            callbacks: PyDict::new(py).unbind(),
            glue: glue.unbind(),
            shared: shared.clone().unbind(),
            scopes: PyDict::new(py).unbind(),
        },
    )?;
    let files = files.into_iter().collect();
    if let Err(error) = import_entries(&facade, files) {
        if let Err(cleanup) = facade.call_method0("detach") {
            let _ = error.value(py).setattr("__context__", cleanup.value(py));
        }
        return Err(error);
    }
    Ok(facade.into_any().unbind())
}
