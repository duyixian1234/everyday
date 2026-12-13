//! Datetime parsing utilities.
//!
//! Three modules (`email_cache` / `timeline/store` / `timeline/providers`)
//! each previously defined their own `parse_rfc3339` with identical bodies.
//! Centralized here to unify behavior.
//!
//! [`parse_since`] is the shared `--since` flag parser used by both the
//! `timeline` and the new `search` modules
//! ([L012](../../docs/adr/L012-since-query-flag.md),
//! [S006](../../docs/adr/S006-search-module-cli.md)).

use chrono::{DateTime, Local, TimeZone, Utc};

use crate::error::{AgentError, Result};

/// Parse an RFC3339 string into a UTC `DateTime`.
///
/// On failure returns `None` — the caller must handle it explicitly. Do **not**
/// silently fall back to `Utc::now()`, or it becomes impossible to tell
/// "just synced" apart from "watermark corrupted". See
/// [L013](../../docs/adr/L013-from-explicit-error.md).
pub fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Parse an RFC 2822 / IMF-fixdate mail date, tolerating a trailing parenthesised
/// comment such as `(UTC)`.
///
/// Mail servers emit both `Mon, 1 Jan 2026 00:00:00 +0000` and the same value
/// with a zone comment appended; the comment is not part of the grammar, so it is
/// stripped before the first attempt and the raw string is retried as-is.
///
/// Was duplicated between `email.rs` and `timeline/providers.rs`, differing only
/// in the final `with_timezone(&Utc)` — the offset-preserving form is returned
/// here so the caller decides.
pub fn parse_rfc2822(s: &str) -> Option<DateTime<chrono::FixedOffset>> {
    let cleaned = s.split('(').next().unwrap_or("").trim_end();
    DateTime::parse_from_rfc2822(cleaned)
        .ok()
        .or_else(|| DateTime::parse_from_rfc2822(s).ok())
}

/// Parse a "floating" date-time string (no timezone) as local time, returning
/// UTC.
///
/// Order: RFC3339 (carries its own offset) → `%Y-%m-%d %H:%M:%S` →
/// `%Y-%m-%d %H:%M` → `%Y-%m-%d` (midnight). Floating values are interpreted in
/// the machine's local zone, which is what CalDAV `DTSTART` without `TZID` means
/// for our purposes.
///
/// Returns `None` in the spring-forward DST gap, where the local time does not
/// exist; `.earliest()` resolves the fall-back ambiguity
/// ([R004](../../docs/adr/R004-dst-boundary-dates.md)).
///
/// Was duplicated verbatim between `timeline/providers.rs` and `calendar.rs`,
/// with a comment in the latter admitting it was a deliberate copy.
pub fn parse_floating(s: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    const FORMATS: &[&str] = &["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%d"];
    for fmt in FORMATS {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Local
                .from_local_datetime(&ndt)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc));
        }
        if let Ok(nd) = chrono::NaiveDate::parse_from_str(s, fmt)
            && let Some(ndt) = nd.and_hms_opt(0, 0, 0)
        {
            return Local
                .from_local_datetime(&ndt)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc));
        }
    }
    None
}

