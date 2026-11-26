//! `samcli.commands.logs.logs_context.parse_time` over `samcli.lib.utils.time.parse_date`
//! (`dateparser.parse` with a UTC relative base), reduced to the forms the help text
//! documents: absolute timestamps (`2018-01-01 10:10:10`, ISO 8601 with `T`, fractional
//! seconds and a `Z` / `+HH:MM` offset, a bare date), epoch seconds, `now`, `today`,
//! `yesterday`, `tomorrow` and `<n> <unit> ago` / `in <n> <unit>`.
// shortcut: dateparser also reads month names, other languages and many more layouts;
// those are refused here as "Unable to parse the time provided by ...".

use super::pyfmt::days_from_civil;

/// Milliseconds since the epoch (UTC) of `s`, relative forms counted from `now_ms`.
pub fn parse_date(s: &str, now_ms: i64) -> Option<i64> {
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    match t.as_str() {
        "now" | "today" => return Some(now_ms),
        "yesterday" => return Some(now_ms - 86_400_000),
        "tomorrow" => return Some(now_ms + 86_400_000),
        _ => {}
    }
    if let Some(ms) = relative(&t, now_ms) {
        // Python's `datetime` spans years 1..=9999; dateparser gives up beyond that.
        return Some(ms).filter(|ms| (DATETIME_MIN_MS..=DATETIME_MAX_MS).contains(ms));
    }
    if let Some(ms) = timestamp(&t) {
        return Some(ms);
    }
    absolute(&t)
}

/// dateparser's `get_date_from_timestamp` (`^(\d{10})(\d{3})?(\d{3})?(?![^.])`): ten
/// digits of epoch seconds, then optional milliseconds and microseconds, then the end or a
/// `.` (what follows the `.` is ignored). `to_timestamp` keeps whole milliseconds.
// shortcut: dateparser reads the seconds as local wall time and samcli then treats that
// naive time as UTC, so off UTC the result moves by the zone offset; here it is UTC.
fn timestamp(t: &str) -> Option<i64> {
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    let tail = &t[digits..];
    if !(tail.is_empty() || tail.starts_with('.')) {
        return None;
    }
    let d = &t[..digits];
    let (secs, millis) = match digits {
        10 => (d, "0"),
        13 | 16 => (&d[..10], &d[10..13]),
        _ => return None,
    };
    Some(secs.parse::<i64>().ok()? * 1000 + millis.parse::<i64>().ok()?)
}

/// `datetime.min` / `datetime.max` (as UTC) in epoch milliseconds.
const DATETIME_MIN_MS: i64 = -62_135_596_800_000;
const DATETIME_MAX_MS: i64 = 253_402_300_799_999;

fn unit_ms(u: &str) -> Option<i64> {
    let u = u.trim_end_matches('.');
    Some(match u {
        "s" | "sec" | "secs" | "second" | "seconds" => 1000,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
        "d" | "day" | "days" => 86_400_000,
        "w" | "week" | "weeks" => 7 * 86_400_000,
        _ => return None,
    })
}

/// `10m ago`, `5 mins ago`, `1 hour 30 minutes ago`, `in 2 days`.
fn relative(t: &str, now_ms: i64) -> Option<i64> {
    let (body, sign) = if let Some(b) = t.strip_suffix("ago") {
        (b.trim(), -1)
    } else {
        (t.strip_prefix("in ")?.trim(), 1)
    };
    // Split `10m` into `10 m`, then read `<n> <unit>` pairs.
    let mut tokens: Vec<String> = Vec::new();
    for w in body.split_whitespace() {
        let w = w.trim_end_matches(',');
        if w == "and" {
            continue;
        }
        let digits: String = w.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && digits.len() < w.len() {
            tokens.push(digits.clone());
            tokens.push(w[digits.len()..].to_owned());
        } else {
            tokens.push(w.to_owned());
        }
    }
    if tokens.is_empty() || tokens.len() % 2 != 0 {
        return None;
    }
    // Checked: a huge count is user input, and refused like any other unparsable time.
    let mut total = 0i64;
    for pair in tokens.chunks(2) {
        let n: i64 = if pair[0] == "a" || pair[0] == "an" {
            1
        } else {
            pair[0].parse().ok()?
        };
        total = total.checked_add(n.checked_mul(unit_ms(&pair[1])?)?)?;
    }
    now_ms.checked_add(sign * total)
}

