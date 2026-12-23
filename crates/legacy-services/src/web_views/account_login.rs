//! The native console owns the account and its in-flight login challenges.
//! The legacy Web handlers only adapt typed arguments to those protected routes.
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

use super::management::Management;
use crate::{annotate, item};

mod qrcode;
#[cfg(test)]
mod tests;

const QR: &str = "web_login";
const PASSKEY: &str = "web_login_passkey";
const PASSKEY_2FA: &str = "web_login_passkey_2fa";

#[pyclass(frozen)]
struct AccountViews {
    management: Py<Management>,
}

impl AccountViews {
    fn password<'py>(
        &self,
        py: Python<'py>,
        view: &str,
        path: &str,
        password: impl FnOnce() -> PyResult<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.management.get().forward(py, view, "POST", path, || {
            let body = PyDict::new(py);
            body.set_item("password", password()?)?;
            Ok(body.into_any())
        })
    }
}

#[pymethods]
impl AccountViews {
    fn __traverse__(&self, visit: pyo3::PyVisit<'_>) -> Result<(), pyo3::PyTraverseError> {
        visit.call(&self.management)
    }

    fn web_login_qrcode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.management
            .get()
            .forward(py, "web_login_qrcode", "GET", QR, || {
                Ok(py.None().into_bound(py))
            })
    }

    fn web_login_password<'py>(&self, user: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        self.password(user.py(), "web_login_password", QR, || {
            user.getattr("password")
        })
    }

    /// Get passkey parameters for login.
    fn get_passkey_parameters<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.management
            .get()
            .forward(py, "get_passkey_parameters", "GET", PASSKEY, || {
                Ok(py.None().into_bound(py))
            })
    }

    /// Verify passkey credential.
    fn verify_passkey<'py>(&self, credential: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        let py = credential.py();
        self.management
            .get()
            .forward(py, "verify_passkey", "POST", PASSKEY, || {
                if credential.is_none() {
                    return Err(pyo3::exceptions::PyValueError::new_err(
                        "A passkey assertion is required",
                    ));
                }
                let body = PyDict::new(py);
                for field in ["id", "rawId", "type"] {
                    body.set_item(field, credential.getattr(field)?)?;
                }
                let response = PyDict::new(py);
                let assertion = credential.getattr("response")?;
                for field in [
                    "authenticatorData",
                    "clientDataJSON",
                    "signature",
                    "userHandle",
                ] {
                    response.set_item(field, assertion.getattr(field)?)?;
                }
                body.set_item("response", response)?;
                Ok(body.into_any())
            })
    }

    /// Verify 2FA password.
    fn verify_2fa<'py>(&self, user: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        self.password(user.py(), "verify_2fa", PASSKEY_2FA, || {
            user.getattr("password")
        })
    }
}

fn publish<'py>(
    module: &Bound<'py, PyModule>,
    source: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
    name: &str,
    parameter: Option<(&str, &Bound<'py, PyAny>)>,
) -> PyResult<Bound<'py, PyAny>> {
    let function = glue.call_method1("coroutine", (source.getattr(name)?,))?;
    function.setattr("__module__", module.name()?)?;
    function.setattr("__qualname__", name)?;
    annotate(&function, parameter, None)?;
    module.setattr(name, &function)?;
    Ok(function)
}

pub(super) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    bridge: &Bound<'py, PyAny>,
    glue: &Bound<'py, PyAny>,
    management: &Bound<'py, Management>,
    modify: bool,
) -> PyResult<()> {
    let login = item(modules, "pagermaid.web.api.web_login")?.downcast_into::<PyModule>()?;
    let passkey =
        item(modules, "pagermaid.web.api.web_login_passkey")?.downcast_into::<PyModule>()?;
    let views = Bound::new(
        modules.py(),
        AccountViews {
            management: management.clone().unbind(),
        },
    )?;
    // The merged Web modules are shared by both SDK dialects. Router
    // dependencies and direct imports must retain the very same functions.
    if !login.dict().contains("web_login_qrcode")? {
        let user = login.getattr("UserModel")?;
        let credential = passkey.getattr("CredentialModel")?;
        publish(&login, &views, glue, "web_login_qrcode", None)?;
        publish(
            &login,
            &views,
            glue,
            "web_login_password",
            Some(("user", &user)),
        )?;
        publish(&passkey, &views, glue, "get_passkey_parameters", None)?;
        publish(
            &passkey,
            &views,
            glue,
            "verify_passkey",
            Some(("credential", &credential)),
        )?;
        publish(&passkey, &views, glue, "verify_2fa", Some(("user", &user)))?;
    }
    qrcode::install(modules, shared, bridge, glue, &views, &login, modify)
}
