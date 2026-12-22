use super::*;
use anyhow::Result;

fn elapsed(start: &str, end: &str, language: &Catalog) -> Result<String> {
    let start: Timestamp = start.parse()?;
    let end: Timestamp = end.parse()?;
    let seconds = u64::try_from(end.duration_since(start).as_secs())?;
    Ok(uptime(language, seconds, end))
}

#[test]
fn uptime_counts_whole_utc_anniversaries_from_the_starting_time() -> Result<()> {
    let english = Catalog::default();
    for (start, end, expected) in [
        (
            "2024-01-01T00:00:00Z",
            "2024-01-01T00:00:00Z",
            "less than a day",
        ),
        (
            "2024-12-31T23:59:59+08:00",
            "2025-01-01T00:00:00+08:00",
            "less than a day",
        ),
        (
            "2024-03-09T12:00:00-05:00",
            "2024-03-10T12:00:00-04:00",
            "less than a day",
        ),
        (
            "2024-03-09T12:00:00-05:00",
            "2024-03-10T13:00:00-04:00",
            "1 day",
        ),
        ("2023-12-31T12:00:00Z", "2024-01-12T12:00:00Z", "12 days"),
        ("2024-02-28T12:00:00Z", "2024-03-01T12:00:00Z", "2 days"),
        ("2024-01-31T12:00:00Z", "2024-02-29T11:59:59Z", "28 days"),
        ("2024-01-31T12:00:00Z", "2024-02-29T12:00:00Z", "1 month"),
        ("2023-01-31T12:00:00Z", "2023-02-28T12:00:00Z", "1 month"),
        ("2024-01-31T12:00:00Z", "2024-03-31T12:00:00Z", "2 months"),
        ("2024-02-29T01:00:00Z", "2025-02-28T01:00:00Z", "1 year"),
        (
            "2023-12-15T00:00:00Z",
            "2025-12-16T12:00:00Z",
            "2 years, 1 day",
        ),
    ] {
        assert_eq!(elapsed(start, end, &english)?, expected, "{start} to {end}");
    }
    assert_eq!(
        uptime(&english, u64::MAX, Timestamp::UNIX_EPOCH),
        format!("{} days", u64::MAX / 86_400)
    );
    Ok(())
}

#[test]
fn calendar_uptime_uses_each_catalogs_units_and_separator() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (name, full, days, under_day) in [
        (
            "en",
            "1 year, 2 months, 3 days",
            "12 days",
            "less than a day",
        ),
        ("zh-cn", "1年2个月3天", "12天", "不足1天"),
        ("zh-tw", "1年2個月3天", "12天", "不足1天"),
        ("ja", "1年2か月3日", "12日", "1日未満"),
    ] {
        let language = Catalog::load(dir.path(), Some(name));
        assert_eq!(
            elapsed("2023-05-15T17:30:00Z", "2024-07-18T18:00:00Z", &language)?,
            full
        );
        assert_eq!(uptime(&language, 12 * 86_400, Timestamp::UNIX_EPOCH), days);
        assert_eq!(uptime(&language, 0, Timestamp::UNIX_EPOCH), under_day);
    }
    Ok(())
}
