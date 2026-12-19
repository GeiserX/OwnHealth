//! The time a FHIR resource states, read as the importer reads it. The store compares a row's
//! timing with it to keep the resource's own effective time while the row still says it.

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde_json::{Map, Value};

use crate::observations::EffectiveTiming;

/// A JSON value Python would call true: not null, false, 0, "" or an empty array or object.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `x.get(key)` when it is truthy.
fn get_truthy<'a>(x: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    x?.get(key).filter(|v| truthy(v))
}

/// The timing an Observation states: `effectiveDateTime`, `effectiveInstant`, the start of
/// `effectivePeriod`, else the `issued` instant. Only an `effective*` value that parsed states the
/// measurement's precision: a time taken from `issued` keeps the unspecified precision.
pub fn observation_timing(r: &Value) -> Option<EffectiveTiming> {
    r.as_object().and_then(resource_timing)
}

/// [`observation_timing`] of a resource held as a map.
pub fn resource_timing(r: &Map<String, Value>) -> Option<EffectiveTiming> {
    let effective = r
        .get("effectiveDateTime")
        .filter(|v| truthy(v))
        .or_else(|| r.get("effectiveInstant").filter(|v| truthy(v)))
        .or_else(|| get_truthy(r.get("effectivePeriod"), "start"));
    parse_timing(effective).or_else(|| parse_datetime(r.get("issued")).map(EffectiveTiming::unspecified))
}

/// FHIR date or dateTime. A date alone becomes 00:00 UTC; a time without zone is invalid FHIR.
pub fn parse_datetime(v: Option<&Value>) -> Option<DateTime<FixedOffset>> {
    let v = v?.as_str().filter(|s| !s.is_empty())?;
    let utc = |d: NaiveDate| -> Option<DateTime<FixedOffset>> {
        if chrono::Datelike::year(&d) < 1 {
            return None;
        }
        Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?).fixed_offset())
    };
    let n = v.chars().count();
    match n {
        4 => utc(NaiveDate::from_ymd_opt(v.trim().parse().ok()?, 1, 1)?),
        7 => utc(NaiveDate::from_ymd_opt(
            v.get(..4)?.trim().parse().ok()?,
            v.get(5..7)?.trim().parse().ok()?,
            1,
        )?),
        10 => utc(fromisoformat_date(v)?),
        _ => fromisoformat_aware(&v.replace('Z', "+00:00")),
    }
}

/// The timing a FHIR date or dateTime is stored with. A full date is a date-only row of that day. A
/// dateTime keeps its instant and its offset, so its local date is the row's date. A year or a month
/// alone, or an offset the store cannot keep, keeps the unspecified precision (the UTC date).
pub fn parse_timing(v: Option<&Value>) -> Option<EffectiveTiming> {
    let at = parse_datetime(v)?;
    let offset = at.offset().local_minus_utc();
    Some(match v?.as_str()?.chars().count() {
        10 => EffectiveTiming::date_only(at, at.date_naive()),
        4 | 7 => EffectiveTiming::unspecified(at),
        _ if offset % 60 == 0 && offset.abs() <= 14 * 3_600 => EffectiveTiming::exact(at),
        _ => EffectiveTiming::unspecified(at),
    })
}

fn digits(s: &str) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok())?
}

/// `date.fromisoformat`: `YYYY-MM-DD` or `YYYYMMDD`.
pub fn fromisoformat_date(s: &str) -> Option<NaiveDate> {
    let (y, m, d) = match s.len() {
        10 if s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' => (s.get(0..4)?, s.get(5..7)?, s.get(8..10)?),
        8 => (s.get(0..4)?, s.get(4..6)?, s.get(6..8)?),
        _ => return None,
    };
    NaiveDate::from_ymd_opt(digits(y)? as i32, digits(m)?, digits(d)?)
}

fn parse_time(t: &str) -> Option<NaiveTime> {
    let (clock, frac) = match t.find(['.', ',']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let parts: Vec<&str> = if clock.contains(':') {
        clock.split(':').collect()
    } else {
        clock
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect()
    };
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.len() != 2) {
        return None;
    }
    let h = digits(parts[0])?;
    let m = parts.get(1).map_or(Some(0), |p| digits(p))?;
    let sec = parts.get(2).map_or(Some(0), |p| digits(p))?;
    let micros = match frac {
        None => 0,
        Some(f) => {
            if parts.len() != 3 || f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let six: String = f.chars().chain(std::iter::repeat('0')).take(6).collect();
            six.parse().ok()?
        }
    };
    NaiveTime::from_hms_micro_opt(h, m, sec, micros)
}

fn parse_offset(z: &str) -> Option<i32> {
    if z == "Z" || z == "z" {
        return Some(0);
    }
    let sign = match z.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &z[1..];
    let (clock, frac) = match body.find('.') {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let parts: Vec<&str> = if clock.contains(':') {
        clock.split(':').collect()
    } else {
        clock
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect()
    };
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.len() != 2) || frac.is_some() {
        return None;
    }
    let h = digits(parts[0])? as i32;
    let m = parts.get(1).map_or(Some(0), |p| digits(p))? as i32;
    let sec = parts.get(2).map_or(Some(0), |p| digits(p))? as i32;
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60 + sec))
}

/// `datetime.fromisoformat(s)` of an aware datetime; None when it does not parse or has no offset.
pub fn fromisoformat_aware(s: &str) -> Option<DateTime<FixedOffset>> {
    let (date_part, rest) = if s.len() > 10 && s.as_bytes().get(4) == Some(&b'-') {
        (s.get(..10)?, s.get(10..)?)
    } else {
        (s.get(..8)?, s.get(8..)?)
    };
    let date = fromisoformat_date(date_part)?;
    let mut chars = rest.chars();
    let sep = chars.next()?;
    if sep.is_ascii_digit() {
        return None;
    }
    let rest = chars.as_str();
    let tz_at = rest.find(['+', '-', 'Z', 'z'])?;
    let time = parse_time(&rest[..tz_at])?;
    let offset = FixedOffset::east_opt(parse_offset(&rest[tz_at..])?)?;
    NaiveDateTime::new(date, time).and_local_timezone(offset).single()
}
