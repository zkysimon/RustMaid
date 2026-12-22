//! Synchronous legacy SDK file conversion. All database I/O happens off the GIL;
//! no client or network session is needed.
mod read;
mod write;

use std::{
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyDict, PyFloat, PyModule, PyString, PyType},
};

use super::{default_address, Layout};
use crate::{
    annotate, class,
    sdk_types::{constructor, method},
};

// Keep the authorization as opaque bytes, including when reporting bad inputs.
struct Record {
    dc_id: i64,
    api_id: Option<i64>,
    test_mode: Option<bool>,
    auth_key: Vec<u8>,
    date: i64,
    user_id: Option<i64>,
    is_bot: Option<bool>,
    server_address_str: String,
    port: i64,
    imported: bool,
}

impl Record {
    fn address(&self) -> Result<&str> {
        if self.server_address_str.is_empty() {
            default_address(self.dc_id, self.test_mode.unwrap_or(false))
                .context("No endpoint for this session data center")
        } else {
            Ok(&self.server_address_str)
        }
    }

    fn to_model<'py>(&self, module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
        let py = module.py();
        let fields = PyDict::new(py);
        fields.set_item("dc_id", self.dc_id)?;
        fields.set_item("api_id", self.api_id.unwrap_or(0))?;
        fields.set_item("test_mode", self.test_mode)?;
        fields.set_item("auth_key", PyBytes::new(py, &self.auth_key))?;
        fields.set_item("date", self.date)?;
        fields.set_item("user_id", self.user_id)?;
        fields.set_item("is_bot", self.is_bot)?;
        fields.set_item("server_address_str", &self.server_address_str)?;
        fields.set_item("port", self.port)?;
        let name = if self.imported {
            "_ImportedSession"
        } else {
            "TDSession"
        };
        module.getattr(name)?.call((), Some(&fields))
    }

    fn telethon_fields(model: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self {
            dc_id: model.getattr("dc_id")?.extract()?,
            auth_key: model
                .getattr("auth_key")?
                .downcast_into::<PyBytes>()?
                .as_bytes()
                .to_vec(),
            user_id: integer(&model.getattr("user_id")?, "account ID")?,
            // Observe the model's property (including a plugin subclass's override)
            // just as the original serializer did.
            server_address_str: model.getattr("server_address")?.str()?.extract()?,
            port: model.getattr("port")?.extract()?,
            api_id: None,
            test_mode: None,
            is_bot: None,
            date: 0,
            imported: false,
        })
    }

    fn pyrogram_fields(model: &Bound<'_, PyAny>, imported: bool) -> PyResult<Self> {
        Ok(Self {
            api_id: integer(&model.getattr("api_id")?, "API ID")?,
            test_mode: flag(&model.getattr("test_mode")?, "test mode")?,
            is_bot: flag(&model.getattr("is_bot")?, "bot flag")?,
            date: model.getattr("date")?.extract()?,
            imported,
            ..Self::telethon_fields(model)?
        })
    }
}

// model_copy(update=...) leaves overrides unvalidated. Historical INTEGER columns
// accepted decimal and exponent spellings of whole numbers as plugin arguments.
fn integer(value: &Bound<'_, PyAny>, field: &str) -> PyResult<Option<i64>> {
    if value.is_none() {
        return Ok(None);
    }
    if let Ok(number) = value.extract::<i64>() {
        return Ok(Some(number));
    }
    let real = if let Ok(text) = value.extract::<&str>() {
        let text = text.trim_matches(|ch: char| ch.is_ascii_whitespace());
        if let Ok(number) = text.parse::<i64>() {
            return Ok(Some(number));
        }
        text.parse::<f64>().ok()
    } else if value.is_instance_of::<PyFloat>() {
        Some(value.extract::<f64>()?)
    } else {
        None
    };
    let limit = -(i64::MIN as f64);
    if let Some(number) = real.filter(|n| n.fract() == 0.0 && (-limit..limit).contains(n)) {
        return Ok(Some(number as i64));
    }
    Err(PyValueError::new_err(format!("Invalid session {field}")))
}

