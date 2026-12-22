use crate::{class, function_exports, new_module, set_annotated_init};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyDict, PyList, PyModule, PyString},
};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

#[pyfunction(name = "__init__", text_signature = "(self, name)")]
fn initialize(instance: &Bound<'_, PyAny>, name: &Bound<'_, PyAny>) -> PyResult<()> {
    // str is an annotation. Let the supplied object perform the same string
    // operations as the legacy constructor, including raising its own errors.
    let py = instance.py();
    let starts_with_dash = || name.call_method1("startswith", ("-",))?.is_truthy();
    let permission = if starts_with_dash()? {
        let tail = py
            .import("builtins")?
            .call_method1("slice", (1, py.None()))?;
        name.get_item(tail)?
    } else {
        name.clone()
    };
    instance.setattr("name", permission)?;
    let parts = || instance.getattr("name")?.call_method1("split", (".",));
    instance.setattr("root", parts()?.get_item(0)?)?;
    let sub = if parts()?.len()? > 1 {
        parts()?.get_item(1)?
    } else {
        PyString::new(py, "").into_any()
    };
    instance.setattr("sub", sub)?;
    instance.setattr("enable", !starts_with_dash()?)?;
    instance.setattr(
        "act",
        if instance.getattr("enable")?.is_truthy()? {
            "access"
        } else {
            "ejection"
        },
    )
}

#[pyfunction(pass_module)]
fn parse_pen<'py>(
    module: &Bound<'py, PyModule>,
    pen: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let py = module.py();
    let name: String = pen.getattr("name")?.extract()?;
    if name.matches('*').count() != 1 {
        return Err(PyValueError::new_err("Invalid permission format"));
    }
    let root: String = pen.getattr("root")?.extract()?;
    if !matches!(
        root.as_str(),
        "modules" | "system" | "plugins" | "plugins_root"
    ) {
        return Err(PyValueError::new_err("Wildcard not allowed in root name"));
    }
    let sub: String = pen.getattr("sub")?.extract()?;
    let pattern = py
        .import("re")?
        .call_method1("compile", (sub.replace('*', r"([\s\S]*)"),))?;
    let matches = PyList::empty(py);
    for entry in module.getattr("all_permissions")?.try_iter()? {
        let entry = entry?;
        if entry.getattr("root")?.eq(&root)?
            && !pattern
                .call_method1("search", (entry.getattr("sub")?,))?
                .is_none()
            && !matches.contains(&entry)?
        {
            matches.append(entry)?;
        }
    }
    if matches.is_empty() {
        return Err(PyValueError::new_err("No permission found"));
    }
    Ok(matches)
}

fn locked<T>(module: &Bound<'_, PyModule>, f: impl FnOnce() -> PyResult<T>) -> PyResult<T> {
    let lock = module.getattr("_policy_lock")?;
    lock.call_method0("acquire")?;
    let result = f();
    lock.call_method0("release")?;
    result
}

fn refresh(module: &Bound<'_, PyModule>, policy: &[u8]) -> PyResult<()> {
    if module.getattr("_policy")?.extract::<&[u8]>()? != policy {
        module.getattr("permissions")?.call_method0("load_policy")?;
        module.setattr("_policy", PyBytes::new(module.py(), policy))?;
    }
    Ok(())
}

#[pyfunction(pass_module)]
fn enforce_permission(
    module: &Bound<'_, PyModule>,
    user: &Bound<'_, PyAny>,
    permission: &str,
) -> PyResult<bool> {
    let parts: Vec<_> = permission.split('.').collect();
    if parts.len() != 2 {
        return Err(PyValueError::new_err("Invalid permission format"));
    }
    locked(module, || {
        let path: PathBuf = module.getattr("_policy_path")?.extract()?;
        refresh(module, &fs::read(path)?)?;
        let subject = user.str()?;
        let enforcer = module.getattr("permissions")?;
        let check = |name: &str, act: &str| {
            enforcer
                .call_method1("enforce", (&subject, name, act))?
                .is_truthy()
        };
        Ok((check(parts[0], "access")? || check(permission, "access")?)
            && !check(permission, "ejection")?)
    })
}

fn field(value: &str) -> PyResult<()> {
    if value.is_empty()
        || value.trim() != value
        || value.contains([',', '#'])
        || value.chars().any(char::is_control)
    {
        return Err(PyValueError::new_err("Invalid Casbin policy field"));
    }
    Ok(())
}

