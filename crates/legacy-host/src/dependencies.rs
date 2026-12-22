use std::path::Path;

use pyo3::{exceptions::PyValueError, prelude::*};

/// Resolve pip's destination against the selected instance even if a plugin later
/// launches its Python subprocess with a different working directory.
pub(crate) fn configure(
    py: Python<'_>,
    root: &Path,
    abi: &str,
    verified_layer: bool,
) -> PyResult<()> {
    let target = if let Some(target) = std::env::var_os("PIP_TARGET") {
        if target.is_empty() {
            return Ok(());
        }
        root.join(target)
    } else {
        let Some(base) = std::env::var_os("RUSTMAID_LEGACY_DEPS").filter(|p| !p.is_empty()) else {
            return Ok(());
        };
        // Leave an explicitly selected pip installation scheme in control.
        if ["PIP_PREFIX", "PIP_ROOT", "PIP_USER"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
        {
            return Ok(());
        }
        let key = abi.replace(' ', "-");
        if !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(PyValueError::new_err(
                "invalid legacy dependency ABI/platform",
            ));
        }
        root.join(base).join(key)
    };
    // An absent directory can be negatively cached by Python before the first install.
    std::fs::create_dir_all(&target)?;
    let os = py.import("os")?;
    let target = os.call_method1("fsdecode", (target,))?;
    let path = py.import("sys")?.getattr("path")?;
    if !path.contains(&target)? {
        path.call_method1("append", (&target,))?;
    }
    let env = os.getattr("environ")?;
    env.set_item("PIP_TARGET", &target)?;
    // PYTHONPATH precedes the child's stdlib and venv. Carry the worker's
    // ordered search path so a wheel in the writable target cannot mask either.
    env.set_item(
        "PYTHONPATH",
        os.getattr("pathsep")?.call_method1("join", (path,))?,
    )?;
    if verified_layer {
        env.set_item("PYTHONDONTWRITEBYTECODE", "1")?;
    }
    Ok(())
}
