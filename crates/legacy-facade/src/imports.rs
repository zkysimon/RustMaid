use std::{
    collections::{BTreeMap, HashSet},
    ffi::CString,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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

/// Old component packages are inert, including ones whose marker is a
/// dangling link. Never execute an accompanying __init__.py or traverse
/// an uninspectable directory as a Python package.
pub(crate) fn permits_python_directory(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path.join("plugin.toml")), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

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
    staged: bool,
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
    fn watch_native<'py>(
        &self,
        py: Python<'py>,
        value: Bound<'py, PyAny>,
        absolute: &str,
        names: &[String],
    ) -> PyResult<Bound<'py, PyAny>> {
        // Facade-only test clients and older callers may not expose the
        // generation lifecycle audit. Never replace the actual imported object.
        let bridge = {
            let owner = self.owner.borrow(py);
            let facade = owner.facade.borrow(py);
            facade.loader()?.bridge.clone_ref(py)
        };
        if let Ok(tasks) = bridge.bind(py).getattr("generation_tasks") {
            tasks.call_method1("watch_import", (&value, absolute, names.to_vec()))?;
        }
        Ok(value)
    }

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
        } else if !permits_python_directory(&self.directory.join(first)) {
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
        if owner.retired.load(Ordering::Relaxed) {
            return Err(PyImportError::new_err("legacy scope detached"));
        }
        let own_id = &owner.id;
        self.state.check(own_id)?;
        if name == "plugins" {
            return loaded.get_item(name)?.ok_or_else(|| missing(name));
        }
        let root = name
            .strip_prefix("plugins.")
            .and_then(|s| s.split('.').next())
            .ok_or_else(|| missing(name))?;
        if self.state.retired(root) {
            self.state.check(root)?;
        }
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
                let mut patches = if self.staged {
                    Patches::default()
                } else {
                    self.capture(py)
                        .map_err(|e| self.state.infrastructure(py, e))?
                };
                let result = ops
                    .call_method1("exec", (code, module.getattr("__dict__")?))
                    .and_then(|_| {
                        if !self.staged && owner.dialect == dialect::Dialect::Pyro {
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
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.owners)?;
        visit.call(&self.owner)?;
        visit.call(&self.views)?;
        visit.call(&self.loaded)?;
        visit.call(&self.imported_roots)?;
        visit.call(&self.builtins)?;
        visit.call(&self.sys_modules)?;
        visit.call(&self.native_import)?;
        visit.call(&self.dynamic_import)?;
        visit.call(&self.resolve_name)?;
        Ok(())
    }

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
        if self.owner.borrow(py).retired.load(Ordering::Relaxed) {
            return Err(PyImportError::new_err("legacy scope detached"));
        }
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
            let value = self
                .native_import
                .bind(py)
                .call1((name, globals, locals, fromlist, level))?;
            return self.watch_native(py, value, &absolute, &names);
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
            if self.staged {
                // A same-spelled local helper could execute arbitrary module
                // code despite a trusted stdlib spelling in the source grammar.
                return Err(PyImportError::new_err(
                    "candidate import resolves a local helper",
                ));
            }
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
        let value = self
            .native_import
            .bind(py)
            .call1((name, globals, locals, fromlist, level))?;
        self.watch_native(py, value, &absolute, &names)
    }

    #[pyo3(signature=(name, package=None))]
    fn import_module<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        package: Option<&str>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if self.owner.borrow(py).retired.load(Ordering::Relaxed) {
            return Err(PyImportError::new_err("legacy scope detached"));
        }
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
            let value = self.dynamic_import.bind(py).call1((name, package))?;
            return self.watch_native(py, value, &absolute, &[]);
        }
        if let Some(local) = self.local_name(&absolute, package.unwrap_or("plugins")) {
            return self.load_local(py, &local, None);
        }
        if matches!(absolute.split('.').next(), Some("pagermaid" | "pyromod")) {
            return Err(missing(&absolute));
        }
        let value = self.dynamic_import.bind(py).call1((name, package))?;
        self.watch_native(py, value, &absolute, &[])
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
    staged: bool,
) -> PyResult<Bound<'py, Scope>> {
    let builtins = py.import("builtins")?.dict().copy()?;
    let package = PyModule::new(py, private.as_str())?;
    package.setattr("__package__", &private)?;
    package.setattr("__path__", PyList::new(py, [directory])?)?;
    let loaded = PyDict::new(py);
    loaded.set_item("plugins", &package)?;
    let sys_modules = if staged {
        PyDict::new(py)
    } else {
        py.import("sys")?
            .getattr("modules")?
            .downcast_into::<PyDict>()?
    };
    sys_modules.set_item(&private, &package)?;
    let state = if staged {
        Arc::new(Startup::default())
    } else {
        owner.borrow(py).facade.borrow(py).state.clone()
    };
    let scope = Bound::new(
        py,
        Scope {
            directory: directory.to_owned(),
            state,
            private,
            entry_path,
            source,
            staged,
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
            && permits_python_directory(&path)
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
    global_config: Vec<Option<Vec<u8>>>,
}

impl Loader {
    fn global_config_at(root: &Path) -> PyResult<Vec<Option<Vec<u8>>>> {
        [
            "data/config.yml",
            "config.yml",
            "data/plugin_dialects.json",
            "data/plugin_origins.json",
        ]
        .iter()
        .map(|file| match fs::read(root.join(file)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        })
        .collect()
    }

    fn global_config_unchanged(&self) -> PyResult<bool> {
        Ok(self.global_config == Self::global_config_at(&self.root)?)
    }

    fn new(
        py: Python<'_>,
        root: PathBuf,
        bridge: &Bound<'_, PyAny>,
        state: Arc<Startup>,
    ) -> PyResult<Self> {
        Ok(Self {
            directory: root.join("plugins"),
            global_config: Self::global_config_at(&root)?,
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
                staging: None,
                retired: Arc::new(AtomicBool::new(false)),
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
            false,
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
    // An entirely pinned flat batch cannot exclude any member as a helper:
    // every owner is explicitly declared and its dialect already determined.
    // Still parse every source before importing any, preserving syntax and
    // encoding diagnostics. Runtime scoped dependency tracking is unchanged.
    let all_explicit_flat = files.iter().all(|(id, path)| {
        overrides.contains_key(id) && path.file_name().is_some_and(|n| n != "__init__.py")
    });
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
                if all_explicit_flat {
                    dialect::parse(py, &source, &path)?;
                    return Ok((source, None));
                }
                let mut evidence = dialect::inspect(py, &source, &path)?;
                if path.file_name().is_some_and(|n| n == "__init__.py") {
                    dialect::inspect_package(py, &path, &mut evidence)?;
                }
                Ok((source, Some(evidence)))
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
            let (dialect, declared) = if let Some(evidence) = evidence {
                let dialect = overrides
                    .get(&id)
                    .copied()
                    .unwrap_or_else(|| evidence.dialect());
                referenced.extend(evidence.dependencies.into_iter().filter(|name| name != &id));
                (dialect, evidence.declares || overrides.contains_key(&id))
            } else {
                (*overrides.get(&id).expect("entire batch pinned"), true)
            };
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
        if runtime.state.failed(&id) || runtime.state.retired(&id) {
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

/// Compare the actual current scope set and original source bytes before
/// admitting a narrow retirement. Packages/helpers cannot be fully accounted for
/// by an entrypoint receipt and always use normal generation replacement.
pub(crate) fn unload_plan(
    runtime: &Facade,
    py: Python<'_>,
    id: &str,
    require_absent: bool,
    replace: bool,
) -> PyResult<Option<(Py<PyAny>, Vec<(String, String)>)>> {
    if !valid_entry_id(id)
        || runtime.state.loading()
        || runtime.state.retired(id)
        || runtime.state.escaped(id)
        || runtime.state.issue_count() != 0
        || runtime
            .lifecycle_lock
            .bind(py)
            .call_method0("locked")?
            .is_truthy()?
    {
        return Ok(None);
    }
    let owners = runtime.scopes.bind(py);
    let Some(target) = owners.get_item(id)? else {
        return Ok(None);
    };
    let files = entries(&runtime.loader()?.directory)?;
    let canonical = format!("plugins.{id}");
    if (require_absent && files.contains_key(id))
        || files
            .keys()
            .any(|name| !owners.contains(name).unwrap_or(false))
    {
        return Ok(None);
    }
    for (name, item) in owners.iter() {
        let name = name.extract::<String>()?;
        let scope = item.downcast::<Scope>()?.borrow();
        if scope
            .entry_path
            .file_name()
            .is_some_and(|n| n == "__init__.py")
            || scope.loaded.bind(py).len() != 2
            || !scope.imported_roots.bind(py).is_empty()
        {
            // Imported local helpers and cross-owner references make a narrow
            // retirement unsafe. Target-owned dynamic SDK registrations are
            // excluded either by its lifetime-passive grammar or by requiring
            // that the pristine module never admitted a callback.
            return Ok(None);
        }
        if name == id {
            if !scope.loaded.bind(py).contains(&canonical)? {
                return Ok(None);
            }
            if let Some(path) = files.get(id) {
                if path != &scope.entry_path || (!replace && fs::read(path)? != scope.source) {
                    return Ok(None);
                }
            } else {
                // The discovery scanner ignores symlinks. Require physical
                // absence, rather than treating an ignored active path as removed.
                match fs::symlink_metadata(&scope.entry_path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    _ => return Ok(None),
                }
                let disabled = scope.entry_path.with_extension("py.disabled");
                match fs::symlink_metadata(&disabled) {
                    Ok(meta) if meta.is_file() && fs::read(&disabled)? == scope.source => (),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    _ => return Ok(None),
                }
            }
        } else if !files.get(&name).is_some_and(|path| {
            path == &scope.entry_path && fs::read(path).is_ok_and(|bytes| bytes == scope.source)
        }) {
            return Ok(None);
        }
    }
    let commands = {
        let scope = target.downcast::<Scope>()?.borrow();
        crate::unload_profile::classify(py, &scope.source, !runtime.state.was_dispatched(id))?
    };
    Ok(commands.map(|commands| (target.unbind(), commands)))
}

/// Keep the shared management views coherent without refreshing or replacing
/// unrelated cached rows, pending versions, or remote catalog state.
pub(crate) struct ManagementRemoval {
    rows: Vec<(Py<PyList>, Vec<usize>)>,
    versions: Vec<Py<PyDict>>,
}

impl ManagementRemoval {
    pub(crate) fn apply(self, py: Python<'_>, id: &str) -> PyResult<()> {
        for (list, positions) in self.rows {
            for index in positions.into_iter().rev() {
                list.bind(py).del_item(index)?;
            }
        }
        for dict in self.versions {
            if dict.bind(py).contains(id)? {
                dict.bind(py).del_item(id)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn plan_management_removal(
    runtime: &Facade,
    target: &Bound<'_, PyAny>,
    id: &str,
) -> PyResult<Option<ManagementRemoval>> {
    let py = target.py();
    let target = target.downcast::<Scope>()?.borrow();
    let mut result = ManagementRemoval {
        rows: Vec::new(),
        versions: Vec::new(),
    };
    let disabled = target.entry_path.with_extension("py.disabled");
    if disabled.is_file() {
        // Disabled files remain installed, with their version and catalog row.
        // Their effective load status uses the shared active list and live path.
        return Ok(Some(result));
    }
    let root = runtime.loader()?.directory.clone();
    let version = root.join("version.json");
    match fs::read(version) {
        Ok(bytes) => {
            let Ok(versions) =
                serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes)
            else {
                return Ok(None);
            };
            if versions.contains_key(id) {
                // Unknown or legacy receipts may intentionally keep a pin.
                // Do not silently change their local API state.
                return Ok(None);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    for dialect in ["pyro", "modify"] {
        let Some(views) = runtime
            .shared
            .bind(py)
            .get_item(format!("_management_views_{dialect}"))?
        else {
            continue;
        };
        let manager = views
            .get_item("pagermaid.common.plugin")?
            .getattr("plugin_manager")?;
        let list = manager.getattr("plugins")?.downcast_into::<PyList>()?;
        let mut positions = Vec::new();
        for (index, row) in list.iter().enumerate() {
            if row.getattr("name")?.eq(id)? {
                positions.push(index);
            }
        }
        result.rows.push((list.unbind(), positions));
        for name in ["version_map", "_loaded_versions"] {
            result
                .versions
                .push(manager.getattr(name)?.downcast_into::<PyDict>()?.unbind());
        }
    }
    Ok(Some(result))
}

pub(crate) fn cleanup_unloaded(target: &Bound<'_, PyAny>) -> PyResult<()> {
    let scope = target.downcast::<Scope>()?.borrow();
    scope
        .owner
        .borrow(target.py())
        .retired
        .store(true, Ordering::Relaxed);
    scope.cleanup(target.py())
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

/// One isolated candidate. Its Python module-to-route cycle is torn down on
/// abandonment; only a successful commit publishes private module bindings.
#[pyclass]
pub(crate) struct ReconcilePlan {
    runtime: Py<Facade>,
    id: String,
    candidate: Py<Scope>,
    before: serde_json::Value,
    after: serde_json::Value,
    old: Option<Py<PyAny>>,
    committed: bool,
}

impl Drop for ReconcilePlan {
    fn drop(&mut self) {
        if !self.committed {
            Python::with_gil(|py| {
                let scope = self.candidate.borrow(py);
                scope
                    .owner
                    .borrow(py)
                    .retired
                    .store(true, Ordering::Relaxed);
                scope.owner.borrow_mut(py).staging.take();
                let _ = scope.cleanup(py);
            });
        }
    }
}

fn snapshot(runtime: &Facade, py: Python<'_>) -> PyResult<serde_json::Value> {
    use serde_json::json;
    let json_value = |value: &Bound<'_, PyAny>| -> PyResult<serde_json::Value> {
        let encoded: String = py
            .import("json")?
            .call_method1("dumps", (value,))?
            .extract()?;
        serde_json::from_str(&encoded)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))
    };
    Ok(json!({
        "registrations":json_value(runtime.entries.bind(py).as_any())?,
        "issues":json_value(runtime.state.issues(py)?.as_any())?
    }))
}

fn clone_view<'py>(
    py: Python<'py>,
    views: &Bound<'py, PyDict>,
    name: &str,
) -> PyResult<Bound<'py, PyModule>> {
    let prior = views
        .get_item(name)?
        .ok_or_else(|| missing(name))?
        .downcast_into::<PyModule>()?;
    let fresh = PyModule::new(py, name)?;
    fresh.dict().update(prior.dict().as_mapping())?;
    views.set_item(name, &fresh)?;
    Ok(fresh)
}

/// Candidate-only loader using an existing dialect context. Passive new
/// installs need only the command API. Opaque pristine replacements reuse
/// their own per-owner view context (not another plugin's settings/exports).
fn stage_scope<'py>(
    runtime: &Bound<'py, Facade>,
    template: &Bound<'py, Scope>,
    id: &str,
    path: PathBuf,
    source: Vec<u8>,
) -> PyResult<Bound<'py, Scope>> {
    let py = runtime.py();
    let old = template.borrow();
    let old_owner = old.owner.borrow(py);
    let live = runtime.borrow();
    let loader = live.loader()?;
    let views = old.views.bind(py).copy()?;
    let listener = clone_view(py, &views, "pagermaid.listener")?;
    let commands = clone_view(py, &views, "pagermaid.enums.command")?;
    let enums = clone_view(py, &views, "pagermaid.enums")?;
    let services = clone_view(py, &views, "pagermaid.services")?;
    let root = clone_view(py, &views, "pagermaid")?;
    root.setattr("listener", &listener)?;
    root.setattr("services", &services)?;
    root.setattr("enums", &enums)?;
    enums.setattr("command", &commands)?;
    commands.setattr(
        "_listener",
        py.import("weakref")?.call_method1("ref", (&listener,))?,
    )?;
    pagermaid_legacy_services::bind_plugin_settings(services.as_any(), live.shared.bind(py), id)?;
    let owner = Bound::new(
        py,
        Owner {
            id: id.to_owned(),
            dialect: old_owner.dialect,
            client: old_owner.client.clone_ref(py),
            services: services.unbind().into_any(),
            commands: commands.unbind(),
            active: old_owner.active.clone_ref(py),
            claims: old_owner.claims.clone_ref(py),
            lock: old_owner.lock.clone_ref(py),
            alias: old_owner.alias.clone_ref(py),
            permission_name: old_owner.permission_name.clone_ref(py),
            messages: old_owner.messages.clone_ref(py),
            hooks: old_owner.hooks.as_ref().map(|h| h.clone_ref(py)),
            facade: runtime.clone().unbind(),
            staging: Some(crate::registration::Staging {
                entries: PyList::empty(py).unbind(),
                callbacks: PyDict::new(py).unbind(),
            }),
            retired: Arc::new(AtomicBool::new(false)),
        },
    )?;
    let helpers = views
        .get_item("pagermaid.static")?
        .unwrap()
        .getattr("_async")?;
    listener.setattr(
        "listener",
        helpers.call_method1("function_adapter", (owner.getattr("listener")?,))?,
    )?;
    if old_owner.dialect == dialect::Dialect::Pyro {
        listener.setattr(
            "raw_listener",
            helpers.call_method1("function_adapter", (owner.getattr("raw_listener")?,))?,
        )?;
    }
    scope(
        py,
        &loader.directory,
        format!(
            "_pagermaid_plugins_{}_{}",
            loader.generation,
            loader.next_scope.fetch_add(1, Ordering::Relaxed)
        ),
        path,
        source,
        PyDict::new(py).unbind(),
        owner.unbind(),
        views,
        true,
    )
}

fn inputs<'py>(
    runtime: &Bound<'py, Facade>,
    id: &str,
) -> PyResult<
    Option<(
        PathBuf,
        Vec<u8>,
        Bound<'py, Scope>,
        Option<Py<PyAny>>,
        Vec<(String, String)>,
    )>,
> {
    let py = runtime.py();
    let live = runtime.borrow();
    if !valid_entry_id(id)
        || live.state.loading()
        || live.state.issue_count() != 0
        || live
            .lifecycle_lock
            .bind(py)
            .call_method0("locked")?
            .is_truthy()?
        || live.dispatcher.pending_cutoff().is_some()
    {
        return Ok(None);
    }
    let loader = live.loader()?;
    let files = entries(&loader.directory)?;
    let Some(path) = files.get(id) else {
        return Ok(None);
    };
    if path.file_name().is_some_and(|n| n == "__init__.py") {
        return Ok(None);
    }
    if fs::metadata(path)?.len() > 128 * 1024 {
        return Ok(None);
    }
    let source = fs::read(path)?;
    if source.len() > 128 * 1024 {
        return Ok(None);
    }
    // Deterministic compile failure is an error, not an unsupported fallback
    // which could run unrelated reload_pre hooks before discovering the error.
    py.import("builtins")?
        .call_method1("compile", (PyBytes::new(py, &source), path, "exec"))?;
    let owners = live.scopes.bind(py);
    let old = owners.get_item(id)?;
    if old.is_some() && live.unload_routes(py, id, false, true)?.is_none() {
        return Ok(None);
    }
    if old.is_none() && live.state.knows(id) && !live.state.retired(id) {
        return Ok(None);
    }
    if files
        .keys()
        .any(|name| name != id && !owners.contains(name).unwrap_or(false))
    {
        return Ok(None);
    }
    let dialect = dialect::settings(&loader.root)?
        .get(id)
        .copied()
        .unwrap_or(dialect::inspect(py, &source, path)?.dialect());
    let profile = crate::unload_profile::classify(py, &source, old.is_some())?;
    let Some(profile) = profile else {
        return Ok(None);
    };
    let mut template = None;
    for (name, item) in owners.iter() {
        let name = name.extract::<String>()?;
        let scope = item.downcast_into::<Scope>()?;
        {
            let peer = scope.borrow();
            if peer
                .entry_path
                .file_name()
                .is_some_and(|n| n == "__init__.py")
                || peer.loaded.bind(py).len() != 2
                || !peer.imported_roots.bind(py).is_empty()
            {
                return Ok(None);
            }
            if name != id
                && !files.get(&name).is_some_and(|file| {
                    file == &peer.entry_path
                        && fs::read(file).is_ok_and(|bytes| bytes == peer.source)
                })
            {
                return Ok(None);
            }
            if peer.owner.borrow(py).dialect == dialect && (old.is_none() || name == id) {
                template = Some(scope.clone());
            }
        }
    }
    let Some(template) = template else {
        return Ok(None);
    };
    Ok(Some((
        path.clone(),
        source,
        template,
        old.map(Bound::unbind),
        profile,
    )))
}

pub(crate) fn prepare_reconcile(
    runtime: &Bound<'_, Facade>,
    id: &str,
) -> PyResult<Option<Py<PyAny>>> {
    let Some((path, source, template, old, profile)) = inputs(runtime, id)? else {
        return Ok(None);
    };
    let py = runtime.py();
    let before = snapshot(&runtime.borrow(), py)?;
    let candidate = stage_scope(runtime, &template, id, path, source)?;
    let result = (|| -> PyResult<Option<serde_json::Value>> {
        let scope = candidate.borrow();
        scope.import_entry(py)?;
        if scope.loaded.bind(py).len() != 2 || !scope.imported_roots.bind(py).is_empty() {
            return Ok(None);
        }
        let owner = scope.owner.borrow(py);
        let staged = owner.staging.as_ref().expect("candidate registry");
        let source: String = py
            .import("json")?
            .call_method1("dumps", (staged.entries.bind(py),))?
            .extract()?;
        let rows: Vec<serde_json::Value> = serde_json::from_str(&source)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let observed: HashSet<_> = rows
            .iter()
            .filter_map(|r| {
                Some((
                    r["command"].as_str()?.to_owned(),
                    r["kind"].as_str()?.to_owned(),
                ))
            })
            .collect();
        if observed != profile.into_iter().collect() || rows.len() != observed.len() {
            return Ok(None);
        }
        let mut after = before.clone();
        let regs = after["registrations"].as_array_mut().unwrap();
        let existing: Vec<_> = regs
            .iter()
            .enumerate()
            .filter_map(|(i, row)| (row["plugin"].as_str() == Some(id)).then_some(i))
            .collect();
        let slot = if let Some(&first) = existing.first() {
            if existing
                .iter()
                .enumerate()
                .any(|(i, old)| *old != first + i)
            {
                return Ok(None);
            }
            first
        } else {
            // A normal cold discovery imports owners in lexical order. Do not
            // guess a slot in a generation whose dynamic history differs.
            if regs
                .windows(2)
                .any(|w| w[0]["plugin"].as_str() > w[1]["plugin"].as_str())
            {
                return Ok(None);
            }
            regs.iter()
                .position(|row| row["plugin"].as_str().is_some_and(|name| name > id))
                .unwrap_or(regs.len())
        };
        regs.retain(|r| r["plugin"].as_str() != Some(id));
        regs.splice(slot..slot, rows);
        Ok(Some(after))
    })();
    match result {
        Ok(Some(after)) => Ok(Some(
            Py::new(
                py,
                ReconcilePlan {
                    runtime: runtime.clone().unbind(),
                    id: id.to_owned(),
                    candidate: candidate.unbind(),
                    before,
                    after,
                    old,
                    committed: false,
                },
            )?
            .into_any(),
        )),
        other => {
            candidate.borrow().owner.borrow_mut(py).staging.take();
            candidate.borrow().cleanup(py)?;
            other.map(|_| None)
        }
    }
}

pub(crate) fn reconcile_snapshot(
    runtime: &Bound<'_, Facade>,
    plan: &Bound<'_, ReconcilePlan>,
) -> PyResult<serde_json::Value> {
    let plan = plan.borrow();
    if plan.committed || !plan.runtime.bind(runtime.py()).is(runtime) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "stale reconcile receipt",
        ));
    }
    Ok(plan.after.clone())
}

/// Refresh only this owner's management cache from a scratch copy of the
/// dialect manager. Existing peer rows and unsaved peer version pins survive.
type CacheRows<'py> = Vec<(
    Bound<'py, PyList>,
    Vec<Bound<'py, PyAny>>,
    Bound<'py, PyDict>,
    Bound<'py, PyDict>,
    Option<Bound<'py, PyAny>>,
)>;
fn management_plan<'py>(runtime: &Bound<'py, Facade>, id: &str) -> PyResult<CacheRows<'py>> {
    let py = runtime.py();
    let live = runtime.borrow();
    let mut result = Vec::new();
    for dialect in ["pyro", "modify"] {
        let Some(views) = live
            .shared
            .bind(py)
            .get_item(format!("_management_views_{dialect}"))?
        else {
            continue;
        };
        let manager = views
            .get_item("pagermaid.common.plugin")?
            .getattr("plugin_manager")?;
        let scratch = py.import("copy")?.call_method1("copy", (&manager,))?;
        for name in ["version_map", "_loaded_versions"] {
            scratch.setattr(
                name,
                manager.getattr(name)?.downcast_into::<PyDict>()?.copy()?,
            )?;
        }
        scratch.call_method0("load_local_plugins")?;
        let local = manager.getattr("plugins")?.downcast_into::<PyList>()?;
        let mut rows = Vec::new();
        for row in local.iter() {
            if !row.getattr("name")?.eq(id)? {
                rows.push(row);
            }
        }
        for row in scratch
            .getattr("plugins")?
            .downcast_into::<PyList>()?
            .iter()
        {
            if row.getattr("name")?.eq(id)? {
                rows.push(row);
            }
        }
        let current = manager.getattr("version_map")?.downcast_into::<PyDict>()?;
        let loaded = manager
            .getattr("_loaded_versions")?
            .downcast_into::<PyDict>()?;
        let version = scratch
            .getattr("version_map")?
            .downcast_into::<PyDict>()?
            .get_item(id)?;
        result.push((local, rows, current, loaded, version));
    }
    Ok(result)
}

