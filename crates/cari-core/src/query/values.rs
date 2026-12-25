//! Size and date value parsing.

use chrono::{
    DateTime, Datelike, Days, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc,
};

use super::{Cmp, TimeRange};

const FILETIME_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
const TICKS_PER_SEC: i64 = 10_000_000;

/// UTC instant to Windows FILETIME (100 ns ticks since 1601-01-01 UTC).
pub fn utc_to_filetime(dt: DateTime<Utc>) -> i64 {
    (dt.timestamp() + FILETIME_UNIX_EPOCH_SECS)
        .saturating_mul(TICKS_PER_SEC)
        .saturating_add(i64::from(dt.timestamp_subsec_nanos() / 100))
}

/// Local wall-clock time to FILETIME. An ambiguous time (DST fall-back) resolves to
/// the earlier instant; a nonexistent time (DST gap) resolves to the first valid
/// local minute after the gap.
pub fn local_to_filetime(dt: NaiveDateTime) -> i64 {
    let mut probe = dt;
    for _ in 0..=(24 * 60) {
        match Local.from_local_datetime(&probe) {
            LocalResult::Single(t) => return utc_to_filetime(t.with_timezone(&Utc)),
            LocalResult::Ambiguous(a, b) => return utc_to_filetime(a.min(b).with_timezone(&Utc)),
            LocalResult::None => match probe.checked_add_signed(chrono::Duration::minutes(1)) {
                Some(next) => probe = next,
                None => break,
            },
        }
    }
    utc_to_filetime(Utc.from_utc_datetime(&dt))
}

fn midnight_filetime(d: NaiveDate) -> i64 {
    local_to_filetime(d.and_time(chrono::NaiveTime::MIN))
}

// ---------- operators ----------

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

fn split_op(s: &str) -> (Op, &str) {
    for (p, op) in [
        (">=", Op::Ge),
        ("<=", Op::Le),
        (">", Op::Gt),
        ("<", Op::Lt),
        ("=", Op::Eq),
    ] {
        if let Some(rest) = s.strip_prefix(p) {
            return (op, rest);
        }
    }
    (Op::Eq, s)
}

// ---------- size ----------

fn parse_size_number(s: &str) -> Option<u64> {
    let s = s.trim().to_lowercase();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    if num.is_empty() {
        return None;
    }
    let mult: u64 = match unit.trim() {
        "" | "b" => 1,
        "kb" => 1 << 10,
        "mb" => 1 << 20,
        "gb" => 1 << 30,
        "tb" => 1 << 40,
        _ => return None,
    };
    if num.contains('.') {
        let n: f64 = num.parse().ok()?;
        let v = n * mult as f64;
        (v.is_finite() && v < u64::MAX as f64).then_some(v as u64)
    } else {
        num.parse::<u64>().ok()?.checked_mul(mult)
    }
}

/// Parse a `size:` value: `5mb`, `>100mb`, `<=1gb`, `1kb..2kb`.
pub fn parse_size(value: &str) -> Option<Cmp<u64>> {
    if let Some(i) = value.find("..") {
        let a = parse_size_number(&value[..i])?;
        let b = parse_size_number(&value[i + 2..])?;
        return Some(Cmp::Between(a.min(b), a.max(b)));
    }
    let (op, rest) = split_op(value.trim());
    let n = parse_size_number(rest)?;
    Some(match op {
        Op::Lt => Cmp::Lt(n),
        Op::Le => Cmp::Le(n),
        Op::Gt => Cmp::Gt(n),
        Op::Ge => Cmp::Ge(n),
        Op::Eq => Cmp::Eq(n),
    })
}

// ---------- dates ----------

/// A calendar period `[start, end)` in local dates.
type Period = (NaiveDate, NaiveDate);

fn month_start(y: i32, m: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(y, m, 1)
}

fn next_month(d: NaiveDate) -> Option<NaiveDate> {
    if d.month() == 12 {
        month_start(d.year() + 1, 1)
    } else {
        month_start(d.year(), d.month() + 1)
    }
}

