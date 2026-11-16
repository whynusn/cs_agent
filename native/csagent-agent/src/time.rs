//! Small RFC 3339 helpers without pulling a full date-time runtime.

use std::time::{SystemTime, UNIX_EPOCH};

/// Current UTC time formatted as RFC 3339 with second precision.
pub fn now_rfc3339() -> String {
    unix_to_rfc3339(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_secs())
            .unwrap_or(0),
    )
}

/// Current UTC time plus `seconds`.
pub fn now_plus_seconds(seconds: u64) -> String {
    unix_to_rfc3339(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_secs() + seconds)
            .unwrap_or(seconds),
    )
}

/// Convert Unix seconds to a compact RFC 3339 UTC timestamp.
pub fn unix_to_rfc3339(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_known_unix_time() {
        assert_eq!(unix_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_to_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