fn update(
    module: &Bound<'_, PyModule>,
    change: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<()>,
) -> PyResult<()> {
    let py = module.py();
    let path: PathBuf = module.getattr("_policy_path")?.extract()?;
    let folder = path
        .parent()
        .ok_or_else(|| PyValueError::new_err("expected a policy file path"))?;
    locked(module, || {
        // The native policy service takes the same SQLite writer lock before
        // publishing or adopting the CSV mirror.
        let db = py
            .allow_threads(|| -> anyhow::Result<rusqlite::Connection> {
                let db = pagermaid_sqlite::open(folder.join("data.sqlite"))?;
                db.busy_timeout(std::time::Duration::from_secs(10))?;
                db.execute_batch("PRAGMA trusted_schema=OFF; BEGIN IMMEDIATE")?;
                Ok(db)
            })
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        let enforcer = module.getattr("permissions")?;
        let result = (|| -> PyResult<()> {
            let before = fs::read(&path)?;
            refresh(module, &before)?;
            change(&enforcer)?;
            // Casbin reads UTF-8 on every platform. Its default writer uses
            // the locale encoding, which can differ on Windows.
            let rules = enforcer
                .getattr("model")?
                .getattr("model")?
                .downcast_into::<PyDict>()?;
            let mut lines = Vec::new();
            for section in ["p", "g"] {
                if let Some(assertions) = rules.get_item(section)? {
                    for (kind, assertion) in assertions.downcast::<PyDict>()?.iter() {
                        let kind = kind.extract::<String>()?;
                        for rule in assertion.getattr("policy")?.try_iter()? {
                            let fields = rule?.extract::<Vec<String>>()?;
                            lines.push(format!("{kind}, {}", fields.join(", ")));
                        }
                    }
                }
            }
            let contents = lines.join("\n").into_bytes();
            let mut temp = tempfile::NamedTempFile::new_in(folder)?;
            temp.write_all(&contents)?;
            if fs::read(&path)? != before {
                return Err(PyRuntimeError::new_err(
                    "policy changed while applying the edit",
                ));
            }
            temp.as_file().sync_all()?;
            temp.persist(&path).map_err(|e| e.error)?;
            module.setattr("_policy", PyBytes::new(py, &contents))?;
            Ok(())
        })();
        let recovery = if result.is_err() {
            enforcer.call_method0("load_policy").map(|_| ())
        } else {
            Ok(())
        };
        drop(db); // Release the writer lock. This transaction never modifies the DB.
        recovery?;
        result
    })
}

fn permission_change(
    module: &Bound<'_, PyModule>,
    subject: &str,
    permission: &Bound<'_, PyAny>,
    add: bool,
) -> PyResult<()> {
    field(subject)?;
    let name: String = permission.getattr("name")?.extract()?;
    let act: String = permission.getattr("act")?.extract()?;
    if !matches!(act.as_str(), "access" | "ejection") {
        return Err(PyValueError::new_err("Unknown permission action"));
    }
    let names = if name.contains('*') {
        parse_pen(module, permission)?
            .iter()
            .map(|entry| entry.getattr("name")?.extract())
            .collect::<PyResult<Vec<String>>>()?
    } else {
        vec![name]
    };
    for name in &names {
        field(name)?;
    }
    update(module, |enforcer| {
        for name in names {
            enforcer.call_method1(
                if add { "add_policy" } else { "remove_policy" },
                (subject, name, &act, "allow"),
            )?;
        }
        Ok(())
    })
}

#[pyfunction(pass_module)]
fn add_permission_for_group(
    module: &Bound<'_, PyModule>,
    group: &str,
    permission: &Bound<'_, PyAny>,
) -> PyResult<()> {
    permission_change(module, group, permission, true)
}
#[pyfunction(pass_module)]
fn remove_permission_for_group(
    module: &Bound<'_, PyModule>,
    group: &str,
    permission: &Bound<'_, PyAny>,
) -> PyResult<()> {
    permission_change(module, group, permission, false)
}
#[pyfunction(pass_module)]
fn add_permission_for_user(
    module: &Bound<'_, PyModule>,
    user: &str,
    permission: &Bound<'_, PyAny>,
) -> PyResult<()> {
    permission_change(module, user, permission, true)
}
#[pyfunction(pass_module)]
fn remove_permission_for_user(
    module: &Bound<'_, PyModule>,
    user: &str,
    permission: &Bound<'_, PyAny>,
) -> PyResult<()> {
    permission_change(module, user, permission, false)
}

