//! The datetimes botocore hands the durable formatters, as their Python `str()`.
//!
//! botocore parses a REST-JSON timestamp with `parse_timestamp`: an epoch number becomes
//! `datetime.fromtimestamp(value, tzlocal())`, an ISO-8601 string `dateutil.parser.parse`
//! (`Z` -> UTC). The formatters then print `str(dt)` (`json.dumps(default=str)`), `%H:%M:%S`
//! and `(end - start).total_seconds()`, all of which this module derives from the `str()`
//! form: `YYYY-MM-DD HH:MM:SS[.ffffff][+HH:MM]`.
//!
//! `tzlocal()` is read from `TZ` / `/etc/localtime` (TZif). shortcut: the TZif footer rule
//! (instants after the file's last transition, "slim" zoneinfo) and POSIX `TZ` strings are
//! not evaluated; the last transition's offset (or UTC) is used.

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `str(datetime)` for UTC microseconds `us` shown at `offset` seconds east (`None`: naive).
pub fn format(us: i64, offset: Option<i64>) -> String {
    let local = us + offset.unwrap_or(0) * 1_000_000;
    let secs = local.div_euclid(1_000_000);
    let micro = local.rem_euclid(1_000_000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    let sod = secs.rem_euclid(86400);
    let mut s = format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        sod / 3600,
        sod % 3600 / 60,
        sod % 60
    );
    if micro != 0 {
        s.push_str(&format!(".{micro:06}"));
    }
    if let Some(off) = offset {
        let sign = if off < 0 { '-' } else { '+' };
        let a = off.abs();
        s.push_str(&format!("{sign}{:02}:{:02}", a / 3600, a % 3600 / 60));
        if a % 60 != 0 {
            s.push_str(&format!(":{:02}", a % 60));
        }
    }
    s
}

/// `datetime.fromtimestamp(t, tzlocal())`, as `str()`.
pub fn from_epoch(t: f64) -> Option<String> {
    if !t.is_finite() {
        return None;
    }
    let whole = t.trunc();
    let mut us = ((t - whole) * 1e6).round_ties_even() as i64;
    let mut secs = whole as i64;
    if us >= 1_000_000 {
        secs += 1;
        us -= 1_000_000;
    } else if us < 0 {
        secs -= 1;
        us += 1_000_000;
    }
    let total = secs.checked_mul(1_000_000)?.checked_add(us)?;
    Some(format(total, Some(local_offset(secs))))
}

/// A botocore timestamp value (number, numeric string, or ISO-8601 string), as `str()`.
pub fn parse_timestamp(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Number(n) => from_epoch(n.as_f64()?),
        serde_json::Value::String(s) => match s.trim().parse::<f64>() {
            Ok(f) => from_epoch(f),
            Err(_) => parse_iso(s).map(|(us, off)| format(us, off)),
        },
        _ => None,
    }
}

/// `YYYY-MM-DD[T ]HH:MM[:SS[.f]][Z|±HH[:]MM]` -> (UTC micros, offset seconds).
fn parse_iso(s: &str) -> Option<(i64, Option<i64>)> {
    let b = s.trim().as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(b.get(r)?).ok()?.parse().ok()
    };
    if b.len() < 16 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b' ') {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)? as u32, num(8..10)? as u32);
    let (h, mi) = (num(11..13)?, num(14..16)?);
    let mut i = 16;
    let mut sec = 0;
    let mut micro = 0i64;
    if b.get(i) == Some(&b':') {
        sec = num(i + 1..i + 3)?;
        i += 3;
        if b.get(i) == Some(&b'.') {
            let start = i + 1;
            i = start;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            let frac = std::str::from_utf8(&b[start..i]).ok()?;
            let padded: String = format!("{frac:0<6}").chars().take(6).collect();
            micro = padded.parse().ok()?;
        }
    }
    let offset = match b.get(i) {
        None => None,
        Some(b'Z') if i + 1 == b.len() => Some(0),
        Some(c @ (b'+' | b'-')) => {
            let rest = std::str::from_utf8(&b[i + 1..]).ok()?.replace(':', "");
            if rest.len() != 4 {
                return None;
            }
            let v = rest[..2].parse::<i64>().ok()? * 3600 + rest[2..].parse::<i64>().ok()? * 60;
            Some(if *c == b'-' { -v } else { v })
        }
        _ => return None,
    };
    let local = (days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec) * 1_000_000 + micro;
    Some((local - offset.unwrap_or(0) * 1_000_000, offset))
}

/// The `str()` form back to (UTC micros, aware), for `%H:%M:%S` and durations.
pub fn parse_str(s: &str) -> Option<(i64, bool)> {
    let (us, off) = parse_iso(s)?;
    Some((us, off.is_some()))
}

/// `strftime("%H:%M:%S")` of a `str()` form.
pub fn hms(s: &str) -> Option<&str> {
    parse_str(s)?;
    s.get(11..19)
}