pub(crate) fn commit_reconcile(
    runtime: &Bound<'_, Facade>,
    plan: &Bound<'_, ReconcilePlan>,
) -> PyResult<bool> {
    let py = runtime.py();
    let mut plan = plan.borrow_mut();
    if plan.committed
        || !plan.runtime.bind(py).is(runtime)
        || snapshot(&runtime.borrow(), py)? != plan.before
    {
        return Ok(false);
    }
    let Some((path, source, template, old, _)) = inputs(runtime, &plan.id)? else {
        return Ok(false);
    };
    let same = match (&plan.old, &old) {
        (Some(a), Some(b)) => a.bind(py).is(b.bind(py)),
        (None, None) => true,
        _ => false,
    };
    if !same
        || plan.candidate.borrow(py).entry_path != path
        || plan.candidate.borrow(py).source != source
        || plan.candidate.borrow(py).owner.borrow(py).dialect
            != template.borrow().owner.borrow(py).dialect
    {
        return Ok(false);
    }
    let management = management_plan(runtime, &plan.id)?;
    let live = runtime.borrow();
    let system = py
        .import("sys")?
        .getattr("modules")?
        .downcast_into::<PyDict>()?;
    let private = plan.candidate.borrow(py).sys_modules.clone_ref(py);
    for (key, _) in private.bind(py).iter() {
        if system.contains(key)? {
            return Ok(false);
        }
    }
    // From this point an exceptional failure is an uncertain worker, not a
    // declined receipt. The host closes it and the parent restores the files.
    plan.committed = true;
    if let Some(old) = &old {
        let rows = live.entries.bind(py);
        for index in (0..rows.len()).rev() {
            let row = rows.get_item(index)?;
            if row.get_item("plugin")?.eq(&plan.id)? {
                live.callbacks.bind(py).set_item(
                    (row.get_item("plugin")?, row.get_item("handler")?),
                    py.None(),
                )?;
                rows.del_item(index)?;
            }
        }
        cleanup_unloaded(old.bind(py))?;
    }
    {
        let candidate = plan.candidate.bind(py);
        let mut scope = candidate.borrow_mut();
        let capture = scope
            .owner
            .borrow_mut(py)
            .staging
            .take()
            .expect("candidate registry");
        for (key, value) in capture.callbacks.bind(py).iter() {
            live.callbacks.bind(py).set_item(key, value)?;
        }
        let slot = plan.after["registrations"]
            .as_array()
            .unwrap()
            .iter()
            .position(|row| row["plugin"].as_str() == Some(plan.id.as_str()))
            .expect("prepared rows");
        for (offset, row) in capture.entries.bind(py).iter().enumerate() {
            live.entries.bind(py).insert(slot + offset, row)?;
        }
        for (key, value) in private.bind(py).iter() {
            system.set_item(key, value)?;
        }
        scope.sys_modules = system.unbind();
        scope.state = live.state.clone();
        scope.staged = false;
        scope.owners = live.scopes.clone_ref(py);
        live.scopes.bind(py).set_item(&plan.id, candidate)?;
    }
    live.state.activate_fresh(&plan.id);
    let active = live.active_plugins(py)?;
    if !active.contains(&plan.id)? {
        active.append(&plan.id)?;
    }
    for (list, rows, current, loaded, version) in management {
        list.call_method0("clear")?;
        for row in rows {
            list.append(row)?;
        }
        for dict in [current, loaded] {
            if let Some(version) = &version {
                dict.set_item(&plan.id, version)?;
            } else if dict.contains(&plan.id)? {
                dict.del_item(&plan.id)?;
            }
        }
    }
    Ok(true)
}

