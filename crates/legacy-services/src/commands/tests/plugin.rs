use super::*;

pub(super) fn check<'py>(
    modules: &Bound<'py, PyDict>,
    message: &Bound<'py, PyAny>,
    wire: &Bound<'py, PyAny>,
    event_loop: &Bound<'py, PyAny>,
    handler_args: &Bound<'py, PyTuple>,
    root: &std::path::Path,
    modify: bool,
) -> PyResult<()> {
    let py = modules.py();
    let inspect = py.import("inspect")?;
    let module = item(modules, "pagermaid.modules.plugin")?;
    let rpc = wire.getattr("framework")?;
    let run =
        |awaitable: Bound<'py, PyAny>| event_loop.call_method1("run_until_complete", (awaitable,));
    message.setattr("arguments", "caller changed this text")?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("message", message)?;
    for spec in super::super::plugin::EXPORTS {
        let direct = module.getattr(spec.name)?;
        assert_eq!(
            inspect
                .call_method1("signature", (&direct,))?
                .str()?
                .to_str()?,
            "(message)"
        );
        assert_eq!(
            inspect
                .call_method1("signature", (direct.getattr("handler")?,))?
                .str()?
                .to_str()?,
            if modify {
                "(context)"
            } else {
                "(client, message)"
            }
        );
        let p = PyDict::new(py);
        let selector = "pyro:sample";
        message.setattr("parameter", ["original", selector])?;
        if spec.method.starts_with("apt.") {
            p.set_item("arguments", selector)?;
            p.set_item("parameters", [selector])?;
            p.set_item("has_child", true)?;
        } else {
            p.set_item(
                "arguments",
                if spec.method == "apt" {
                    ""
                } else {
                    "original pyro:sample"
                },
            )?;
        }
        assert!(run(direct.call((), Some(&kwargs))?)?.is_none());
        rpc.call_method1("assert_called_with", ("command", spec.method, &p))?;
        assert!(run(direct.call_method1("handler", handler_args)?)?.is_none());
        rpc.call_method1("assert_called_with", ("command", spec.method, &p))?;
    }
    let file = wire.getattr("plugin_file")?;
    let remove = module.getattr("remove_plugin")?;
    let mv = module.getattr("move_plugin")?;
    assert_eq!(
        inspect
            .call_method1("signature", (&remove,))?
            .str()?
            .to_str()?,
        "(name)"
    );
    assert_eq!(
        inspect.call_method1("signature", (&mv,))?.str()?.to_str()?,
        "(file_path)"
    );
    assert!(!inspect
        .call_method1("iscoroutinefunction", (&mv,))?
        .is_truthy()?);
    assert!(remove.call1(("sample",))?.is_none());
    file.call_method1("assert_called_with", ("remove", "sample"))?;
    std::fs::create_dir_all(root.join("downloads"))?;
    assert!(mv
        .call1((root.join("downloads/fixture.py.disabled"),))?
        .is_none());
    file.call_method1(
        "assert_called_with",
        ("move", "downloads/fixture.py.disabled"),
    )?;
    file.call_method0("reset_mock")?;
    assert!(mv.call1(("../sibling.py",)).is_err());
    assert!(mv.call1(("data/secret.py",)).is_err());
    file.call_method0("assert_not_called")?;
    Ok(())
}
