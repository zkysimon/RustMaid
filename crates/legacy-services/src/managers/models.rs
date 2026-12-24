//! Historical records are genuine Pydantic models from the Python plugin worker bundle.
use super::*;

pub(super) fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || name.trim() != name
        || name.eq_ignore_ascii_case("__init__")
        || name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[pyfunction(pass_module)]
fn validate_record<'py>(
    module: &Bound<'py, PyModule>,
    this: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    if let Ok(name) = this.getattr("name") {
        if !valid_name(&name.extract::<String>()?) {
            return Err(PyValueError::new_err("expected a portable plugin filename"));
        }
        if !this.hasattr("_source")? {
            this.setattr("_source", py.None())?;
            this.setattr("_dialect", py.None())?;
        }
    }
    for key in ["url", "remote_source"] {
        if let Ok(value) = this.getattr(key) {
            let url = value.extract::<String>()?;
            let source = remotes::source(&url, remotes::inferred(&url))?;
            this.setattr(key, source.url())?;
            if key == "remote_source" && this.getattr("dialect")?.is_none() {
                this.setattr("dialect", source.dialect.as_str())?;
            }
        }
    }
    Ok(this.clone())
}

#[pyfunction]
fn public_name(this: &Bound<'_, PyAny>, value: String) -> PyResult<String> {
    let catalog = this.getattr("catalog_name")?.extract::<String>()?;
    Ok(if catalog.is_empty() { value } else { catalog })
}

pub(super) fn fields<'py>(
    module: &Bound<'py, PyModule>,
    name: &str,
    base: Option<&Bound<'py, PyAny>>,
    definitions: &[(&str, &str, Option<&str>)],
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let pydantic = py.import("pydantic")?;
    let builtins = py.import("builtins")?;
    let typing = py.import("typing")?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("__module__", module.name()?)?;
    if let Some(base) = base {
        kwargs.set_item("__base__", base)?;
    }
    let validators = PyDict::new(py);
    if matches!(name, "LocalPlugin" | "RemotePlugin" | "PluginRemote") {
        let opts = PyDict::new(py);
        opts.set_item("mode", "after")?;
        let validate = pydantic.call_method("model_validator", (), Some(&opts))?;
        let callback = wrapper(
            module,
            "validate_record",
            wrap_pyfunction!(validate_record, module)?,
            Call::Method,
        )?;
        validators.set_item("_validate_record", validate.call1((callback,))?)?;
    }
    if name == "RemotePlugin" {
        let serialize = pydantic.call_method1("field_serializer", ("name",))?;
        validators.set_item(
            "_public_name",
            serialize.call1((wrapper(
                module,
                "public_name",
                wrap_pyfunction!(public_name, py)?,
                Call::Method,
            )?,))?,
        )?;
    }
    kwargs.set_item("__validators__", validators)?;
    for &(key, tag, default) in definitions {
        let ty = if tag == "number" {
            typing
                .getattr("Optional")?
                .get_item(builtins.getattr("float")?)?
        } else {
            builtins.getattr(tag)?
        };
        let field = if key == "des_short" {
            let opts = PyDict::new(py);
            opts.set_item("default", "")?;
            opts.set_item(
                "validation_alias",
                pydantic.call_method1("AliasChoices", ("des_short", "des-short"))?,
            )?;
            pydantic.call_method("Field", (), Some(&opts))?
        } else if let Some(value) = default {
            if tag == "bool" {
                (value == "true").into_pyobject(py)?.to_owned().into_any()
            } else {
                value.into_pyobject(py)?.into_any()
            }
        } else {
            py.Ellipsis().into_bound(py)
        };
        kwargs.set_item(key, (ty, field))?;
    }
    let extended = matches!(name, "PluginRemote" | "RemotePlugin");
    if extended {
        let dialect = typing.getattr("Literal")?.get_item(("pyro", "modify"))?;
        kwargs.set_item(
            "dialect",
            (typing.getattr("Optional")?.get_item(dialect)?, py.None()),
        )?;
        if name == "RemotePlugin" {
            kwargs.set_item("catalog_name", (builtins.getattr("str")?, ""))?;
        }
    }
    let record = pydantic.call_method("create_model", (name,), Some(&kwargs))?;
    if extended {
        // The unified catalog accepts provenance keywords as well. Retain the
        // old discoverable constructor used by the v1.5.14 wrappers and both SDKs.
        let signature = py
            .import("inspect")?
            .call_method1("signature", (&record,))?;
        let params = PyList::empty(py);
        for param in signature
            .getattr("parameters")?
            .call_method0("values")?
            .try_iter()?
        {
            let param = param?;
            if !matches!(
                param.getattr("name")?.extract::<String>()?.as_str(),
                "dialect" | "catalog_name"
            ) {
                params.append(param)?;
            }
        }
        let opts = PyDict::new(py);
        opts.set_item("parameters", params)?;
        record.setattr(
            "__signature__",
            signature.call_method("replace", (), Some(&opts))?,
        )?;
    }
    module.setattr(name, &record)?;
    Ok(record)
}