/// A complete candidate registry; private modules are not visible until commit.
#[pyclass]
pub(crate) struct GlobalReconcilePlan {
    runtime: Py<Facade>,
    old: Vec<(String, Py<Scope>)>,
    candidates: Vec<(String, Py<Scope>)>,
    before: serde_json::Value,
    after: serde_json::Value,
    committed: bool,
}

impl Drop for GlobalReconcilePlan {
    fn drop(&mut self) {
        if !self.committed {
            Python::with_gil(|py| {
                for (_, candidate) in &self.candidates {
                    let scope = candidate.borrow(py);
                    scope
                        .owner
                        .borrow(py)
                        .retired
                        .store(true, Ordering::Relaxed);
                    scope.owner.borrow_mut(py).staging.take();
                    let _ = scope.cleanup(py);
                }
            });
        }
    }
}

type AllInput<'py> = (
    Vec<(String, Bound<'py, Scope>)>,
    Vec<(
        String,
        PathBuf,
        Vec<u8>,
        Bound<'py, Scope>,
        Vec<(String, String)>,
    )>,
);

fn all_inputs<'py>(runtime: &Bound<'py, Facade>) -> PyResult<Option<AllInput<'py>>> {
    let py = runtime.py();
    let live = runtime.borrow();
    if live.state.loading()
        || live.state.issue_count() != 0
        || live
            .lifecycle_lock
            .bind(py)
            .call_method0("locked")?
            .is_truthy()?
        || live.dispatcher.pending_cutoff().is_some()
    {
        return Ok(None);
    }
    // Even a lifetime-passive plugin can coexist with manually registered
    // framework hooks. Only the framework's built-in restart hooks (which a
    // normal reload doesn't execute) and empty lifecycle sets are supported.
    let shared = live.shared.bind(py);
    let scheduler = shared
        .get_item("scheduler")?
        .ok_or_else(|| missing("scheduler"))?;
    let jobs = scheduler.call_method0("get_jobs")?;
    let mut old = Vec::new();
    let mut expected = BTreeMap::new();
    let mut templates = BTreeMap::new();
    for (name, item) in live.scopes.bind(py).iter() {
        let name: String = name.extract()?;
        let scope = item.downcast_into::<Scope>()?;
        {
            let item = scope.borrow();
            let owner = item.owner.borrow(py);
            if live.state.escaped(&name)
                || live.state.retired(&name)
                || item
                    .entry_path
                    .file_name()
                    .is_some_and(|n| n == "__init__.py")
                || item.loaded.bind(py).len() != 2
                || !item.imported_roots.bind(py).is_empty()
            {
                return Ok(None);
            }
            let Some(profile) = crate::unload_profile::classify(py, &item.source, false)? else {
                return Ok(None);
            };
            let static_module = item.views.bind(py).get_item("pagermaid.static")?.unwrap();
            let hooks = static_module.getattr("hook_functions")?;
            // Keep only the framework's own context-cleanup cron, identified
            // by both its ID and real callable, never a plugin's look-alike.
            for job in jobs.try_iter()? {
                let job = job?;
                if !job.getattr("id")?.eq("reload.clear_read_context")?
                    || !job
                        .getattr("func")?
                        .is(&static_module.getattr("_clear_read_context")?)
                {
                    return Ok(None);
                }
            }
            if jobs.len()? != 1 {
                return Ok(None);
            }
            for phase in [
                "command_pre",
                "command_post",
                "process_error",
                "load_plugins_finished",
                "reload_pre",
            ] {
                if hooks.get_item(phase)?.len()? != 0 {
                    return Ok(None);
                }
            }
            let framework = static_module.getattr("_restart_hooks")?;
            for (phase, index) in [("startup", 1), ("shutdown", 2)] {
                let set = hooks.get_item(phase)?;
                if set.len()? != 1 || !set.contains(framework.get_item(index)?)? {
                    return Ok(None);
                }
            }
            expected.insert(name.clone(), profile);
            templates.insert(owner.dialect.name(), scope.clone());
        }
        old.push((name, scope));
    }
    if old.is_empty() || !live.globally_passive_routes(py, &expected)? {
        return Ok(None);
    }
    let loader = live.loader()?;
    if !loader.global_config_unchanged()? {
        return Ok(None);
    }
    let files = entries(&loader.directory)?;
    let settings = dialect::settings(&loader.root)?;
    let mut next = Vec::new();
    let mut dialects = HashSet::new();
    for (id, path) in files {
        if path.file_name().is_some_and(|n| n == "__init__.py")
            || fs::metadata(&path)?.len() > 64 * 1024
        {
            return Ok(None);
        }
        let source = fs::read(&path)?;
        if source.len() > 64 * 1024 {
            return Ok(None);
        }
        py.import("builtins")?
            .call_method1("compile", (PyBytes::new(py, &source), &path, "exec"))?;
        let Some(profile) = crate::unload_profile::classify(py, &source, false)? else {
            return Ok(None);
        };
        let dialect = settings
            .get(&id)
            .copied()
            .unwrap_or(dialect::inspect(py, &source, &path)?.dialect());
        let Some(template) = templates.get(dialect.name()) else {
            return Ok(None);
        };
        dialects.insert(dialect.name());
        next.push((id, path, source, template.clone(), profile));
    }
    // Releasing/initializing a shared dialect changes framework hooks and SDK
    // bindings. Let the cold path own those topology changes.
    if dialects.len() != templates.len() {
        return Ok(None);
    }
    Ok(Some((old, next)))
}

