use super::*;
use std::collections::BTreeSet;

fn bare(id: i64) -> Option<i64> {
    let n = id.checked_neg()?.checked_abs()?;
    if n == 0 {
        return None;
    }
    Some(if id < 0 && n > 1_000_000_000_000 {
        n - 1_000_000_000_000
    } else {
        n
    })
}
#[pyfunction(pass_module)]
fn get_subs(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<Vec<i64>> {
    let _ = this;
    instance(module)?
        .services()?
        .ignored_groups()
        .map_err(service_error)
}
#[pyfunction(pass_module)]
fn check_id(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>, uid: i64) -> PyResult<bool> {
    let rows = get_subs(module, this)?;
    Ok(rows.contains(&uid) || (uid < 0 && bare(uid).is_some_and(|n| rows.contains(&n))))
}
#[pyfunction(pass_module)]
fn clear_subs(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>) -> PyResult<()> {
    let _ = this;
    instance(module)?
        .services()?
        .clear_ignored_groups()
        .map_err(service_error)
}
fn change(module: &Bound<'_, PyModule>, uid: i64, enabled: bool) -> PyResult<()> {
    instance(module)?
        .services()?
        .set_group_ignored(uid, enabled)
        .map_err(service_error)
}
#[pyfunction(pass_module)]
fn add_id(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>, uid: i64) -> PyResult<bool> {
    if check_id(module, this, uid)? {
        return Ok(false);
    }
    change(module, uid, true)?;
    Ok(true)
}
#[pyfunction(pass_module)]
fn del_id(module: &Bound<'_, PyModule>, this: &Bound<'_, PyAny>, uid: i64) -> PyResult<bool> {
    if !check_id(module, this, uid)? {
        return Ok(false);
    }
    change(module, uid, false)?;
    Ok(true)
}

#[pyfunction]
fn to_dict<'py>(entity: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
    let row = PyDict::new(entity.py());
    if entity.is_truthy()? {
        row.set_item("id", entity.getattr("id")?)?;
        row.set_item("title", entity.getattr("title")?)?;
        row.set_item("type", entity.get_type().name()?)?;
    }
    Ok(row)
}
#[pyfunction(pass_module)]
fn extract_groups<'py>(
    module: &Bound<'py, PyModule>,
    dialogs: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let py = module.py();
    let output = PyList::empty(py);
    if module.getattr("_dialect")?.extract::<String>()? == "modify" {
        let types = py.import("telethon.tl.types")?;
        for dialog in dialogs.try_iter()? {
            let entity = dialog?.getattr("entity")?;
            let ty = entity.get_type();
            if ty.is(&types.getattr("Chat")?)
                || (ty.is(&types.getattr("Channel")?)
                    && !entity.getattr("broadcast")?.is_truthy()?)
            {
                output.append(to_dict(&entity)?)?;
            }
        }
    } else {
        let ty = py.import("pyrogram.enums")?.getattr("ChatType")?;
        for dialog in dialogs.try_iter()? {
            let chat = dialog?.getattr("chat")?;
            if !chat.is_none()
                && (chat.getattr("type")?.eq(ty.getattr("GROUP")?)?
                    || chat.getattr("type")?.eq(ty.getattr("SUPERGROUP")?)?)
            {
                output.append(py.import("json")?.call_method1("loads", (chat.str()?,))?)?;
            }
        }
    }
    Ok(output)
}
#[pyfunction]
fn unavailable<'py>(_error: &Bound<'py, PyAny>) -> Bound<'py, PyList> {
    PyList::empty(_error.py())
}

#[pyfunction(pass_module)]
fn get_group_list<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let bot = module.getattr("bot")?;
    let glue = module.getattr("_async")?;
    let pending = if bot.hasattr("get_dialogs_list")? {
        bot.call_method0("get_dialogs_list")?
    } else {
        let method = if module.getattr("_dialect")?.extract::<String>()? == "modify" {
            "iter_dialogs"
        } else {
            "get_dialogs"
        };
        glue.call_method1("collect", (bot.call_method0(method)?,))?
    };
    glue.call_method1(
        "then",
        (
            pending,
            wrap_pyfunction!(extract_groups, module)?,
            wrap_pyfunction!(unavailable, py)?,
        ),
    )
}

#[pyfunction(pass_module)]
fn set_known(
    module: &Bound<'_, PyModule>,
    uid: i64,
    enabled: bool,
    groups: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let mut matching = BTreeSet::new();
    for id in instance(module)?
        .services()?
        .ignored_groups()
        .map_err(service_error)?
    {
        if id < 0 && bare(id) == Some(uid) {
            matching.insert(id);
        }
    }
    for row in groups.try_iter()? {
        let row = row?;
        let id = row.get_item("id")?.extract::<i64>()?;
        let marked = if id > 0 && row.get_item("type")?.extract::<String>()? == "Channel" {
            (-1_000_000_000_000i64)
                .checked_sub(id)
                .ok_or_else(|| PyValueError::new_err("group ID out of range"))?
        } else if id > 0 {
            -id
        } else {
            id
        };
        if bare(marked) == Some(uid) {
            matching.insert(marked);
        }
    }
    if matching.len() > 1 {
        return Err(PyValueError::new_err(
            "ambiguous group ID; use the signed chat ID",
        ));
    }
    change(module, matching.into_iter().next().unwrap_or(uid), enabled)
}

#[pyfunction(pass_module)]
fn set_status<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
    uid: i64,
    enabled: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let _ = this;
    let py = module.py();
    if uid <= 0 {
        change(module, uid, enabled)?;
        return Ok(py.None().into_bound(py));
    }
    let next = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(set_known, module)?, uid, enabled),
    )?;
    module
        .getattr("_async")?
        .call_method1("then", (module.call_method0("get_group_list")?, next))
}

pub(super) fn install(module: &Bound<'_, PyModule>, modules: &Bound<'_, PyDict>) -> PyResult<()> {
    let py = module.py();
    module.setattr("bot", item(modules, "pagermaid.services")?.getattr("bot")?)?;
    let base = item(modules, "pagermaid.utils")?.getattr("Sub")?;
    module.setattr("Sub", &base)?;
    let attrs = PyDict::new(py);
    attrs.set_item("__module__", module.name()?)?;
    let ty = class(py, "_IgnoredGroups", &base, &attrs)?;
    macro_rules! add {
        ($f:ident,$k:ident) => {
            bind(
                module,
                &ty,
                stringify!($f),
                wrap_pyfunction!($f, module)?,
                Call::$k,
            )?
        };
    }
    add!(get_subs, Method);
    add!(check_id, Method);
    add!(clear_subs, Method);
    add!(add_id, Method);
    add!(del_id, Method);
    add!(set_status, Async);
    module.setattr("_IgnoredGroups", &ty)?;
    module.setattr("ignore_groups_manager", ty.call1(("ignore_groups",))?)?;
    bind(
        module,
        module.as_any(),
        "get_group_list",
        wrap_pyfunction!(get_group_list, module)?,
        Call::Async,
    )?;
    if module.getattr("_dialect")?.extract::<String>()? == "modify" {
        bind(
            module,
            module.as_any(),
            "to_dict",
            wrap_pyfunction!(to_dict, py)?,
            Call::Method,
        )?;
    }
    Ok(())
}
