use std::path::Path;

use pyo3::{
    exceptions::PyFileNotFoundError,
    prelude::*,
    types::{PyDict, PyList, PyString},
};

use crate::{insert_module, item, new_module};

macro_rules! template {
    ($getter:literal, $file:literal) => {
        (
            $getter,
            $file,
            include_str!(concat!("../../../../pagermaid/web/html/", $file)),
        )
    };
}

const TEMPLATES: &[(&str, &str, &str)] = &[
    template!("get_logo", "logo.html"),
    template!("get_github_logo", "github_logo.html"),
    template!("get_footer", "footer.html"),
    template!("get_web_login_html", "web_login.html"),
    template!("get_web_login_passkey_html", "web_login_passkey.html"),
];

#[pyfunction(pass_module)]
fn get_html<'py>(
    module: &Bound<'py, PyModule>,
    path: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let path = module.getattr("Path")?.call1((path,))?;
    match path.call_method1("read_text", ("utf-8",)) {
        Err(error) if error.is_instance_of::<PyFileNotFoundError>(module.py()) => {
            // Binary installations can serve the original package templates from
            // the executable. Other paths retain pathlib's normal read semantics.
            let parent = path.call_method0("absolute")?.getattr("parent")?;
            if parent.eq(module.getattr("_bundled_path")?)? {
                let name: String = path.getattr("name")?.extract()?;
                if let Some((_, _, text)) = TEMPLATES.iter().find(|(_, file, _)| *file == name) {
                    return Ok(text
                        .replace("\r\n", "\n")
                        .replace('\r', "\n")
                        .into_pyobject(module.py())?
                        .into_any());
                }
            }
            Err(error)
        }
        result => result,
    }
}

#[pyfunction(pass_module)]
fn read_template<'py>(
    module: &Bound<'py, PyModule>,
    filename: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let path = module
        .getattr("html_base_path")?
        .call_method1("joinpath", (filename,))?;
    module.call_method1("get_html", (path,))
}

pub(super) fn install(
    py: Python<'_>,
    root: &Path,
    modules: &Bound<'_, PyDict>,
    glue: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let module = new_module(py, "pagermaid.web.html")?;
    let path = py.import("pathlib")?.getattr("Path")?;
    let base = path
        .call1((root.join("pagermaid/web/html"),))?
        .call_method0("absolute")?;
    module.setattr("__package__", module.name()?)?;
    module.setattr("__path__", PyList::empty(py))?;
    module.setattr("PRODUCT_NAME", "PagerMaid")?;
    module.setattr("Path", &path)?;
    module.setattr("html_base_path", &base)?;
    module.setattr("_bundled_path", base)?;
    module.add_function(wrap_pyfunction!(get_html, &module)?)?;
    crate::function_exports(&module, glue, &["get_html"])?;
    let text = py.get_type::<PyString>();
    super::annotate(
        &module.getattr("get_html")?,
        Some(("path", &path)),
        Some(text.as_any()),
    )?;
    let read = wrap_pyfunction!(read_template, &module)?;
    let partial = py.import("functools")?.getattr("partial")?;
    for &(name, file, _) in TEMPLATES {
        let getter = glue.call_method1("function_adapter", (partial.call1((&read, file))?,))?;
        getter.setattr("__name__", name)?;
        getter.setattr("__qualname__", name)?;
        getter.setattr("__module__", module.name()?)?;
        super::annotate(&getter, None, Some(text.as_any()))?;
        module.setattr(name, getter)?;
    }
    insert_module(modules, &module)
}

#[pyfunction(pass_module)]
fn get_web_login_passkey<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    module.getattr("web_login_passkey_html")
}

pub(super) fn install_passkey_page<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    glue: &Bound<'py, PyAny>,
) -> PyResult<()> {
    const NAME: &str = "pagermaid.web.api.web_login_passkey";
    if let Some(module) = shared.get_item(NAME)? {
        return modules.set_item(NAME, module);
    }

    // The merged worker exposes the same import-time page to both SDKs.
    let module = new_module(modules.py(), NAME)?;
    let html = item(modules, "pagermaid.web.html")?;
    module.setattr(
        "web_login_passkey_html",
        html.call_method0("get_web_login_passkey_html")?,
    )?;
    module.setattr(
        "get_web_login_passkey",
        glue.call_method1(
            "coroutine",
            (wrap_pyfunction!(get_web_login_passkey, &module)?,),
        )?,
    )?;
    insert_module(modules, &module)?;
    shared.set_item(NAME, module)
}