#[pyfunction(pass_module)]
fn add_user_to_group(module: &Bound<'_, PyModule>, user: &str, group: &str) -> PyResult<()> {
    field(user)?;
    field(group)?;
    update(module, |e| {
        e.call_method1("add_role_for_user", (user, group))?;
        Ok(())
    })
}

#[pyfunction(pass_module)]
fn remove_user_from_group(module: &Bound<'_, PyModule>, user: &str, group: &str) -> PyResult<()> {
    field(user)?;
    field(group)?;
    update(module, |e| {
        e.call_method1("delete_role_for_user", (user, group))?;
        Ok(())
    })
}

#[pyfunction(pass_module)]
fn rename_group(module: &Bound<'_, PyModule>, old_group: &str, new_group: &str) -> PyResult<()> {
    field(old_group)?;
    field(new_group)?;
    if old_group == new_group {
        return Ok(());
    }
    update(module, |e| {
        let memberships: Vec<[String; 2]> = e.call_method0("get_grouping_policy")?.extract()?;
        for [subject, role] in memberships {
            if subject == old_group || role == old_group {
                e.call_method1("delete_role_for_user", (&subject, &role))?;
                e.call_method1(
                    "add_role_for_user",
                    (
                        if subject == old_group {
                            new_group
                        } else {
                            &subject
                        },
                        if role == old_group { new_group } else { &role },
                    ),
                )?;
            }
        }
        let policies: Vec<[String; 4]> = e
            .call_method1("get_filtered_policy", (0, old_group))?
            .extract()?;
        for [_, permission, action, effect] in policies {
            e.call_method1("remove_policy", (old_group, &permission, &action, &effect))?;
            e.call_method1("add_policy", (new_group, permission, action, effect))?;
        }
        Ok(())
    })
}

pub(crate) fn module<'py>(
    py: Python<'py>,
    root: &Path,
    glue: &Bound<'py, PyAny>,
    all_permissions: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyModule>> {
    let module = new_module(py, "pagermaid.group_manager")?;
    let path = root.join("data/gm_policy.csv");
    if !path.exists() {
        let mut fresh = tempfile::NamedTempFile::new_in(root.join("data"))?;
        fresh.write_all(include_bytes!("../../../pagermaid/assets/gm_policy.csv"))?;
        match fresh.persist_noclobber(&path) {
            Ok(_) => (),
            Err(err) if err.error.kind() == ErrorKind::AlreadyExists => (),
            Err(err) => return Err(err.error.into()),
        }
    }
    module.setattr("_policy", PyBytes::new(py, &fs::read(&path)?))?;
    module.setattr("_policy_path", &path)?;
    module.setattr(
        "_policy_lock",
        py.import("threading")?.call_method0("RLock")?,
    )?;
    let casbin = py.import("casbin")?;
    let model = casbin.call_method0("Model")?;
    let model_path = root.join("pagermaid/assets/gm_model.conf");
    let content = if model_path.is_file() {
        fs::read_to_string(model_path)?
    } else {
        include_str!("../../../pagermaid/assets/gm_model.conf").to_owned()
    };
    model.call_method1("load_model_from_text", (content,))?;
    let adapter = py
        .import("casbin.persist")?
        .call_method1("FileAdapter", (path,))?;
    module.setattr(
        "permissions",
        casbin.call_method1("Enforcer", (model, adapter))?,
    )?;
    module.setattr("all_permissions", all_permissions)?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", "pagermaid.group_manager")?;
    let permission = class(
        py,
        "Permission",
        &py.import("builtins")?.getattr("object")?,
        &attrs,
    )?;
    set_annotated_init(
        &permission,
        glue,
        wrap_pyfunction!(initialize, py)?.as_any(),
        ("name", py.get_type::<PyString>().as_any()),
    )?;
    module.setattr("Permission", permission)?;
    for f in [
        wrap_pyfunction!(enforce_permission, &module)?,
        wrap_pyfunction!(parse_pen, &module)?,
        wrap_pyfunction!(add_user_to_group, &module)?,
        wrap_pyfunction!(remove_user_from_group, &module)?,
        wrap_pyfunction!(add_permission_for_user, &module)?,
        wrap_pyfunction!(remove_permission_for_user, &module)?,
        wrap_pyfunction!(add_permission_for_group, &module)?,
        wrap_pyfunction!(remove_permission_for_group, &module)?,
        wrap_pyfunction!(rename_group, &module)?,
    ] {
        let name = f.getattr("__name__")?.extract::<String>()?;
        module.add_function(f)?;
        function_exports(&module, glue, &[&name])?;
    }
    Ok(module)
}
