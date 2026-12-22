use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sysinfo::{
    CpuRefreshKind, Pid, Process, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind,
};

pub fn hardware() -> Value {
    let mut sys = System::new();
    sys.refresh_cpu_list(CpuRefreshKind::nothing());
    sys.refresh_memory();
    json!({
        "os":System::long_os_version(), "kernel":System::kernel_version(), "arch":System::cpu_arch(),
        "cpu":sys.cpus().first().map(|c| c.brand()), "logical_cpus":sys.cpus().len(),
        "physical_cores_visible":sys.physical_core_count(),"available_parallelism":std::thread::available_parallelism().ok().map(|v|v.get()), "ram_bytes":sys.total_memory(),
    })
}

#[cfg(windows)]
fn peak_working_set(pid: Pid) -> Result<u64> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ},
    };
    // This is our running child. Own exactly the handle returned by OpenProcess.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid.as_u32()) };
    if raw.is_null() {
        return Err(std::io::Error::last_os_error()).context("open process for peak working set");
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let mut memory = PROCESS_MEMORY_COUNTERS {
        cb: size,
        ..Default::default()
    };
    // The buffer size and type agree with the Win32 PROCESS_MEMORY_COUNTERS ABI.
    if unsafe { GetProcessMemoryInfo(handle.as_raw_handle(), &mut memory, size) } == 0 {
        return Err(std::io::Error::last_os_error()).context("read peak working set");
    }
    Ok(memory.PeakWorkingSetSize as u64)
}
fn process_memory(proc: &Process) -> Result<Value> {
    let mut record = json!({"pid":proc.pid().as_u32(), "current_resident_bytes":proc.memory()});
    ensure!(proc.memory() > 0, "RSS unavailable for PID {}", proc.pid());
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{}/status", proc.pid()))?;
        let field = status
            .lines()
            .find_map(|s| s.strip_prefix("VmHWM:"))
            .context("missing Linux VmHWM")?;
        let kb: u64 = field
            .split_whitespace()
            .next()
            .context("VmHWM value")?
            .parse()?;
        record["os_peak_resident_bytes"] = (kb * 1024).into();
    }
    #[cfg(windows)]
    {
        record["os_peak_resident_bytes"] = peak_working_set(proc.pid())?.into();
    }
    Ok(record)
}

pub fn snapshot(pid: u32, mixed: bool, worker: &std::path::Path) -> Result<Value> {
    let main = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_memory()
            .with_exe(UpdateKind::Always),
    );
    let children: Vec<_> = sys
        .processes()
        .values()
        .filter(|p| p.parent() == Some(main) && p.thread_kind().is_none())
        .collect();
    ensure!(
        children.len() == usize::from(mixed),
        "PID {pid}: expected {} direct SDK workers, saw {}",
        usize::from(mixed),
        children.len()
    );
    let optional = if let Some(child) = children.first() {
        ensure!(
            child.exe().and_then(|p| p.file_name()) == worker.file_name(),
            "unexpected child executable {:?}",
            child.exe()
        );
        process_memory(child)?
    } else {
        Value::Null
    };
    Ok(
        json!({"main":process_memory(sys.process(main).context("main PID exited")?)?, "legacy_worker":optional}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_the_live_main_pid_and_no_worker() -> Result<()> {
        let pid = std::process::id();
        let observed = snapshot(pid, false, std::path::Path::new("absent-worker"))?;
        ensure!(observed["main"]["pid"] == pid);
        ensure!(
            observed["main"]["current_resident_bytes"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        ensure!(observed["legacy_worker"].is_null());
        #[cfg(any(target_os = "linux", windows))]
        ensure!(
            observed["main"]["os_peak_resident_bytes"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        Ok(())
    }
}
