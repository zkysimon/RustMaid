use pyo3::{
    prelude::*,
    types::{PyDict, PyInt, PyModule, PyString},
};

pub(super) fn install(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let pydantic = py.import("pydantic")?;
    let config = PyDict::new(py);
    config.set_item("hide_input_in_errors", true)?;
    let define = |name: &str, fields: &[(&str, &Bound<'_, PyAny>)]| {
        let kwargs = PyDict::new(py);
        kwargs.set_item("__module__", module.name()?)?;
        kwargs.set_item("__config__", &config)?;
        for &(field, ty) in fields {
            kwargs.set_item(field, (ty, py.Ellipsis()))?;
        }
        let model = pydantic.call_method("create_model", (name,), Some(&kwargs))?;
        module.setattr(name, &model)?;
        Ok::<_, PyErr>(model)
    };
    let string = py.get_type::<PyString>().into_any();
    let response = define(
        "CredentialResponseModel",
        &[
            ("authenticatorData", &string),
            ("clientDataJSON", &string),
            ("signature", &string),
            ("userHandle", &string),
        ],
    )?;
    define(
        "CredentialModel",
        &[
            ("id", &string),
            ("rawId", &string),
            ("type", &string),
            ("response", &response),
        ],
    )?;
    define(
        "PasskeyLoginOptionsModel",
        &[
            ("challenge", &string),
            ("rpId", &string),
            ("timeout", py.get_type::<PyInt>().as_any()),
            ("userVerification", &string),
        ],
    )?;
    Ok(())
}