fn digits(p: &str, lens: &[usize]) -> Option<u32> {
    if lens.contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) {
        p.parse().ok()
    } else {
        None
    }
}

fn parse_period(s: &str, today: NaiveDate) -> Option<Period> {
    let s = s.trim().to_lowercase();
    match s.as_str() {
        "today" | "hari-ini" => return Some((today, today.checked_add_days(Days::new(1))?)),
        "yesterday" | "semalam" => return Some((today.checked_sub_days(Days::new(1))?, today)),
        "thisweek" | "this-week" | "minggu-ini" => {
            let back = u64::from(today.weekday().num_days_from_monday());
            let start = today.checked_sub_days(Days::new(back))?;
            return Some((start, start.checked_add_days(Days::new(7))?));
        }
        "thismonth" | "this-month" | "bulan-ini" => {
            let start = today.with_day(1)?;
            return Some((start, next_month(start)?));
        }
        "thisyear" | "this-year" | "tahun-ini" => {
            let start = month_start(today.year(), 1)?;
            return Some((start, month_start(today.year() + 1, 1)?));
        }
        _ => {}
    }
    let parts: Vec<&str> = s.split('-').collect();
    let year = digits(parts.first()?, &[4])? as i32;
    match parts.len() {
        1 => Some((month_start(year, 1)?, month_start(year + 1, 1)?)),
        2 => {
            let start = month_start(year, digits(parts[1], &[1, 2])?)?;
            Some((start, next_month(start)?))
        }
        3 => {
            let start = NaiveDate::from_ymd_opt(
                year,
                digits(parts[1], &[1, 2])?,
                digits(parts[2], &[1, 2])?,
            )?;
            Some((start, start.checked_add_days(Days::new(1))?))
        }
        _ => None,
    }
}

fn range_of(p: Period) -> TimeRange {
    TimeRange {
        start: midnight_filetime(p.0),
        end: midnight_filetime(p.1),
    }
}

/// Parse a `modified:` / `created:` value into a half-open FILETIME range, using
/// `now` (local) for the keywords. `>d` means after the whole period `d`, `>=d`
/// from its start, `<d` before its start, `<=d` up to its end.
pub fn parse_time_range(value: &str, now: DateTime<Local>) -> Option<TimeRange> {
    let today = now.date_naive();
    if let Some(i) = value.find("..") {
        let a = parse_period(&value[..i], today)?;
        let b = parse_period(&value[i + 2..], today)?;
        // Order the periods so a reversed range covers both.
        let (start, end) = (a.0.min(b.0), a.1.max(b.1));
        return Some(range_of((start, end)));
    }
    let (op, rest) = split_op(value.trim());
    let r = range_of(parse_period(rest, today)?);
    Some(match op {
        Op::Eq => r,
        Op::Gt => TimeRange {
            start: r.end,
            end: i64::MAX,
        },
        Op::Ge => TimeRange {
            start: r.start,
            end: i64::MAX,
        },
        Op::Lt => TimeRange {
            start: i64::MIN,
            end: r.start,
        },
        Op::Le => TimeRange {
            start: i64::MIN,
            end: r.end,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_epochs() {
        assert_eq!(
            utc_to_filetime(Utc.timestamp_opt(0, 0).unwrap()),
            116_444_736_000_000_000
        );
    }

    #[test]
    fn size_values() {
        assert_eq!(parse_size("5mb"), Some(Cmp::Eq(5 << 20)));
        assert_eq!(parse_size("<=1.5KB"), Some(Cmp::Le(1536)));
        assert_eq!(parse_size(">=2 gb"), Some(Cmp::Ge(2 << 30)));
        assert_eq!(parse_size("2kb..1kb"), Some(Cmp::Between(1024, 2048)));
        assert_eq!(parse_size("100"), Some(Cmp::Eq(100)));
        assert_eq!(parse_size(">abc"), None);
        assert_eq!(parse_size("5xb"), None);
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("99999999999999999999tb"), None);
    }
}