pub(crate) fn prepare_reconcile_all(runtime: &Bound<'_, Facade>) -> PyResult<Option<Py<PyAny>>> {
    let py = runtime.py();
    let Some((old, inputs)) = all_inputs(runtime)? else {
        return Ok(None);
    };
    let before = snapshot(&runtime.borrow(), py)?;
    let mut plan = GlobalReconcilePlan {
        runtime: runtime.clone().unbind(),
        old: old
            .into_iter()
            .map(|(id, scope)| (id, scope.unbind()))
            .collect(),
        candidates: Vec::new(),
        before: before.clone(),
        after: before,
        committed: false,
    };
    let mut all_rows = Vec::new();
    for (id, path, source, template, profile) in inputs {
        let candidate = stage_scope(runtime, &template, &id, path, source)?;
        // Own candidate before any fallible import: Drop cleans failed/abandoned plans.
        plan.candidates.push((id, candidate.clone().unbind()));
        let scope = candidate.borrow();
        scope.import_entry(py)?;
        if scope.loaded.bind(py).len() != 2 || !scope.imported_roots.bind(py).is_empty() {
            return Ok(None);
        }
        let owner = scope.owner.borrow(py);
        let staged = owner.staging.as_ref().expect("candidate registry");
        let encoded: String = py
            .import("json")?
            .call_method1("dumps", (staged.entries.bind(py),))?
            .extract()?;
        let rows: Vec<serde_json::Value> = serde_json::from_str(&encoded)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;
        let seen: HashSet<_> = rows
            .iter()
            .filter_map(|r| {
                Some((
                    r["command"].as_str()?.to_owned(),
                    r["kind"].as_str()?.to_owned(),
                ))
            })
            .collect();
        if seen != profile.into_iter().collect() || seen.len() != rows.len() {
            return Ok(None);
        }
        all_rows.extend(rows);
    }
    plan.after["registrations"] = serde_json::Value::Array(all_rows);
    Ok(Some(Py::new(py, plan)?.into_any()))
}