/// Parse `--since YYYY-MM-DD` or relative duration `30m`/`2h`/`1d`/`7d`
/// into a UTC `DateTime`. Sub-day precision is preserved: `--since 30m`
/// returns `now - 30 minutes`.
///
/// Date form: 00:00 local of that date → UTC.
/// Relative form: `now - duration` (1-minute granularity for `m`, exact
/// for `h`/`d`).
///
/// This was previously a private helper in `timeline.rs`
/// ([L012](../../docs/adr/L012-since-query-flag.md)); moved to `util`
/// so the `search` module can reuse it
/// ([S006](../../docs/adr/S006-search-module-cli.md)).
pub fn parse_since(s: &str) -> Result<DateTime<Utc>> {
    let s = s.trim();
    // 1. Date
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let ndt = d.and_hms_opt(0, 0, 0).ok_or_else(|| {
            AgentError::InvalidArgument(format!("invalid --since '{s}': date-time build failed"))
        })?;
        return Local
            .from_local_datetime(&ndt)
            .earliest()
            .map(|dt| dt.with_timezone(&Utc))
            .ok_or_else(|| {
                AgentError::InvalidArgument(format!("invalid --since '{s}': DST gap on date"))
            });
    }
    // 2. Relative duration
    if s.len() >= 2 {
        let (num, unit) = s.split_at(s.len() - 1);
        if let Ok(n) = num.parse::<u64>() {
            let now_local = Local::now();
            let dt = match unit {
                "m" => now_local - chrono::Duration::minutes(n as i64),
                "h" => now_local - chrono::Duration::hours(n as i64),
                "d" => now_local - chrono::Duration::days(n as i64),
                _ => {
                    return Err(AgentError::InvalidArgument(format!(
                        "invalid --since '{s}', expected YYYY-MM-DD or 30m/2h/1d"
                    )));
                }
            };
            return Ok(dt.with_timezone(&Utc));
        }
    }
    Err(AgentError::InvalidArgument(format!(
        "invalid --since '{s}', expected YYYY-MM-DD or 30m/2h/1d"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_z_suffix_as_utc() {
        let dt = parse_rfc3339("2026-07-11T14:30:00Z").expect("Z must parse");
        // Use parse_from_rfc3339 itself as the oracle to avoid hardcoding a
        // Unix timestamp.
        let expected = DateTime::parse_from_rfc3339("2026-07-11T14:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(dt, expected);
    }

    #[test]
    fn parses_explicit_offset() {
        let dt = parse_rfc3339("2026-07-11T14:30:00+08:00").expect("offset must parse");
        // +08:00 = 06:30 UTC, equivalent to 14:30:00Z minus 8 hours.
        let expected = DateTime::parse_from_rfc3339("2026-07-11T06:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(dt, expected);
    }

    #[test]
    fn invalid_string_returns_none() {
        assert!(parse_rfc3339("not a date").is_none());
        assert!(parse_rfc3339("").is_none());
        assert!(parse_rfc3339("2026-13-99T99:99:99Z").is_none());
    }

    // ---- parse_rfc2822: the comment-stripping tolerance mail depends on ----

    #[test]
    fn parse_rfc2822_accepts_a_trailing_zone_comment() {
        // Real-world form: the "(UTC)" suffix is not part of the grammar.
        assert!(parse_rfc2822("Wed, 08 Jul 2026 08:29:31 +0000 (UTC)").is_some());
    }

    #[test]
    fn parse_rfc2822_accepts_a_bare_date() {
        let dt = parse_rfc2822("Wed, 1 Jul 2026 16:55:11 +0800").expect("must parse");
        assert_eq!(dt.offset().local_minus_utc(), 8 * 3600);
    }

    #[test]
    fn parse_rfc2822_preserves_the_offset() {
        // The offset-preserving form is the point: callers convert themselves.
        let dt = parse_rfc2822("Wed, 01 Jul 2026 00:55:26 -0700").unwrap();
        assert_eq!(dt.offset().local_minus_utc(), -7 * 3600);
    }

    #[test]
    fn parse_rfc2822_rejects_garbage() {
        assert!(parse_rfc2822("invalid date").is_none());
        assert!(parse_rfc2822("").is_none());
    }

    // ---- parse_floating: the four formats cal/mail actually emit ----

    #[test]
    fn parse_floating_handles_all_four_forms() {
        assert!(parse_floating("2026-07-11T14:00:00+08:00").is_some());
        assert!(parse_floating("2026-07-11 14:00:00").is_some());
        assert!(parse_floating("2026-07-11 14:00").is_some());
        assert!(parse_floating("2026-07-11").is_some());
    }

    #[test]
    fn parse_floating_rfc3339_keeps_its_offset() {
        // 14:00 +08:00 is 06:00 UTC regardless of the machine's timezone.
        let dt = parse_floating("2026-07-11T14:00:00+08:00").unwrap();
        assert_eq!(
            dt,
            DateTime::parse_from_rfc3339("2026-07-11T06:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
    }

    #[test]
    fn parse_floating_date_only_is_local_midnight() {
        // A bare date is midnight *local*, which is what CalDAV floating
        // timestamps mean; compare against the same construction.
        let dt = parse_floating("2026-07-11").unwrap();
        let expected = Local
            .from_local_datetime(
                &chrono::NaiveDate::from_ymd_opt(2026, 7, 11)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(dt, expected);
    }

    #[test]
    fn parse_floating_rejects_garbage() {
        assert!(parse_floating("not a date").is_none());
        assert!(parse_floating("2026/07/11").is_none());
    }

    #[test]
    fn parse_since_date_form_returns_utc() {
        let dt = parse_since("2026-07-11").unwrap();
        let now = Utc::now();
        assert!(dt < now);
        assert!(dt < now + chrono::Duration::days(1));
    }

    #[test]
    fn parse_since_duration_days_subtracts() {
        let now = Utc::now();
        let dt = parse_since("1d").unwrap();
        assert!(dt < now);
        assert!(dt > now - chrono::Duration::days(2));
    }

    #[test]
    fn parse_since_duration_minutes_subtracts() {
        let now = Utc::now();
        let dt = parse_since("30m").unwrap();
        let diff = now - dt;
        assert!(diff >= chrono::Duration::minutes(29));
        assert!(diff <= chrono::Duration::minutes(31));
    }

    #[test]
    fn parse_since_invalid_errors() {
        assert!(parse_since("30x").is_err());
        assert!(parse_since("not-a-thing").is_err());
        assert!(parse_since("2026/07/11").is_err());
    }
}
