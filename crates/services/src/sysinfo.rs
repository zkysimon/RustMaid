//! A native machine snapshot using OS APIs on the blocking command worker.

use std::path::Path;

use pagermaid_model::{FormattedText, TextStyle};
use sysinfo::{CpuRefreshKind, System};

use crate::i18n::Catalog;

fn bytes(value: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut amount = value as f64;
    let mut unit = 0;
    while amount >= 1024.0 && unit < UNITS.len() - 1 {
        amount /= 1024.0;
        unit += 1;
    }
    format!("{amount:.1} {}", UNITS[unit])
}

fn usage(used: u64, total: u64) -> String {
    let ratio = if total == 0 {
        String::new()
    } else {
        format!(" ({:.1}%)", used as f64 * 100.0 / total as f64)
    };
    format!("{} / {}{ratio}", bytes(used), bytes(total))
}

pub(crate) fn render(data: &Path, language: &Catalog) -> FormattedText {
    let mut system = System::new();
    system.refresh_cpu_list(CpuRefreshKind::nothing());
    system.refresh_memory();
    let mut lines = Vec::new();
    let mut line = |key: &str, fallback: &str, value: String| {
        lines.push(format!("{}: {value}", language.text(key, fallback)));
    };
    if let Some(host) = System::host_name().filter(|s| !s.is_empty()) {
        line("status_name", "Host name", host);
    }
    let os = System::long_os_version()
        .filter(|s| !s.is_empty())
        .or_else(System::name)
        .unwrap_or_else(|| std::env::consts::OS.to_owned());
    line(
        "status_platform",
        "Host platform",
        format!("{os} ({})", System::cpu_arch()),
    );
    if let Some(kernel) = System::kernel_version().filter(|s| !s.is_empty()) {
        line("status_release", "Kernel version", kernel);
    }
    let uptime = System::uptime();
    line(
        "status_uptime",
        "Uptime",
        format!(
            "{}d {:02}h {:02}m {:02}s",
            uptime / 86400,
            uptime / 3600 % 24,
            uptime / 60 % 60,
            uptime % 60
        ),
    );
    if let Some(cpu) = system.cpus().first() {
        let brand = cpu.brand().trim();
        let model = if brand.is_empty() {
            System::cpu_arch()
        } else {
            brand.to_owned()
        };
        line(
            "sysinfo_cpu",
            "CPU",
            format!("{model} × {}", system.cpus().len()),
        );
    }
    if system.total_memory() != 0 {
        line(
            "status_ram",
            "RAM Usage",
            usage(system.used_memory(), system.total_memory()),
        );
        line(
            "status_swap",
            "SWAP Usage",
            usage(system.used_swap(), system.total_swap()),
        );
    }
    if let Ok(disk) = fs2::statvfs(data) {
        if disk.total_space() != 0 {
            line(
                "sysinfo_disk",
                "Disk",
                usage(
                    disk.total_space().saturating_sub(disk.free_space()),
                    disk.total_space(),
                ),
            );
        }
    }
    let mut text = FormattedText::new();
    text.styled(TextStyle::Code, &lines.join("\n"));
    text
}
