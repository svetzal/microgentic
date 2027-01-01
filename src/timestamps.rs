//! How every recorded time is written: RFC 3339 in UTC, with no fraction or
//! one of 3, 6 or 9 digits. Traces, throughput records and session listings
//! share this form, and other programs read them, so it must not change with
//! the date library.
use jiff::Timestamp;
use serde::Serializer;

/// `timestamp` in RFC 3339, with the fewest groups of three fractional digits
/// that lose nothing. Jiff's own form drops trailing zeros (`.12Z`).
fn rfc3339(timestamp: Timestamp) -> String {
    let nanoseconds = timestamp.subsec_nanosecond();
    let format = if nanoseconds == 0 {
        "%Y-%m-%dT%H:%M:%SZ"
    } else if nanoseconds % 1_000_000 == 0 {
        "%Y-%m-%dT%H:%M:%S%.3fZ"
    } else if nanoseconds % 1_000 == 0 {
        "%Y-%m-%dT%H:%M:%S%.6fZ"
    } else {
        "%Y-%m-%dT%H:%M:%S%.9fZ"
    };
    timestamp.strftime(format).to_string()
}

/// For `#[serde(serialize_with = "...")]` on a recorded time.
pub(crate) fn serialize<S: Serializer>(
    timestamp: &Timestamp,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&rfc3339(*timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_with_zero_three_six_or_nine_fractional_digits() {
        for (nanosecond, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (120_000_000, "1970-01-01T00:00:00.120Z"),
            (123_456_000, "1970-01-01T00:00:00.123456Z"),
            (123_456_780, "1970-01-01T00:00:00.123456780Z"),
            (123_456_789, "1970-01-01T00:00:00.123456789Z"),
            (1_000_000_000, "1970-01-01T00:00:01Z"),
            (-880_000_000, "1969-12-31T23:59:59.120Z"),
        ] {
            let timestamp = Timestamp::from_nanosecond(nanosecond).unwrap();
            assert_eq!(rfc3339(timestamp), expected);
        }
    }
}
