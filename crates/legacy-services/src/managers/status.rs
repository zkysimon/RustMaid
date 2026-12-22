use super::*;
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System,
};

fn duration(module: &Bound<'_, PyModule>, mut seconds: i64) -> PyResult<String> {
    let mut template = module
        .getattr("Config")?
        .getattr("START_FORM")?
        .extract::<String>()?;
    for (key, divisor) in [
        ("%m", 2_592_000),
        ("%d", 86_400),
        ("%H", 3600),
        ("%M", 60),
        ("%S", 1),
    ] {
        let amount = seconds.div_euclid(divisor);
        seconds = seconds.rem_euclid(divisor);
        template = template.replace(key, &amount.to_string());
    }
    Ok(template)
}
#[pyfunction(pass_module)]
fn human_time_duration(
    module: &Bound<'_, PyModule>,
    seconds: &Bound<'_, PyAny>,
) -> PyResult<String> {
    duration(
        module,
        module
            .py()
            .import("builtins")?
            .call_method1("int", (seconds,))?
            .extract()?,
    )
}
#[pyfunction(pass_module)]
fn get_bot_uptime(module: &Bound<'_, PyModule>) -> PyResult<String> {
    let dt = module.py().import("datetime")?;
    let now = dt
        .getattr("datetime")?
        .call_method1("now", (dt.getattr("timezone")?.getattr("utc")?,))?;
    let elapsed = now
        .call_method1("__sub__", (module.getattr("start_time")?,))?
        .call_method0("total_seconds")?;
    human_time_duration(module, &elapsed)
}
fn percent(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.
    } else {
        100.0 * part as f64 / total as f64
    }
}
#[pyfunction(pass_module)]
fn get_status<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let (cpu, memory, swap, process_cpu, process_memory) =
        py.allow_threads(|| -> PyResult<_> {
            let mut system = System::new_with_specifics(
                RefreshKind::nothing()
                    .with_cpu(CpuRefreshKind::everything())
                    .with_memory(MemoryRefreshKind::everything()),
            );
            let pid = sysinfo::get_current_pid()
                .map_err(|_| PyRuntimeError::new_err("cannot identify worker process"))?;
            let pids = [pid];
            let wanted = ProcessesToUpdate::Some(&pids);
            let process = ProcessRefreshKind::nothing().with_cpu().with_memory();
            system.refresh_processes_specifics(wanted, true, process);
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            system.refresh_cpu_usage();
            system.refresh_memory();
            system.refresh_processes_specifics(wanted, true, process);
            let current = system
                .process(pid)
                .ok_or_else(|| PyRuntimeError::new_err("worker process statistics unavailable"))?;
            Ok((
                system.global_cpu_usage(),
                percent(system.used_memory(), system.total_memory()),
                percent(system.used_swap(), system.total_swap()),
                current.cpu_usage() / system.cpus().len().max(1) as f32,
                percent(current.memory(), system.total_memory()),
            ))
        })?;
    let opts = PyDict::new(py);
    opts.set_item("version", module.getattr("pgm_version")?)?;
    opts.set_item("run_time", get_bot_uptime(module)?)?;
    opts.set_item("cpu_percent", format!("{cpu:.1}%"))?;
    opts.set_item("ram_percent", format!("{memory:.1}%"))?;
    opts.set_item("swap_percent", format!("{swap:.1}%"))?;
    opts.set_item("process_cpu_percent", format!("{process_cpu:.2}%"))?;
    opts.set_item("process_ram_percent", format!("{process_memory:.2}%"))?;
    module.getattr("Status")?.call((), Some(&opts))
}

pub(super) fn install(module: &Bound<'_, PyModule>, modules: &Bound<'_, PyDict>) -> PyResult<()> {
    let names = [
        "version",
        "run_time",
        "cpu_percent",
        "ram_percent",
        "swap_percent",
        "process_cpu_percent",
        "process_ram_percent",
    ];
    let fields: Vec<_> = names.iter().map(|n| (*n, "str", None)).collect();
    models::fields(module, "Status", None, &fields)?;
    module.setattr(
        "start_time",
        item(modules, "pagermaid.static")?.getattr("start_time")?,
    )?;
    module.setattr(
        "pgm_version",
        item(modules, "pagermaid.version")?.getattr("pgm_version")?,
    )?;
    bind(
        module,
        module.as_any(),
        "human_time_duration",
        wrap_pyfunction!(human_time_duration, module)?,
        Call::Async,
    )?;
    bind(
        module,
        module.as_any(),
        "get_bot_uptime",
        wrap_pyfunction!(get_bot_uptime, module)?,
        Call::Async,
    )?;
    bind(
        module,
        module.as_any(),
        "get_status",
        wrap_pyfunction!(get_status, module)?,
        Call::Threaded,
    )
}