fn flag(value: &Bound<'_, PyAny>, field: &str) -> PyResult<Option<bool>> {
    match integer(value, field)? {
        None => Ok(None),
        Some(0) => Ok(Some(false)),
        Some(1) => Ok(Some(true)),
        _ => Err(PyValueError::new_err(format!("Invalid session {field}"))),
    }
}

pub(super) fn layout(path: &Path) -> Option<Layout> {
    read::detect(path)
}

#[pyfunction(name = "__init__", text_signature = "(self, session)")]
fn initialize(instance: &Bound<'_, PyAny>, session: &Bound<'_, PyAny>) -> PyResult<()> {
    instance.setattr("session", session)?;
    instance.setattr("_telethon_source", instance.py().None())
}

#[pyfunction]
fn is_pyrogram_file(py: Python<'_>, file: PathBuf) -> bool {
    py.allow_threads(move || layout(&file) == Some(Layout::Pyro))
}

#[pyfunction]
fn is_telethon_file(py: Python<'_>, file: PathBuf) -> bool {
    py.allow_threads(move || layout(&file) == Some(Layout::Modify))
}

fn from_file<'py>(
    module: &Bound<'py, PyModule>,
    cls: &Bound<'py, PyType>,
    file: PathBuf,
    expected: Layout,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let record = py
        .allow_threads(|| read::from_file(&file, expected))
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    let converter = cls.call1((record.to_model(module)?,))?;
    if expected == Layout::Modify {
        converter.setattr(
            "_telethon_source",
            py.import("pathlib")?.call_method1("Path", (file,))?,
        )?;
    }
    Ok(converter)
}

#[pyfunction(pass_module)]
fn from_pyrogram_file<'py>(
    module: &Bound<'py, PyModule>,
    cls: &Bound<'py, PyType>,
    file: PathBuf,
) -> PyResult<Bound<'py, PyAny>> {
    from_file(module, cls, file, Layout::Pyro)
}

#[pyfunction(pass_module)]
fn from_telethon_file<'py>(
    module: &Bound<'py, PyModule>,
    cls: &Bound<'py, PyType>,
    file: PathBuf,
) -> PyResult<Bound<'py, PyAny>> {
    from_file(module, cls, file, Layout::Modify)
}

fn output_error(py: Python<'_>, error: anyhow::Error) -> PyErr {
    // Preserve native file exceptions, notably FileExistsError on publication.
    let error = match error.downcast::<io::Error>() {
        Ok(io_error) => return io_error.into(),
        Err(error) => error,
    };
    if let Some(db_error) = error.downcast_ref::<rusqlite::Error>() {
        let kind = match db_error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::ConstraintViolation) => "IntegrityError",
            Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) => {
                "DatabaseError"
            }
            _ => "OperationalError",
        };
        return py
            .import("sqlite3")
            .and_then(|db| db.call_method1(kind, (db_error.to_string(),)))
            .map(PyErr::from_value)
            .unwrap_or_else(|e| e);
    }
    PyValueError::new_err(error.to_string())
}

#[pyfunction(text_signature = "(self, file)")]
fn telethon_file<'py>(
    instance: &Bound<'py, PyAny>,
    file: Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = instance.py();
    let dest: PathBuf = file.extract()?;
    let record = Record::telethon_fields(&instance.getattr("session")?)?;
    py.allow_threads(|| write::telethon_file(&dest, &record))
        .map_err(|e| output_error(py, e))?;
    Ok(file)
}

