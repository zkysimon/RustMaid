//! The regular in-chat status report, sampled in the native command worker.

use std::time::Duration;

use jiff::{tz::Offset, Span, Timestamp};
use pagermaid_model::{FormattedText, TextStyle};
use pagermaid_router::Registration;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, MINIMUM_CPU_UPDATE_INTERVAL};

#[cfg(test)]
mod tests;

use super::{status_field, StatusSnapshot};
use crate::i18n::Catalog;

fn connection(language: &Catalog, connected: bool) -> &str {
    if connected {
        language.text("status_online", "online")
    } else {
        language.text("status_offline", "offline")
    }
}

// Anchor the monotonic elapsed seconds in UTC. Count complete anniversaries
// at the start's time of day, clamping the day in short months (Jan 31 to
// Feb 28/29). Crossing midnight or a DST change alone never counts as a day.
fn calendar_parts(seconds: u64, end: Timestamp) -> Option<[u64; 3]> {
    let start = Offset::UTC.to_datetime(end.checked_sub(Duration::from_secs(seconds)).ok()?);
    let end = Offset::UTC.to_datetime(end);
    let mut months = (i32::from(end.year()) - i32::from(start.year())) * 12
        + i32::from(end.month())
        - i32::from(start.month());
    let anniversary = |months: i32| start.checked_add(Span::new().try_months(months)?);
    let mut boundary = anniversary(months).ok()?;
    if boundary > end {
        months -= 1;
        boundary = anniversary(months).ok()?;
    }
    let days = end.duration_since(boundary).as_secs() as u64 / 86_400;
    Some([months as u64 / 12, months as u64 % 12, days])
}

fn uptime(language: &Catalog, seconds: u64, end: Timestamp) -> String {
    // Out-of-range snapshots can still be displayed in exact elapsed days.
    let [years, months, days] = calendar_parts(seconds, end).unwrap_or([0, 0, seconds / 86_400]);
    let mut parts = Vec::new();
    for (count, singular, one, plural, many) in [
        (
            years,
            "status_uptime_year",
            "{count} year",
            "status_uptime_years",
            "{count} years",
        ),
        (
            months,
            "status_uptime_month",
            "{count} month",
            "status_uptime_months",
            "{count} months",
        ),
        (
            days,
            "status_uptime_day",
            "{count} day",
            "status_uptime_days",
            "{count} days",
        ),
    ] {
        let template = match count {
            0 => continue,
            1 => language.text(singular, one),
            _ => language.text(plural, many),
        };
        parts.push(template.replace("{count}", &count.to_string()));
    }
    if parts.is_empty() {
        language
            .text("status_uptime_under_day", "less than a day")
            .to_owned()
    } else {
        parts.join(language.text("status_uptime_separator", ", "))
    }
}

fn percentage(value: Option<f64>, precision: usize) -> String {
    match value.filter(|value| value.is_finite()) {
        Some(value) => format!("{value:.precision$}%"),
        None => "—".to_owned(),
    }
}

fn resources(text: &mut FormattedText, language: &Catalog) {
    let mut system = System::new();
    let pid = Pid::from_u32(std::process::id());
    let pids = [pid];
    let target = ProcessesToUpdate::Some(&pids);
    let metrics = ProcessRefreshKind::nothing().with_cpu().with_memory();

    // CPU usage is a delta. Warm both counters, then sample just this process
    // and the system; a new System's first reading isn't an idle measurement.
    system.refresh_cpu_usage();
    let first_sample = system.refresh_processes_specifics(target, true, metrics) > 0;
    std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_cpu_usage();
    let last_sample = system.refresh_processes_specifics(target, true, metrics) > 0;
    system.refresh_memory();

    let process = system.process(pid).filter(|_| last_sample);
    let scope = language.text("status_process_system", "process / system");
    let mut pair = |key: &str, fallback: &str, process: Option<f64>, host: f64| {
        let label = format!("{} ({scope})", language.text(key, fallback));
        status_field(text, &label, &percentage(process, 2));
        text.push(" / ");
        text.styled(TextStyle::Code, &percentage(Some(host), 1));
    };

    let cores = system.cpus().len();
    if cores > 0 {
        pair(
            "status_cpu",
            "CPU Usage",
            process
                .filter(|_| first_sample)
                .map(|p| f64::from(p.cpu_usage()) / cores as f64),
            f64::from(system.global_cpu_usage()),
        );
    }
    let ram = system.total_memory();
    if ram > 0 {
        let percent = |bytes| 100.0 * bytes as f64 / ram as f64;
        pair(
            "status_ram",
            "RAM Usage",
            process.map(|p| percent(p.memory())),
            percent(system.used_memory()),
        );
    }
    let swap = system.total_swap();
    if ram > 0 || swap > 0 {
        let used = if swap == 0 {
            0.0
        } else {
            100.0 * system.used_swap() as f64 / swap as f64
        };
        status_field(
            text,
            language.text("status_swap", "SWAP Usage"),
            &percentage(Some(used), 1),
        );
    }
}

pub(super) fn render(
    language: &Catalog,
    registered: &[Registration],
    snapshot: Option<StatusSnapshot>,
) -> FormattedText {
    let seconds = snapshot.map_or_else(
        || crate::PROCESS_STARTED.elapsed().as_secs(),
        |s| s.uptime_seconds,
    );
    let elapsed = uptime(language, seconds, Timestamp::now());
    let mut text = FormattedText::new();
    let version = env!("CARGO_PKG_VERSION");
    if language.is_configured() {
        text.styled(
            TextStyle::Bold,
            language.text("status_hint", "RustMaid running status"),
        );
        status_field(
            &mut text,
            language.text("status_pgm", "RustMaid version"),
            version,
        );
    } else {
        text.styled(TextStyle::Bold, "RustMaid");
        text.push(" ");
        text.styled(TextStyle::Code, version);
    }

    status_field(
        &mut text,
        language.text("status_platform", "Host platform"),
        &format!("{} ({})", std::env::consts::OS, System::cpu_arch()),
    );
    if let Some(kernel) = System::kernel_version().filter(|s| !s.is_empty()) {
        status_field(
            &mut text,
            language.text("status_release", "Kernel version"),
            &kernel,
        );
    }
    let runtime = match snapshot {
        Some(s) => format!("Rust · grammers (TL {})", s.telegram_tl_layer),
        None => "Rust".to_owned(),
    };
    status_field(
        &mut text,
        language.text("status_runtime", "Runtime"),
        &runtime,
    );
    resources(&mut text, language);
    status_field(
        &mut text,
        language.text("status_uptime", "Uptime"),
        &elapsed,
    );

    if language.is_configured() {
        let commands = registered.iter().filter(|r| r.command.is_some()).count();
        status_field(
            &mut text,
            language.text("command", "Commands"),
            &commands.to_string(),
        );
    } else {
        status_field(
            &mut text,
            "Registered handlers",
            &registered.len().to_string(),
        );
    }
    if let Some(s) = snapshot {
        status_field(
            &mut text,
            language.text("health_connection", "Connection"),
            connection(language, s.connected),
        );
    }
    text
}