/// Seconds east of UTC that `tzlocal()` uses at the UTC instant `t`.
pub fn local_offset(t: i64) -> i64 {
    let data = match std::env::var("TZ") {
        Ok(tz) if tz.is_empty() || tz == "UTC" || tz == "UTC0" || tz == ":UTC" => return 0,
        Ok(tz) => {
            let name = tz.trim_start_matches(':');
            let path = if name.starts_with('/') {
                std::path::PathBuf::from(name)
            } else {
                std::path::Path::new("/usr/share/zoneinfo").join(name)
            };
            std::fs::read(path).ok()
        }
        Err(_) => std::fs::read("/etc/localtime").ok(),
    };
    data.and_then(|d| tzif_offset(&d, t)).unwrap_or(0)
}

/// The UTC offset a TZif file gives for instant `t` (v2+ 64-bit block when present).
pub fn tzif_offset(d: &[u8], t: i64) -> Option<i64> {
    if d.get(0..4)? != b"TZif" {
        return None;
    }
    let be32 = |o: usize| -> Option<i64> {
        Some(i32::from_be_bytes(d.get(o..o + 4)?.try_into().ok()?) as i64)
    };
    let counts = |h: usize| -> Option<[usize; 6]> {
        let mut c = [0usize; 6];
        for (k, slot) in c.iter_mut().enumerate() {
            *slot = usize::try_from(be32(h + 20 + 4 * k)?).ok()?;
        }
        Some(c)
    };
    let [isut, isstd, leap, timecnt, typecnt, charcnt] = counts(0)?;
    let v1_len = timecnt * 5 + typecnt * 6 + charcnt + leap * 8 + isstd + isut;
    let (base, tsize, c) = if d[4] >= b'2' {
        let h2 = 44 + v1_len;
        (h2 + 44, 8usize, counts(h2)?)
    } else {
        (44, 4usize, [isut, isstd, leap, timecnt, typecnt, charcnt])
    };
    let (timecnt, typecnt) = (c[3], c[4]);
    if typecnt == 0 {
        return None;
    }
    let time_at = |k: usize| -> Option<i64> {
        let o = base + k * tsize;
        if tsize == 8 {
            Some(i64::from_be_bytes(d.get(o..o + 8)?.try_into().ok()?))
        } else {
            be32(o)
        }
    };
    let idx_base = base + timecnt * tsize;
    let types_base = idx_base + timecnt;
    let utoff = |ty: usize| be32(types_base + ty * 6);
    let mut ty = None;
    for k in 0..timecnt {
        if time_at(k)? <= t {
            ty = Some(*d.get(idx_base + k)? as usize);
        } else {
            break;
        }
    }
    let ty = match ty {
        Some(ty) => ty,
        // Before the first transition: the first standard-time type (RFC 8536 §3.2).
        None => (0..typecnt)
            .find(|&k| d.get(types_base + k * 6 + 4) == Some(&0))
            .unwrap_or(0),
    };
    utoff(ty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_forms_match_python() {
        assert_eq!(format(0, Some(0)), "1970-01-01 00:00:00+00:00");
        assert_eq!(
            format(1_767_225_600_250_000, Some(0)),
            "2026-01-01 00:00:00.250000+00:00"
        );
        assert_eq!(format(0, Some(19800)), "1970-01-01 05:30:00+05:30");
        assert_eq!(format(0, Some(-3600)), "1969-12-31 23:00:00-01:00");
        assert_eq!(format(0, None), "1970-01-01 00:00:00");
    }

    #[test]
    fn iso_strings_keep_their_zone() {
        let v = serde_json::json!("2026-01-01T00:00:00Z");
        assert_eq!(parse_timestamp(&v).unwrap(), "2026-01-01 00:00:00+00:00");
        let v = serde_json::json!("2026-01-01T10:00:00.5+02:00");
        assert_eq!(
            parse_timestamp(&v).unwrap(),
            "2026-01-01 10:00:00.500000+02:00"
        );
        assert_eq!(
            parse_str("2026-01-01 10:00:00.500000+02:00").unwrap().0,
            1_767_254_400_500_000
        );
        assert_eq!(hms("2026-01-01 10:11:12+02:00"), Some("10:11:12"));
    }

    #[test]
    fn tzif_lookup() {
        // A v1 TZif with one transition at t=100 from type 0 (+0) to type 1 (+3600, dst).
        let mut d = b"TZif".to_vec();
        d.push(0);
        d.extend([0u8; 15]);
        for c in [0u32, 0, 0, 1, 2, 4] {
            d.extend(c.to_be_bytes());
        }
        d.extend(100i32.to_be_bytes());
        d.push(1);
        d.extend(0i32.to_be_bytes());
        d.extend([0, 0]);
        d.extend(3600i32.to_be_bytes());
        d.extend([1, 0]);
        d.extend(b"UTC\0");
        assert_eq!(tzif_offset(&d, 50), Some(0));
        assert_eq!(tzif_offset(&d, 100), Some(3600));
        assert_eq!(tzif_offset(b"nope", 0), None);
    }
}