#[pyfunction(pass_module, signature=(instance, file, **kwargs), text_signature="($module, self, file, **kwargs)")]
fn pyrogram_file(
    module: &Bound<'_, PyModule>,
    instance: &Bound<'_, PyAny>,
    file: PathBuf,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<bool> {
    let py = module.py();
    let session = instance.getattr("session")?;
    let updates = PyDict::new(py);
    if let Some(kwargs) = kwargs {
        for key in ["api_id", "user_id", "is_bot"] {
            if let Some(value) = kwargs.get_item(key)? {
                updates.set_item(key, value)?;
            }
        }
    }
    let options = PyDict::new(py);
    options.set_item("update", updates)?;
    let model = session.call_method("model_copy", (), Some(&options))?;
    let source: Option<PathBuf> = instance.getattr("_telethon_source")?.extract()?;
    let imported = source.is_some() || model.is_instance(&module.getattr("_ImportedSession")?)?;
    let record = Record::pyrogram_fields(&model, imported)?;
    let schema: String = py
        .import("pyrogram.storage.sqlite_storage")?
        .getattr("SCHEMA")?
        .extract()?;
    py.allow_threads(|| write::pyrogram_file(&file, &record, source.as_deref(), &schema))
        .map_err(|e| output_error(py, e))?;
    Ok(true)
}

// These public helpers have forward annotations. The SDKs' import scopes can
// assign the same module name to different objects, so resolve each annotation
// in this module's own dictionary, as a Python function defined here would.
fn file_helper<'py>(
    module: &Bound<'py, PyModule>,
    glue: &Bound<'py, PyAny>,
    function: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let adapter = glue.call_method1("function_adapter", (function,))?;
    let name = function.getattr("__name__")?;
    let callable = py.import("types")?.call_method1(
        "FunctionType",
        (
            adapter.getattr("__code__")?,
            module.dict(),
            &name,
            py.None(),
            adapter.getattr("__closure__")?,
        ),
    )?;
    callable.setattr("__qualname__", format!("SessionConvert.{name}"))?;
    callable.setattr(
        "__signature__",
        py.import("inspect")?
            .call_method1("signature", (function,))?,
    )?;
    Ok(callable)
}

pub(super) fn install<'py>(
    module: &Bound<'py, PyModule>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<()> {
    let py = module.py();
    let builtins = py.import("builtins")?;
    module.setattr("__builtins__", builtins.dict())?;
    module.setattr("Path", py.import("pathlib")?.getattr("Path")?)?;
    // The Telethon file can leave the owner, environment and bot flag unknown.
    let fields = PyDict::new(py);
    fields.set_item("__module__", module.name()?)?;
    fields.set_item("__base__", module.getattr("TDSession")?)?;
    let optional = py.import("typing")?.getattr("Optional")?;
    for (field, ty) in [
        ("test_mode", "bool"),
        ("user_id", "int"),
        ("is_bot", "bool"),
    ] {
        fields.set_item(
            field,
            (optional.get_item(builtins.getattr(ty)?)?, py.Ellipsis()),
        )?;
    }
    let imported =
        py.import("pydantic")?
            .call_method("create_model", ("_ImportedSession",), Some(&fields))?;
    module.setattr("_ImportedSession", imported)?;

    let attrs = PyDict::new(py);
    attrs.set_item("__module__", module.name()?)?;
    attrs.set_item("PYROGRAM_VERSION", 3)?;
    attrs.set_item("TELETHON_VERSION", 7)?;
    let init = constructor(glue, &wrap_pyfunction!(initialize, module)?)?;
    annotate(
        &init,
        Some(("session", &module.getattr("TDSession")?)),
        None,
    )?;
    attrs.set_item("__init__", init)?;
    let path_hint = PyString::new(py, "Path");
    let class_hint = PyString::new(py, "SessionConvert");
    for func in [
        wrap_pyfunction!(is_pyrogram_file, module)?,
        wrap_pyfunction!(is_telethon_file, module)?,
    ] {
        let callable = file_helper(module, glue, &func)?;
        annotate(
            &callable,
            Some(("file", path_hint.as_any())),
            Some(&builtins.getattr("bool")?),
        )?;
        attrs.set_item(
            func.getattr("__name__")?,
            builtins.call_method1("staticmethod", (callable,))?,
        )?;
    }
    for func in [
        wrap_pyfunction!(from_pyrogram_file, module)?,
        wrap_pyfunction!(from_telethon_file, module)?,
    ] {
        let callable = file_helper(module, glue, &func)?;
        annotate(&callable, None, Some(class_hint.as_any()))?;
        attrs.set_item(
            func.getattr("__name__")?,
            builtins.call_method1("classmethod", (callable,))?,
        )?;
    }
    for func in [
        wrap_pyfunction!(telethon_file, module)?,
        wrap_pyfunction!(pyrogram_file, module)?,
    ] {
        attrs.set_item(func.getattr("__name__")?, method(glue, &func, false)?)?;
    }
    module.setattr(
        "SessionConvert",
        class(py, "SessionConvert", &builtins.getattr("object")?, &attrs)?,
    )
}
