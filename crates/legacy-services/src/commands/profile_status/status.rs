use crate::function_exports;
use pyo3::{
    exceptions::{PyFileNotFoundError, PyPermissionError, PyValueError},
    prelude::*,
    types::{PyDict, PyList, PyModule},
};
use std::path::{Path, PathBuf};

#[path = "devices.rs"]
mod devices;

const OS: &str = "wmic os get Caption";
const MANUFACTURER: &str = "wmic baseboard get Manufacturer";
const PRODUCT: &str = "wmic baseboard get product";
const CPU: &str = "wmic cpu get name";
const GPU: &str = "wmic path win32_VideoController get name";
const WMIC_MISSING: &str =
    r"WMIC.exe was not found... Make sure 'C:\Windows\System32\wbem' is added to PATH.";

fn allowed_query(command: &str) -> PyResult<&'static str> {
    let mut words = command.split_whitespace();
    let executable = words.next().unwrap_or("");
    if executable.eq_ignore_ascii_case("wmic") || executable.eq_ignore_ascii_case("wmic.exe") {
        for query in [OS, MANUFACTURER, PRODUCT, CPU, GPU] {
            let mut actual = words.clone();
            let matches = query.split_whitespace().skip(1).all(|expected| {
                actual
                    .next()
                    .is_some_and(|arg| arg.eq_ignore_ascii_case(expected))
            });
            if matches && actual.next().is_none() {
                return Ok(query);
            }
        }
    }
    Err(PyValueError::new_err(
        "unsupported WMIC system information query",
    ))
}

pub(super) fn read_wmic<'py>(
    py: Python<'py>,
    program: &Path,
    query: &'static str,
) -> PyResult<Bound<'py, PyAny>> {
    // Only the five canonical argument lists reach the fixed system executable.
    // Spool stdout so a large inventory can't grow the worker's capture buffer.
    const MAX_OUTPUT: usize = 64 * 1024;
    let subprocess = py.import("subprocess")?;
    let args = PyList::empty(py);
    args.append(program)?;
    for arg in query.split_whitespace().skip(1) {
        args.append(arg)?;
    }
    let output = py.import("tempfile")?.call_method0("TemporaryFile")?;
    let options = PyDict::new(py);
    options.set_item("stdin", subprocess.getattr("DEVNULL")?)?;
    options.set_item("stdout", &output)?;
    options.set_item("timeout", 5)?;
    let ran = subprocess.call_method("run", (args,), Some(&options));
    match ran {
        Err(err) if err.is_instance_of::<PyFileNotFoundError>(py) => {
            return Ok(WMIC_MISSING.into_pyobject(py)?.into_any());
        }
        Err(err) if err.is_instance(py, &subprocess.getattr("TimeoutExpired")?) => {
            return Ok(PyList::empty(py).into_any());
        }
        other => other?,
    };
    output.call_method1("seek", (0,))?;
    let bytes = output.call_method1("read", (MAX_OUTPUT + 1,))?;
    if bytes.len()? > MAX_OUTPUT {
        return Err(PyValueError::new_err("WMIC output exceeds 64 KiB"));
    }
    let decoded = bytes.call_method1("decode", ("gbk", "ignore"))?;
    let rows = PyList::empty(py);
    for line in decoded.call_method0("splitlines")?.try_iter()? {
        let line = line?.call_method0("strip")?;
        if line.is_truthy()? {
            rows.append(line)?;
        }
    }
    Ok(rows.into_any())
}

#[cfg(windows)]
fn system_wmic() -> std::io::Result<PathBuf> {
    use std::{ffi::OsString, io, os::windows::ffi::OsStringExt};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(path: *mut u16, size: u32) -> u32;
    }
    // Use the system directory even if a plugin has modified PATH or SystemRoot.
    let mut buffer = vec![0u16; 260];
    loop {
        let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if (length as usize) < buffer.len() {
            let dir = OsString::from_wide(&buffer[..length as usize]);
            return Ok(PathBuf::from(dir).join("wbem").join("WMIC.exe"));
        }
        // On insufficient space Windows returns the required size including NUL.
        buffer.resize(length as usize, 0);
    }
}

