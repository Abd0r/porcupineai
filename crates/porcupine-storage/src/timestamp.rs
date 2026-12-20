//! ISO-8601 UTC timestamp helpers used by the storage layer.
//!
//! All timestamps persisted in SQLite are fixed-width UTC strings produced by
//! [`format_ts`]. Because the representation is fixed-width and zero-padded,
//! lexical ordering in SQL (`ORDER BY updated_at DESC`) matches chronological
//! ordering.

use chrono::{DateTime, SecondsFormat, Utc};

/// Current UTC time formatted for persistence.
pub fn now_iso() -> String {
    format_ts(Utc::now())
}

/// Format a `DateTime<Utc>` as an ISO-8601 UTC string, e.g.
/// `2026-01-02T03:04:05.123456Z`.
///
/// The output is fixed width (`YYYY-MM-DDTHH:MM:SS.ffffffZ`) so that prefix
/// comparison in `ORDER BY` is well defined.
pub fn format_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Parse an ISO-8601 timestamp previously written by [`format_ts`] (or any
/// other RFC-3339 string, e.g. one produced by `chrono`'s serde impl).
pub fn parse_ts(s: &str) -> crate::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            porcupine_core::PorcupineError::Storage(format!("invalid timestamp {s:?}: {e}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn format_is_fixed_width_utc() {
        let dt = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        let s = format_ts(dt);
        assert_eq!(s, "2026-01-02T03:04:05.000000Z");
        assert_eq!(s.len(), 27);
        assert_eq!(parse_ts(&s).unwrap(), dt);
    }

    #[test]
    fn parse_accepts_rfc3339_with_offset_and_roundtrips() {
        let dt = parse_ts("2026-01-02T05:04:05.123456+02:00").unwrap();
        assert_eq!(
            dt,
            Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
                + chrono::Duration::microseconds(123_456)
        );
        assert_eq!(parse_ts(&format_ts(dt)).unwrap(), dt);
    }

    #[test]
    fn parse_rejects_garbage() {
        let err = parse_ts("not-a-timestamp").unwrap_err();
        assert_eq!(err.code(), "storage");
    }

    #[test]
    fn now_iso_is_parseable_and_lexically_ordered() {
        let a = now_iso();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = now_iso();
        assert!(a.len() == 27 && b.len() == 27);
        assert!(parse_ts(&a).is_ok() && parse_ts(&b).is_ok());
        assert!(a <= b, "expected {a} <= {b}");
    }
}
