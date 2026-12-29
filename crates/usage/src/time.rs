//! Timestamps without a date library: RFC 3339 / ISO 8601 parsing to Unix seconds and civil dates
//! from day numbers (Howard Hinnant's `days_from_civil` / `civil_from_days`).

/// Seconds since the Unix epoch, now.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month, day) for days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-MM-DD` for days since the epoch.
pub fn date_label(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Parses `2026-12-28T10:11:12.345Z`, `2026-12-28T10:11:12+02:00` or `2026-12-28 10:11:12` (UTC
/// when no offset is given) to Unix seconds. `None` for anything else.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from.checked_add(len)?)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(part).ok()?.parse().ok()
    };
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') || !matches!(b.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    if b.get(13) != Some(&b':') || b.get(16) != Some(&b':') {
        return None;
    }
    let (h, mi, se) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    let offset = match b.get(i) {
        None | Some(b'Z' | b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let oh = num(i + 1, 2)?;
            let om = if b.get(i + 3) == Some(&b':') { num(i + 4, 2)? } else { num(i + 3, 2).unwrap_or(0) };
            let o = oh * 3600 + om * 60;
            if *sign == b'+' { o } else { -o }
        }
        Some(_) => return None,
    };
    let days = days_from_civil(y, mo as u32, d as u32);
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

/// Accepts Unix seconds, milliseconds or an ISO string from a JSON value.
pub fn from_json(v: &serde_json::Value) -> Option<i64> {
    match v {
        serde_json::Value::String(s) => parse_iso8601(s),
        serde_json::Value::Number(n) => {
            let x = n.as_i64()?;
            // Milliseconds after 2001-09-09 are > 1e12; seconds stay below until year 33658.
            Some(if x > 100_000_000_000 { x / 1000 } else { x })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for day in [-1000, 0, 1, 365, 10_957, 20_815, 40_000] {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m, d), day);
        }
        assert_eq!(date_label(0), "1970-01-01");
        assert_eq!(date_label(days_from_civil(2026, 12, 28)), "2026-12-28");
    }

    #[test]
    fn iso_parsing() {
        let base = days_from_civil(2026, 12, 28) * 86_400 + 10 * 3600 + 11 * 60 + 12;
        assert_eq!(parse_iso8601("2026-12-28T10:11:12Z"), Some(base));
        assert_eq!(parse_iso8601("2026-12-28T10:11:12.345Z"), Some(base));
        assert_eq!(parse_iso8601("2026-12-28T12:11:12+02:00"), Some(base));
        assert_eq!(parse_iso8601("2026-12-28T05:11:12-0500"), Some(base));
        assert_eq!(parse_iso8601("2026-12-28 10:11:12"), Some(base));
        for bad in [
            "",
            "2026",
            "2026-13-01T00:00:00Z",
            "2026-12-28T10:11",
            "x026-12-28T10:11:12Z",
            "2026-12-28T10:11:12Q",
            "2026-12-28T1é:11:12Z",
        ] {
            assert_eq!(parse_iso8601(bad), None, "{bad}");
        }
        assert_eq!(from_json(&serde_json::json!(1_700_000_000_000_i64)), Some(1_700_000_000));
        assert_eq!(from_json(&serde_json::json!(1_700_000_000)), Some(1_700_000_000));
    }
}