#[pyfunction]
fn wmic<'py>(py: Python<'py>, command: &str) -> PyResult<Bound<'py, PyAny>> {
    let query = allowed_query(command)?;
    #[cfg(windows)]
    let program = Some(system_wmic()?);
    #[cfg(not(windows))]
    let program: Option<PathBuf> = None;
    match program {
        Some(path) => read_wmic(py, &path, query),
        None => Ok(WMIC_MISSING.into_pyobject(py)?.into_any()),
    }
}

fn partition_rows(
    module: &Bound<'_, PyModule>,
    devices: &[PathBuf],
    usage: &Bound<'_, PyAny>,
) -> PyResult<Vec<String>> {
    let py = module.py();
    let builtins = py.import("builtins")?;
    let readable = module.getattr("readable")?;
    let mut rows = Vec::new();
    for device in devices {
        let size = match usage.call1((device.as_os_str(),)) {
            Ok(size) => size,
            Err(err) if err.is_instance_of::<PyPermissionError>(py) => continue,
            Err(err) => return Err(err),
        };
        let total = size.get_item(0)?;
        let used = size.get_item(1)?;
        let percent = builtins.call_method1("round", (used.div(&total)?.mul(100)?, 2))?;
        let label: String = device
            .as_os_str()
            .to_string_lossy()
            .chars()
            .take(2)
            .collect();
        rows.push(format!(
            "      {label} {} / {} ({}%)",
            readable.call1((used,))?.str()?,
            readable.call1((total,))?.str()?,
            percent.str()?,
        ));
    }
    Ok(rows)
}

#[pyfunction(pass_module)]
fn partitions(module: &Bound<'_, PyModule>) -> PyResult<Vec<String>> {
    let py = module.py();
    let devices = devices::partition_devices(py)?;
    partition_rows(
        module,
        &devices,
        &py.import("shutil")?.getattr("disk_usage")?,
    )
}

fn wmic_value(module: &Bound<'_, PyModule>, query: &str, first: bool) -> PyResult<String> {
    let result = module.call_method1("wmic", (query,))?;
    if let Ok(rows) = result.downcast::<PyList>() {
        if rows.len() > 1 {
            return rows
                .get_item(if first { 1 } else { rows.len() - 1 })?
                .extract();
        }
    }
    Ok("Unknown...".into())
}

#[pyfunction(pass_module)]
fn neofetch_win(module: &Bound<'_, PyModule>) -> PyResult<String> {
    let py = module.py();
    let system = wmic_value(module, OS, false)?.replace("Microsoft ", "");
    let manufacturer = wmic_value(module, MANUFACTURER, false)?;
    let board = wmic_value(module, PRODUCT, false)?;
    let cpu = wmic_value(module, CPU, false)?;
    let gpu = wmic_value(module, GPU, true)?;
    let disks = module
        .call_method0("partitions")?
        .extract::<Vec<String>>()?
        .join("\n");
    let user = py.import("getpass")?.call_method0("getuser")?;
    let host = py.import("socket")?.call_method0("gethostname")?;
    let uptime = module.call_method0("get_uptime")?;
    let ram = module.call_method0("get_ram")?;
    Ok(format!(
        "<code>{user}@{host}\n---------\nOS: {system}\nUptime: {uptime}\nMotherboard: {manufacturer} ({board})\nCPU: {cpu}\nGPU: {gpu}\nMemory: {ram}\nDisk:\n{disks}</code>"
    ))
}

pub(super) fn install(module: &Bound<'_, PyModule>, glue: &Bound<'_, PyAny>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(wmic, module)?)?;
    module.add_function(wrap_pyfunction!(partitions, module)?)?;
    module.add_function(wrap_pyfunction!(neofetch_win, module)?)?;
    function_exports(module, glue, &["wmic", "partitions", "neofetch_win"])?;
    crate::annotate(
        &module.getattr("wmic")?,
        Some((
            "command",
            module.py().get_type::<pyo3::types::PyString>().as_any(),
        )),
        None,
    )
}