/// `YYYY-MM-DD[( |T)HH:MM[:SS[.ffffff]]][Z|(+|-)HH[:]MM]`.
fn absolute(t: &str) -> Option<i64> {
    let re = regex::Regex::new(
        r"^(\d{4})-(\d{1,2})-(\d{1,2})(?:[ t](\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?)?\s*(z|utc|[+-]\d{2}:?\d{2})?$",
    )
    .ok()?;
    let c = re.captures(t)?;
    let num = |i: usize| c.get(i).map(|m| m.as_str().parse::<i64>().unwrap_or(0));
    let (y, mo, d) = (num(1)?, num(2)? as u32, num(3)? as u32);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let (h, mi, s) = (
        num(4).unwrap_or(0),
        num(5).unwrap_or(0),
        num(6).unwrap_or(0),
    );
    if h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let frac_ms = c
        .get(7)
        .map(|m| {
            let f = format!("{:0<3}", m.as_str());
            f[..3].parse::<i64>().unwrap_or(0)
        })
        .unwrap_or(0);
    let offset_min = match c.get(8).map(|m| m.as_str()) {
        None | Some("z") | Some("utc") => 0,
        Some(o) => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            let digits: String = o.chars().filter(char::is_ascii_digit).collect();
            let hh: i64 = digits[..2].parse().ok()?;
            let mm: i64 = digits[2..].parse().ok()?;
            sign * (hh * 60 + mm)
        }
    };
    let days = days_from_civil(y, mo, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + s - offset_min * 60;
    Some(secs * 1000 + frac_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_and_relative() {
        let now = 1_704_067_200_000;
        assert_eq!(parse_date("2024-01-01 00:00:00", now), Some(now));
        assert_eq!(
            parse_date("2024-01-01T01:00:00Z", now),
            Some(now + 3_600_000)
        );
        assert_eq!(parse_date("2024-01-01T01:00:00+01:00", now), Some(now));
        assert_eq!(parse_date("2024-01-01", now), Some(now));
        assert_eq!(parse_date("10m ago", now), Some(now - 600_000));
        assert_eq!(parse_date("5mins ago", now), Some(now - 300_000));
        assert_eq!(parse_date("1 hour ago", now), Some(now - 3_600_000));
        assert_eq!(parse_date("not a time at all", now), None);
    }

    #[test]
    fn epoch_timestamps_like_dateparser() {
        let now = 1_704_067_200_000;
        assert_eq!(parse_date("1700000000", now), Some(1_700_000_000_000));
        assert_eq!(parse_date("1700000000123", now), Some(1_700_000_000_123));
        assert_eq!(parse_date("1700000000123456", now), Some(1_700_000_000_123));
        assert_eq!(parse_date("1700000000.75", now), Some(1_700_000_000_000));
        for s in [
            "170000000",
            "17000000001",
            "170000000012",
            "17000000001234567",
        ] {
            assert_eq!(parse_date(s, now), None, "{s}");
        }
    }

    #[test]
    fn huge_relative_times_do_not_overflow() {
        let now = 1_704_067_200_000;
        assert_eq!(parse_date("99999999999999 weeks ago", now), None);
        assert_eq!(parse_date("9223372036854775807 seconds ago", now), None);
        assert_eq!(parse_date("in 15250 weeks", i64::MAX - 1), None);
        assert_eq!(parse_date("100000000000 days ago", now), None);
        assert_eq!(parse_date("1000000 days ago", now), None);
        assert!(parse_date("700000 days ago", now).is_some());
    }
}
