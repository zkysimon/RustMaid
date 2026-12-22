//! The historical explicit paste helper shares the worker's HTTP client.
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule, PyString},
};

use crate::{export, insert_module, item, new_module};

const MODULE: &str = "pagermaid.common.system";

#[pyfunction(pass_module)]
fn post_paste<'py>(
    module: &Bound<'py, PyModule>,
    content: &Bound<'py, PyAny>,
    private: &Bound<'py, PyAny>,
    sunset: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let data = PyDict::new(module.py());
    data.set_item("c", content)?;
    if private.is_truthy()? {
        data.set_item("p", "1")?;
    }
    if sunset.is_truthy()? {
        data.set_item("sunset", sunset)?;
    }
    let options = PyDict::new(module.py());
    options.set_item("data", data)?;
    module
        .getattr("httpx_client")?
        .call_method("post", ("https://fars.ee",), Some(&options))
}

pub(crate) fn install<'py>(
    modules: &Bound<'py, PyDict>,
    shared: &Bound<'py, PyDict>,
    modify: bool,
) -> PyResult<()> {
    let py = modules.py();
    let canonical = match shared.get_item(MODULE)? {
        Some(module) => module.downcast_into::<PyModule>()?,
        None => {
            let module = new_module(py, MODULE)?;
            module.setattr("__builtins__", py.import("builtins")?.dict())?;
            module.setattr(
                "httpx_client",
                item(modules, "pagermaid.services")?.getattr("client")?,
            )?;
            module.setattr("_post_paste", wrap_pyfunction!(post_paste, &module)?)?;
            let template = item(modules, "pagermaid.static")?
                .getattr("_async")?
                .getattr("paste_pb")?;
            // Keep Python's call-time keyword and default handling, and look up
            // the current client only when the caller actually awaits the paste.
            let function = py.import("types")?.call_method1(
                "FunctionType",
                (
                    template.getattr("__code__")?,
                    module.dict(),
                    "paste_pb",
                    template.getattr("__defaults__")?,
                ),
            )?;
            let annotations = template
                .getattr("__annotations__")?
                .downcast_into::<PyDict>()?
                .copy()?;
            annotations.set_item(
                "return",
                py.import("typing")?
                    .getattr("Optional")?
                    .get_item(py.get_type::<PyString>())?,
            )?;
            function.setattr("__annotations__", annotations)?;
            module.setattr("paste_pb", function)?;
            shared.set_item(MODULE, &module)?;
            module
        }
    };
    if modify {
        // Modify defines its own restart helpers but imports the canonical paste function.
        let module = new_module(py, MODULE)?;
        export(&module, &canonical, &["httpx_client", "paste_pb"])?;
        insert_module(modules, &module)
    } else {
        insert_module(modules, &canonical)
    }
}
