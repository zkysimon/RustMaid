//! World clock using the same country-to-first-zone order as pytz. The two
//! public-domain IANA 2026f tables in tzdb come from pinned pytz 2026.6.
//! Jiff supplies DST transitions, historical offsets and strftime formatting.

use std::{collections::HashMap, env, sync::LazyLock};

use jiff::{
    fmt::strtime,
    tz::{TimeZone, TimeZoneDatabase},
    Timestamp,
};
use pagermaid_model::{FormattedText, TextStyle};
use serde_json::{Map, Value};

use crate::i18n::Catalog;

const DATE: &str = "%A %y/%m/%d";
const TIME: &str = "%H:%M";

pub(crate) struct Settings {
    region: Option<String>,
    date: String,
    time: String,
}

impl Settings {
    pub(crate) fn from_config(config: &Map<String, Value>) -> Self {
        let setting = |variable: &str, key: &str, default: &str| -> Option<String> {
            match env::var(variable) {
                Ok(value) => Some(value),
                Err(_) => config
                    .get(key)
                    .map_or(Some(default), Value::as_str)
                    .map(str::to_owned),
            }
        };
        let region =
            if config.contains_key("application_region") || env::var_os("PGM_REGION").is_some() {
                setting("PGM_REGION", "application_region", "China")
            } else {
                setting("PGM_TIME_ZONE", "timezone", "China")
            };
        let (date, time) = setting("PGM_DATE_FORM", "date_form", DATE)
            .zip(setting("PGM_TIME_FORM", "time_form", TIME))
            .unwrap_or_else(|| (DATE.into(), TIME.into()));
        Self { region, date, time }
    }
}

static COUNTRIES: LazyLock<HashMap<String, (&'static str, &'static str)>> = LazyLock::new(|| {
    let mut first_zone = HashMap::new();
    for row in include_str!("../tzdb/zone.tab")
        .lines()
        .filter(|s| !s.starts_with('#'))
    {
        let mut columns = row.split('\t');
        if let (Some(code), Some(zone)) = (columns.next(), columns.nth(1)) {
            first_zone.entry(code).or_insert(zone);
        }
    }
    let mut countries = HashMap::new();
    for row in include_str!("../tzdb/iso3166.tab")
        .lines()
        .filter(|s| !s.starts_with('#'))
    {
        if let Some((code, name)) = row.split_once('\t') {
            if let Some(&zone) = first_zone.get(code) {
                countries.insert(code.to_ascii_lowercase(), (name, zone));
                countries.insert(name.to_lowercase(), (name, zone));
            }
        }
    }
    countries
});

fn utc_offset(s: &str) -> Option<i8> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Even a number larger than an integer is unambiguously outside the clamp.
    let magnitude = digits.parse::<u64>().unwrap_or(u64::MAX).min(12) as i8;
    Some(if s.starts_with('-') {
        -magnitude
    } else {
        magnitude
    })
}

static ZONES: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);

fn resolve(target: &str, allow_offset: bool) -> Option<(String, TimeZone)> {
    if let Some(&(label, zone)) = COUNTRIES.get(&target.to_lowercase()) {
        return Some((label.into(), ZONES.get(zone).ok()?));
    }
    if allow_offset {
        if let Some(offset) = utc_offset(target) {
            if offset == 0 {
                return Some(("UTC".into(), ZONES.get("Etc/GMT").ok()?));
            }
            // The named Etc/GMT zones use the opposite sign to UTC offsets.
            return Some((
                format!("UTC{offset:+}"),
                ZONES.get(&format!("Etc/GMT{:+}", -offset)).ok()?,
            ));
        }
    }
    if !target.split('/').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'_'))
    }) {
        return None;
    }
    let zone = ZONES.get(target).ok()?;
    Some((zone.iana_name().unwrap_or(target).to_owned(), zone))
}

// Python datetime uses six digits for %f. The reference process uses the C
// time locale, whose composite date/time directives differ from Jiff's defaults.
fn python_format(pattern: &str) -> String {
    let mut result = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            result.push(ch);
            continue;
        }
        match chars.next() {
            Some('f') => result.push_str("%6f"),
            Some('c') => result.push_str("%a %b %e %T %Y"),
            Some('x') => result.push_str("%m/%d/%y"),
            Some('X') => result.push_str("%T"),
            Some('r') => result.push_str("%I:%M:%S %p"),
            Some(flag) => {
                result.push('%');
                result.push(flag);
            }
            None => result.push('%'),
        }
    }
    result
}