pub(crate) fn reconcile_all_snapshot(
    runtime: &Bound<'_, Facade>,
    plan: &Bound<'_, GlobalReconcilePlan>,
) -> PyResult<serde_json::Value> {
    let plan = plan.borrow();
    if plan.committed || !plan.runtime.bind(runtime.py()).is(runtime) {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "stale global reconcile receipt",
        ));
    }
    Ok(plan.after.clone())
}

pub(crate) fn commit_reconcile_all(
    runtime: &Bound<'_, Facade>,
    plan: &Bound<'_, GlobalReconcilePlan>,
) -> PyResult<bool> {
    let py = runtime.py();
    let mut plan = plan.borrow_mut();
    if plan.committed
        || !plan.runtime.bind(py).is(runtime)
        || snapshot(&runtime.borrow(), py)? != plan.before
    {
        return Ok(false);
    }
    let Some((old, inputs)) = all_inputs(runtime)? else {
        return Ok(false);
    };
    if old.len() != plan.old.len() || inputs.len() != plan.candidates.len() {
        return Ok(false);
    }
    for ((id, scope), (prior_id, prior)) in old.iter().zip(&plan.old) {
        if id != prior_id || !scope.is(prior.bind(py)) {
            return Ok(false);
        }
    }
    let system = py
        .import("sys")?
        .getattr("modules")?
        .downcast_into::<PyDict>()?;
    for ((id, path, source, template, _), (candidate_id, candidate)) in
        inputs.iter().zip(&plan.candidates)
    {
        let scope = candidate.borrow(py);
        if id != candidate_id
            || *path != scope.entry_path
            || *source != scope.source
            || template.borrow().owner.borrow(py).dialect != scope.owner.borrow(py).dialect
        {
            return Ok(false);
        }
        for (key, _) in scope.sys_modules.bind(py).iter() {
            if system.contains(key)? {
                return Ok(false);
            }
        }
    }
    let live = runtime.borrow();
    // Refresh legitimate shared plugin-manager listings from a scratch copy
    // before the irreversible commit. Preserve manager object identities.
    let mut management = Vec::new();
    for dialect in ["pyro", "modify"] {
        if let Some(views) = live
            .shared
            .bind(py)
            .get_item(format!("_management_views_{dialect}"))?
        {
            let manager = views
                .get_item("pagermaid.common.plugin")?
                .getattr("plugin_manager")?;
            let scratch = py.import("copy")?.call_method1("copy", (&manager,))?;
            for name in ["version_map", "_loaded_versions"] {
                scratch.setattr(
                    name,
                    manager.getattr(name)?.downcast_into::<PyDict>()?.copy()?,
                )?;
            }
            scratch.call_method0("load_local_plugins")?;
            management.push((manager, scratch));
        }
    }
    // A fault after this barrier poisons the worker; never return a false
    // receipt after changing any live callback or manager state.
    plan.committed = true;
    for row in live.entries.bind(py) {
        live.callbacks.bind(py).set_item(
            (row.get_item("plugin")?, row.get_item("handler")?),
            py.None(),
        )?;
    }
    live.entries.bind(py).call_method0("clear")?;
    for (id, scope) in &old {
        live.state.retire(id);
        cleanup_unloaded(scope.as_any())?;
    }
    let active = live.active_plugins(py)?;
    active.call_method0("clear")?;
    for (id, candidate) in &plan.candidates {
        let mut scope = candidate.borrow_mut(py);
        let capture = scope
            .owner
            .borrow_mut(py)
            .staging
            .take()
            .expect("candidate registry");
        for (key, value) in capture.callbacks.bind(py).iter() {
            live.callbacks.bind(py).set_item(key, value)?;
        }
        for row in capture.entries.bind(py) {
            live.entries.bind(py).append(row)?;
        }
        for (key, value) in scope.sys_modules.bind(py).iter() {
            system.set_item(key, value)?;
        }
        scope.sys_modules = system.clone().unbind();
        scope.state = live.state.clone();
        scope.staged = false;
        scope.owners = live.scopes.clone_ref(py);
        live.scopes.bind(py).set_item(id, candidate.bind(py))?;
        live.state.activate_fresh(id);
        active.append(id)?;
    }
    for (manager, scratch) in management {
        let old = manager.getattr("plugins")?;
        old.call_method0("clear")?;
        old.call_method1("extend", (scratch.getattr("plugins")?,))?;
        for name in ["version_map", "_loaded_versions"] {
            let old = manager.getattr(name)?;
            old.call_method0("clear")?;
            old.call_method1("update", (scratch.getattr(name)?,))?;
        }
    }
    Ok(true)
}
