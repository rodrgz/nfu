use std::time::SystemTime;

/// The current time in UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn now_utc_iso8601() -> String {
    humantime::format_rfc3339_seconds(SystemTime::now()).to_string()
}