pub(crate) fn render(
    settings: &Settings,
    args: &str,
    language: &Catalog,
    now: Timestamp,
) -> FormattedText {
    let argument = args.trim();
    let target = if argument.is_empty() {
        settings.region.as_deref().map(str::trim)
    } else {
        Some(argument)
    };
    let resolved = match target {
        Some("") => Some((String::new(), TimeZone::system())),
        Some(target) => resolve(target, !argument.is_empty()),
        None => None,
    };
    let Some((label, zone)) = resolved else {
        return if argument.is_empty() {
            language.text(
                "time_config",
                "Check the configured clock region or time zone.",
            )
        } else {
            language.text("arg_error", "Invalid argument.")
        }
        .into();
    };
    let now = now.to_zoned(zone);
    let stamp = match (
        strtime::format(python_format(&settings.date), &now),
        strtime::format(python_format(&settings.time), &now),
    ) {
        (Ok(date), Ok(time)) => format!("{date} {time}"),
        _ => format!("{} {}", now.strftime(DATE), now.strftime(TIME)),
    };
    let title = language.text("time_time", "time");
    let heading = if label.is_empty() {
        title.to_owned()
    } else {
        format!("{label} {title}")
    };
    let mut text = FormattedText::new();
    text.styled(TextStyle::Bold, &format!("{heading}："));
    text.push("\n");
    text.styled(TextStyle::Code, &stamp);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    fn settings(region: &str) -> Settings {
        Settings {
            region: Some(region.into()),
            date: "%F".into(),
            time: "%T %z %Z".into(),
        }
    }

    #[test]
    fn countries_iana_zones_and_offsets_use_the_same_instant() -> Result<()> {
        let english = Catalog::default();
        let cfg = settings("China");
        let winter = "2026-01-01T00:15:00Z".parse()?;
        let summer = "2026-07-01T00:15:00Z".parse()?;
        for (arg, expected) in [
            ("", "China time：\n2026-01-01 08:15:00 +0800"),
            ("us", "United States time：\n2025-12-31 19:15:00 -0500"),
            (
                "United States",
                "United States time：\n2025-12-31 19:15:00 -0500",
            ),
            (
                "Asia/Kathmandu",
                "Asia/Kathmandu time：\n2026-01-01 06:00:00 +0545",
            ),
            ("-20", "UTC-12 time：\n2025-12-31 12:15:00 -1200"),
            ("0", "UTC time：\n2026-01-01 00:15:00 +0000"),
            ("+20", "UTC+12 time：\n2026-01-01 12:15:00 +1200"),
        ] {
            let reply = render(&cfg, arg, &english, winter);
            assert!(
                reply.as_str().starts_with(expected),
                "{arg:?}: {}",
                reply.as_str()
            );
        }
        assert!(render(&cfg, "Britain (Uk)", &english, summer)
            .as_str()
            .contains("01:15:00 +0100 BST"));
        assert!(render(&cfg, "America/New_York", &english, summer)
            .as_str()
            .contains("20:15:00 -0400 EDT"));
        assert!(render(&cfg, "US", &english, winter)
            .as_str()
            .contains("-0500 EST"));
        Ok(())
    }

    #[test]
    fn python_microseconds_and_locale_directives_preserve_escaped_percents() -> Result<()> {
        let cfg = Settings {
            region: Some("GB".into()),
            date: "%x".into(),
            time: "%X.%f %%f %c".into(),
        };
        let instant = "2026-01-01T00:15:23.100000999Z".parse()?;
        assert_eq!(
            render(&cfg, "UTC", &Catalog::default(), instant).as_str(),
            "UTC time：\n01/01/26 00:15:23.100000 %f Thu Jan  1 00:15:23 2026"
        );
        Ok(())
    }

    #[test]
    fn a_bad_area_or_config_is_reported_and_bad_formats_fall_back_together() -> Result<()> {
        let english = Catalog::default();
        let instant = "2026-01-01T00:15:00Z".parse()?;
        let mut cfg = settings("Invalid/Region");
        assert_eq!(
            render(&cfg, "", &english, instant).as_str(),
            "Check the configured clock region or time zone."
        );
        for arg in ["Made/Up", "../UTC", "UTC+bad", "/etc/localtime"] {
            assert_eq!(
                render(&cfg, arg, &english, instant).as_str(),
                "Invalid argument."
            );
        }
        cfg.time = "%".into();
        assert_eq!(
            render(&cfg, "UTC", &english, instant).as_str(),
            "UTC time：\nThursday 26/01/01 00:15"
        );
        Ok(())
    }
}
