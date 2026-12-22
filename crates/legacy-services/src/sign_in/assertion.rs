//! Convert the browser's transport encoding to the pinned SDK's TL field types.
use std::borrow::Cow;

use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyDict, PyModule, PyString},
};

pub(super) fn finish_request<'py>(credential: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = credential.py();
    if !credential.getattr("type")?.eq("public-key")? {
        return Err(PyValueError::new_err("Expected a public-key assertion"));
    }
    let response = credential.getattr("response")?;
    let base64 = py.import("base64")?;
    let strict = PyDict::new(py);
    strict.set_item("altchars", PyBytes::new(py, b"-_"))?;
    strict.set_item("validate", true)?;
    let bytes = |source: &Bound<'py, PyAny>, field: &str| -> PyResult<Bound<'py, PyAny>> {
        let invalid = || PyValueError::new_err(format!("Invalid base64 in {field}"));
        let value = source.getattr(field)?;
        let text = value
            .downcast::<PyString>()?
            .to_str()
            .map_err(|_| invalid())?;
        // Legacy pages use padded base64. WebAuthn JSON also permits fields
        // encoded as unpadded base64url.
        let padding = (4 - text.len() % 4) % 4;
        let encoded = if padding == 0 || text.ends_with('=') {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(format!("{text}{}", &"==="[..padding]))
        };
        base64
            .call_method("b64decode", (encoded.as_ref(),), Some(&strict))
            .map_err(|_| invalid())
    };
    let utf8 = |field: &str| {
        bytes(&response, field)?
            .call_method1("decode", ("utf-8",))
            .map_err(|_| PyValueError::new_err(format!("Invalid UTF-8 in {field}")))
    };

    let types = py.import("pyrogram.raw.types")?;
    let data = PyDict::new(py);
    // clientDataJSON is signed by the device. Preserve its original UTF-8 text.
    data.set_item("data", utf8("clientDataJSON")?)?;
    let args = PyDict::new(py);
    args.set_item(
        "client_data",
        types.call_method("DataJSON", (), Some(&data))?,
    )?;
    args.set_item("authenticator_data", bytes(&response, "authenticatorData")?)?;
    args.set_item("signature", bytes(&response, "signature")?)?;
    args.set_item("user_handle", utf8("userHandle")?)?;
    let response = types.call_method("InputPasskeyResponseLogin", (), Some(&args))?;
    let key = PyDict::new(py);
    key.set_item("id", credential.getattr("id")?)?;
    // The legacy page uses btoa(rawId). WebAuthn's JSON rawId is base64url.
    // Convert the supplied bytes independently of the browser's id string.
    let raw_id = base64
        .call_method1("urlsafe_b64encode", (bytes(credential, "rawId")?,))?
        .call_method1("decode", ("ascii",))?
        .call_method1("rstrip", ("=",))?;
    key.set_item("raw_id", raw_id)?;
    key.set_item("response", response)?;
    let request = PyDict::new(py);
    request.set_item(
        "credential",
        types.call_method("InputPasskeyCredentialPublicKey", (), Some(&key))?,
    )?;
    // Only the existing connection can finish this request. Telegram owns
    // verification, identity and any error requiring a different data center.
    py.import("pyrogram.raw.functions.auth")?
        .call_method("FinishPasskeyLogin", (), Some(&request))
}

#[pyfunction]
fn return_user<'py>(user: Bound<'py, PyAny>, _stored: &Bound<'py, PyAny>) -> Bound<'py, PyAny> {
    user
}

#[pyfunction(pass_module)]
fn store_id<'py>(
    module: &Bound<'py, PyModule>,
    storage: &Bound<'py, PyAny>,
    user: &Bound<'py, PyAny>,
    _stored: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let done = module
        .py()
        .import("functools")?
        .call_method1("partial", (wrap_pyfunction!(return_user, module)?, user))?;
    module.call_method1(
        "_then",
        (
            storage.call_method1("user_id", (user.getattr("id")?,))?,
            done,
        ),
    )
}

#[pyfunction(pass_module)]
fn store_user<'py>(
    module: &Bound<'py, PyModule>,
    storage: &Bound<'py, PyAny>,
    parsed: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let user = py
        .import("pyrogram.utils")?
        .call_method1("require_parsed", (parsed,))?;
    let commit = py.import("functools")?.call_method1(
        "partial",
        (wrap_pyfunction!(store_id, module)?, storage, user),
    )?;
    // Publish the SDK's logged-in user ID after the account flag was saved.
    module.call_method1("_then", (storage.call_method1("is_bot", (false,))?, commit))
}

#[pyfunction(pass_module)]
pub(super) fn authorized<'py>(
    module: &Bound<'py, PyModule>,
    client: &Bound<'py, PyAny>,
    reply: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let auth = py
        .import("pyrogram.raw.types.auth")?
        .getattr("Authorization")?;
    if !reply.is_instance(&auth)? {
        return Ok(py.None().into_bound(py));
    }
    let store = py.import("functools")?.call_method1(
        "partial",
        (
            wrap_pyfunction!(store_user, module)?,
            client.getattr("storage")?,
        ),
    )?;
    let parsed = py
        .import("pyrogram.types")?
        .getattr("User")?
        .call_method1("_parse", (client, reply.getattr("user")?))?;
    module.call_method1("_then", (parsed, store))
}
