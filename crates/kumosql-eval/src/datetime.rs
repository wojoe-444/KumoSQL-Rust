//! Date, time, timestamp and interval arithmetic for GoogleSQL values.
//!
//! Every function computes what BigQuery computes or declines (`Unsupported`): where the behaviour is not certain
//! (sub-microsecond digits, a text form BigQuery may or may not accept, a named time zone this build has no
//! database for) nothing is guessed.
//!
//! Time zones are fixed offsets (`UTC`, `+05:30`, `-8`) or IANA names (`America/Los_Angeles`, `Europe/London`,
//! `Asia/Tokyo`) from the tz database `chrono-tz` compiles in (pure Rust, no system files). A civil time a named
//! zone repeats (the hour clocks fall back) or skips (the hour they spring forward) is read with the offset in force
//! before the transition, as BigQuery does. Offsets that are not whole minutes (local mean time before a zone adopted
//! standard time), names that differ from the database only in letter case, and instants after the last transition
//! the compiled database lists with summer time still in use are declined rather than guessed.

use std::sync::OnceLock;

use chrono::{
    Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone,
    Timelike, Weekday,
};
use chrono_tz::Tz;
use regex::Regex;

use crate::error::{anal, rt, unsup, EvalFailure};
use crate::value::{Interval, MICROS_PER_DAY};

type R<T> = Result<T, EvalFailure>;

pub const MICROS_PER_SECOND: i64 = 1_000_000;
pub const MICROS_PER_MINUTE: i64 = 60 * MICROS_PER_SECOND;
pub const MICROS_PER_HOUR: i64 = 3600 * MICROS_PER_SECOND;
pub const TIMESTAMP_MIN: i64 = -62_135_596_800 * 1_000_000;
pub const TIMESTAMP_MAX: i64 = 253_402_300_799 * 1_000_000 + 999_999;
pub const MONTHS_LIMIT: i64 = 120_000;
pub const DAYS_LIMIT: i64 = 3_660_000;
pub const MICROS_LIMIT: i64 = 87_840_000 * 3600 * 1_000_000;

pub const DAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];
pub const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Monday is 0, as Python's `date.weekday()`; the default WEEK starts on Sunday (6).
pub const SUNDAY: u32 = 6;

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

// --- time zones ------------------------------------------------------------------------------------------------

/// A time zone: a fixed offset from UTC in minutes, or a named IANA zone whose offset depends on the instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Zone {
    /// The fixed offset in minutes (0 for a named zone).
    pub minutes: i32,
    /// The IANA zone, when the zone is named.
    pub named: Option<Tz>,
}

/// Instants up to the end of this year are within the transitions the compiled tz database lists for every zone.
const NAMED_ZONE_LAST_YEAR: i32 = 2037;

impl Zone {
    pub const UTC: Zone = Zone {
        minutes: 0,
        named: None,
    };

    /// A fixed offset from UTC.
    pub const fn fixed(minutes: i32) -> Zone {
        Zone {
            minutes,
            named: None,
        }
    }

    /// The IANA zone `tz`.
    pub const fn iana(tz: Tz) -> Zone {
        Zone {
            minutes: 0,
            named: Some(tz),
        }
    }

    /// UTC itself (a named zone that is always UTC, such as `Etc/UTC`, is folded into it by [`zone`]).
    pub fn is_utc(&self) -> bool {
        self.named.is_none() && self.minutes == 0
    }

    /// The offset from UTC, in minutes, at the instant `micros`.
    pub fn offset_at(&self, micros: i64) -> R<i32> {
        let Some(tz) = self.named else {
            return Ok(self.minutes);
        };
        let utc = epoch()
            .checked_add_signed(Duration::microseconds(micros))
            .ok_or_else(|| unsup("timestamp at the ends of the range for time zone arithmetic"))?;
        named_offset_minutes(tz, &tz.offset_from_utc_datetime(&utc), &utc)
    }

    /// The offset from UTC, in minutes, of the civil time `civil` in this zone: a repeated or skipped civil time
    /// takes the offset in force before the transition.
    pub fn offset_for_civil(&self, civil: &NaiveDateTime) -> R<i32> {
        let Some(tz) = self.named else {
            return Ok(self.minutes);
        };
        let offset = match tz.offset_from_local_datetime(civil) {
            LocalResult::Single(o) => o,
            LocalResult::Ambiguous(earlier, later) => {
                // the earlier instant has the offset of before the transition (the larger one)
                let a = earlier.fix().local_minus_utc();
                let b = later.fix().local_minus_utc();
                if a >= b {
                    earlier
                } else {
                    later
                }
            }
            LocalResult::None => {
                // skipped: the offset a day earlier is the one before the transition
                let before = *civil - Duration::days(1);
                tz.offset_from_utc_datetime(&before)
            }
        };
        named_offset_minutes(tz, &offset, civil)
    }
}

fn named_offset_minutes(tz: Tz, offset: &<Tz as TimeZone>::Offset, when: &NaiveDateTime) -> R<i32> {
    if when.year() > NAMED_ZONE_LAST_YEAR && zone_keeps_summer_time(tz) {
        return Err(unsup(format!(
            "time zone {} after {NAMED_ZONE_LAST_YEAR}: the compiled tz database lists its summer time only that far",
            tz.name()
        )));
    }
    let seconds = offset.fix().local_minus_utc();
    if seconds % 60 != 0 {
        return Err(unsup(format!(
            "time zone {} at a time its offset is not whole minutes (local mean time)",
            tz.name()
        )));
    }
    Ok(seconds / 60)
}

/// Whether the zone still switches to summer time in the last year the database fully lists.
fn zone_keeps_summer_time(tz: Tz) -> bool {
    let probe = |month: u32| {
        let at = NaiveDate::from_ymd_opt(NAMED_ZONE_LAST_YEAR, month, 1)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        tz.offset_from_utc_datetime(&at).fix().local_minus_utc()
    };
    probe(1) != probe(7)
}

/// A time zone by GoogleSQL name: `UTC`, an offset (`+05:30`, `-8`, `UTC+3`) or an IANA name.
pub fn zone(name: &str) -> R<Zone> {
    static OFFSET: OnceLock<Regex> = OnceLock::new();
    let text = name.trim();
    if [
        "UTC",
        "Z",
        "ZULU",
        "ETC/UTC",
        "GMT",
        "ETC/GMT",
        "UNIVERSAL",
        "ETC/UNIVERSAL",
        "ETC/ZULU",
        "UCT",
        "ETC/UCT",
    ]
    .contains(&text.to_ascii_uppercase().as_str())
    {
        return Ok(Zone::UTC);
    }
    let offset = re(
        &OFFSET,
        r"(?i)^(?:UTC)?([+-])([0-9]{1,2})(?::?([0-9]{2}))?$",
    );
    if let Some(c) = offset.captures(text) {
        let hours: i32 = c[2].parse().unwrap();
        let minutes: i32 = c.get(3).map_or(0, |m| m.as_str().parse().unwrap());
        if hours > 14 || minutes > 59 {
            return Err(rt(format!("Invalid time zone: {name}")));
        }
        let total = hours * 60 + minutes;
        return Ok(Zone::fixed(if &c[1] == "-" { -total } else { total }));
    }
    if let Ok(tz) = text.parse::<Tz>() {
        return Ok(Zone::iana(tz));
    }
    if chrono_tz::TZ_VARIANTS
        .iter()
        .any(|tz| tz.name().eq_ignore_ascii_case(text))
    {
        return Err(unsup(format!(
            "time zone {text:?}: the name differs from the tz database's only in letter case"
        )));
    }
    Err(unsup(format!(
        "time zone {text:?} is not in the compiled tz database (BigQuery may know it, or reject it)"
    )))
}

fn epoch() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(1970, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}

pub fn datetime_min() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(1, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}

pub fn datetime_max() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(9999, 12, 31)
        .unwrap()
        .and_hms_micro_opt(23, 59, 59, 999_999)
        .unwrap()
}

pub(crate) fn in_range(d: &NaiveDateTime) -> bool {
    *d >= datetime_min() && *d <= datetime_max()
}

pub(crate) fn date_in_range(d: &NaiveDate) -> bool {
    (1..=9999).contains(&d.year())
}

/// The local civil time of a TIMESTAMP in `zone`.
pub fn to_civil(micros: i64, zone: Zone) -> R<NaiveDateTime> {
    let shifted = micros
        .checked_add(zone.offset_at(micros)? as i64 * MICROS_PER_MINUTE)
        .ok_or_else(|| unsup("timestamp at the ends of the range"))?;
    let civil = epoch()
        .checked_add_signed(Duration::microseconds(shifted))
        .ok_or_else(|| unsup("timestamp at the ends of the range for time zone arithmetic"))?;
    if !in_range(&civil) {
        return Err(unsup(
            "timestamp too close to the ends of the range for time zone arithmetic",
        ));
    }
    Ok(civil)
}

/// The TIMESTAMP of a civil time in `zone` (a repeated or skipped civil time uses the offset before the transition).
pub fn from_civil(value: &NaiveDateTime, zone: Zone) -> R<i64> {
    Ok(civil_micros_since_epoch(value) - zone.offset_for_civil(value)? as i64 * MICROS_PER_MINUTE)
}

pub(crate) fn civil_micros_since_epoch(value: &NaiveDateTime) -> i64 {
    let d = *value - epoch();
    d.num_microseconds().unwrap_or(i64::MAX)
}

pub fn check_timestamp(micros: i64) -> R<i64> {
    if !(TIMESTAMP_MIN..=TIMESTAMP_MAX).contains(&micros) {
        return Err(rt("Timestamp out of range"));
    }
    Ok(micros)
}

// --- parsing text ----------------------------------------------------------------------------------------------

fn micros_of_fraction(fraction: Option<&str>) -> R<u32> {
    let Some(f) = fraction else { return Ok(0) };
    if f.is_empty() {
        return Ok(0);
    }
    let mut f = f.to_string();
    if f.len() > 6 {
        if f[6..].bytes().any(|b| b != b'0') {
            return Err(unsup("sub-microsecond precision"));
        }
        f.truncate(6);
    }
    while f.len() < 6 {
        f.push('0');
    }
    Ok(f.parse().unwrap())
}

const TIME_PART: &str = r"([0-9]{1,2}):([0-9]{1,2})(?::([0-9]{1,2})(?:\.([0-9]{1,9}))?)?";

pub fn parse_date(text: &str) -> R<NaiveDate> {
    static DATE: OnceLock<Regex> = OnceLock::new();
    let bad = || rt(format!("Invalid date: '{text}'"));
    let c = re(&DATE, r"^\s*([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})\s*$")
        .captures(text)
        .ok_or_else(bad)?;
    let y: i32 = c[1].parse().unwrap();
    let d =
        NaiveDate::from_ymd_opt(y, c[2].parse().unwrap(), c[3].parse().unwrap()).ok_or_else(bad)?;
    if y < 1 {
        return Err(bad());
    }
    Ok(d)
}

fn leap_second(h: &str, m: &str, s: Option<&str>) -> bool {
    s.is_some_and(|s| s.parse::<u32>() == Ok(60))
        && h.parse::<u32>().unwrap_or(99) < 24
        && m.parse::<u32>().unwrap_or(99) < 60
}

pub fn parse_time(text: &str) -> R<NaiveTime> {
    static TIME: OnceLock<Regex> = OnceLock::new();
    let bad = || rt(format!("Invalid time string \"{text}\""));
    let c = re(&TIME, &format!(r"^\s*{TIME_PART}\s*$"))
        .captures(text)
        .ok_or_else(bad)?;
    let (h, m, s, f) = (
        &c[1],
        &c[2],
        c.get(3).map(|x| x.as_str()),
        c.get(4).map(|x| x.as_str()),
    );
    if leap_second(h, m, s) {
        let seconds =
            (h.parse::<u32>().unwrap() * 3600 + m.parse::<u32>().unwrap() * 60 + 60) % 86400;
        return Ok(NaiveTime::from_hms_opt(seconds / 3600, seconds % 3600 / 60, 0).unwrap());
    }
    NaiveTime::from_hms_micro_opt(
        h.parse().unwrap(),
        m.parse().unwrap(),
        s.map_or(0, |s| s.parse().unwrap()),
        micros_of_fraction(f)?,
    )
    .ok_or_else(bad)
}

pub fn parse_datetime(text: &str) -> R<NaiveDateTime> {
    static DT: OnceLock<Regex> = OnceLock::new();
    let bad = || rt(format!("Invalid datetime string \"{text}\""));
    let c = re(
        &DT,
        &format!(
            r"^\s*([0-9]{{4}})-([0-9]{{1,2}})-([0-9]{{1,2}})(?:(?:[ Tt]|\s+){TIME_PART})?\s*$"
        ),
    )
    .captures(text)
    .ok_or_else(bad)?;
    let y: i32 = c[1].parse().unwrap();
    if y < 1 {
        return Err(bad());
    }
    let date =
        NaiveDate::from_ymd_opt(y, c[2].parse().unwrap(), c[3].parse().unwrap()).ok_or_else(bad)?;
    let Some(h) = c.get(4) else {
        return Ok(date.and_hms_opt(0, 0, 0).unwrap());
    };
    let (h, mi, s, f) = (
        h.as_str(),
        &c[5],
        c.get(6).map(|x| x.as_str()),
        c.get(7).map(|x| x.as_str()),
    );
    if leap_second(h, mi, s) {
        let base = date
            .and_hms_opt(h.parse().unwrap(), mi.parse().unwrap(), 59)
            .ok_or_else(bad)?
            + Duration::seconds(1);
        if !in_range(&base) {
            return Err(unsup("a leap second past the last DATETIME"));
        }
        return Ok(base);
    }
    date.and_hms_micro_opt(
        h.parse().unwrap(),
        mi.parse().unwrap(),
        s.map_or(0, |s| s.parse().unwrap()),
        micros_of_fraction(f)?,
    )
    .ok_or_else(bad)
}

pub fn parse_timestamp(text: &str, default_zone: Zone) -> R<i64> {
    static TS: OnceLock<Regex> = OnceLock::new();
    static LOWER_T: OnceLock<Regex> = OnceLock::new();
    let bad = || rt(format!("Invalid timestamp: '{text}'"));
    let pattern = format!(
        r"^\s*([0-9]{{4}})-([0-9]{{1,2}})-([0-9]{{1,2}})(?:(?:[ T]|\s+){TIME_PART})?\s*(Z|[+-][0-9]{{1,2}}(?::?[0-9]{{2}})?|\s*[A-Za-z_][A-Za-z_/+\-0-9]*)?\s*$"
    );
    let Some(c) = re(&TS, &pattern).captures(text) else {
        if re(&LOWER_T, r"(?i)^\s*[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}t[0-9]").is_match(text) {
            return Err(unsup(
                "a lower-case t between the date and the time of a TIMESTAMP string",
            ));
        }
        return Err(bad());
    };
    let y: i32 = c[1].parse().unwrap();
    if y < 1 {
        return Err(bad());
    }
    let date =
        NaiveDate::from_ymd_opt(y, c[2].parse().unwrap(), c[3].parse().unwrap()).ok_or_else(bad)?;
    let civil = match c.get(4) {
        None => date.and_hms_opt(0, 0, 0).unwrap(),
        Some(h) => {
            let (h, mi, s, f) = (
                h.as_str(),
                &c[5],
                c.get(6).map(|x| x.as_str()),
                c.get(7).map(|x| x.as_str()),
            );
            if leap_second(h, mi, s) {
                let base = date
                    .and_hms_micro_opt(
                        h.parse().unwrap(),
                        mi.parse().unwrap(),
                        59,
                        micros_of_fraction(f)?,
                    )
                    .ok_or_else(bad)?
                    + Duration::seconds(1);
                if !in_range(&base) {
                    return Err(unsup("a leap second past the last TIMESTAMP"));
                }
                base
            } else {
                date.and_hms_micro_opt(
                    h.parse().unwrap(),
                    mi.parse().unwrap(),
                    s.map_or(0, |s| s.parse().unwrap()),
                    micros_of_fraction(f)?,
                )
                .ok_or_else(bad)?
            }
        }
    };
    let tz = match c.get(8) {
        Some(z) => {
            let z = z.as_str().trim();
            if z.eq_ignore_ascii_case("Z") {
                Zone::UTC
            } else {
                zone(z)?
            }
        }
        None => default_zone,
    };
    check_timestamp(from_civil(&civil, tz)?)
}

// --- INTERVAL --------------------------------------------------------------------------------------------------

pub fn check_interval(v: Interval) -> R<Interval> {
    if v.months.abs() > MONTHS_LIMIT {
        return Err(rt(format!(
            "Interval field months '{}' is out of range -{MONTHS_LIMIT} to {MONTHS_LIMIT}",
            v.months
        )));
    }
    if v.days.abs() > DAYS_LIMIT {
        return Err(rt(format!(
            "Interval field days '{}' is out of range -{DAYS_LIMIT} to {DAYS_LIMIT}",
            v.days
        )));
    }
    if v.micros.unsigned_abs() > MICROS_LIMIT as u64 {
        return Err(rt("Interval field nanoseconds is out of range"));
    }
    Ok(v)
}

/// `INTERVAL n <unit>`.
pub fn interval_of(unit: &str, n: i64) -> R<Interval> {
    let ovf = || rt("Interval overflow");
    let v = match unit {
        "YEAR" => Interval::new(n.checked_mul(12).ok_or_else(ovf)?, 0, 0),
        "QUARTER" => Interval::new(n.checked_mul(3).ok_or_else(ovf)?, 0, 0),
        "MONTH" => Interval::new(n, 0, 0),
        "WEEK" => Interval::new(0, n.checked_mul(7).ok_or_else(ovf)?, 0),
        "DAY" => Interval::new(0, n, 0),
        "HOUR" => Interval::new(0, 0, n.checked_mul(MICROS_PER_HOUR).ok_or_else(ovf)?),
        "MINUTE" => Interval::new(0, 0, n.checked_mul(MICROS_PER_MINUTE).ok_or_else(ovf)?),
        "SECOND" => Interval::new(0, 0, n.checked_mul(MICROS_PER_SECOND).ok_or_else(ovf)?),
        "MILLISECOND" => Interval::new(0, 0, n.checked_mul(1000).ok_or_else(ovf)?),
        "MICROSECOND" => Interval::new(0, 0, n),
        "NANOSECOND" => return Err(unsup("INTERVAL in NANOSECOND")),
        other => {
            return Err(anal(format!(
                "INTERVAL does not accept the date part {other}"
            )))
        }
    };
    check_interval(v)
}

pub fn is_interval_unit(unit: &str) -> bool {
    matches!(
        unit,
        "YEAR"
            | "QUARTER"
            | "MONTH"
            | "WEEK"
            | "DAY"
            | "HOUR"
            | "MINUTE"
            | "SECOND"
            | "MILLISECOND"
            | "MICROSECOND"
    )
}

/// `INTERVAL '<text>' <unit>`: the text is an integer (seconds may carry a fraction).
pub fn interval_from_text(text: &str, unit: &str) -> R<Interval> {
    static COUNT: OnceLock<Regex> = OnceLock::new();
    static SECONDS: OnceLock<Regex> = OnceLock::new();
    if !is_interval_unit(unit) {
        return interval_of(unit, 0);
    }
    let t = text.trim();
    if re(&COUNT, r"^[+-]?[0-9]+$").is_match(t) {
        let n: i64 = t
            .parse()
            .map_err(|_| anal(format!("INTERVAL value {t} out of INT64 range")))?;
        return interval_of(unit, n);
    }
    if unit == "SECOND" {
        if let Some(c) = re(&SECONDS, r"^([+-]?)([0-9]+)(?:\.([0-9]+))?$").captures(t) {
            let whole: i64 = c[2]
                .parse()
                .map_err(|_| unsup("INTERVAL seconds beyond INT64"))?;
            let micros = whole
                .checked_mul(MICROS_PER_SECOND)
                .ok_or_else(|| rt("Interval overflow"))?
                + micros_of_fraction(c.get(3).map(|m| m.as_str()))? as i64;
            return check_interval(Interval::new(
                0,
                0,
                if &c[1] == "-" { -micros } else { micros },
            ));
        }
    }
    Err(unsup(format!("INTERVAL text {text:?} for {unit}")))
}

const SPAN_ORDER: [&str; 6] = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"];

/// `INTERVAL '<text>' <start> TO <end>`.
pub fn parse_interval_span(text: &str, start: &str, end: &str) -> R<Interval> {
    static SIGNED_COUNT: OnceLock<Regex> = OnceLock::new();
    static SIGNED_YM: OnceLock<Regex> = OnceLock::new();
    static SIGNED_TIME: OnceLock<Regex> = OnceLock::new();
    let first = SPAN_ORDER.iter().position(|p| *p == start);
    let last = SPAN_ORDER.iter().position(|p| *p == end);
    let (Some(first), Some(last)) = (first, last) else {
        return Err(anal(format!("Invalid INTERVAL range {start} TO {end}")));
    };
    if first >= last {
        return Err(anal(format!("Invalid INTERVAL range {start} TO {end}")));
    }
    let mut pieces = Vec::new();
    if first == 0 {
        pieces.push("ym");
    } else if first == 1 {
        pieces.push("m");
    }
    if first <= 2 && 2 <= last {
        pieces.push("d");
    }
    let time_fields: Vec<usize> = [3usize, 4, 5]
        .into_iter()
        .filter(|f| first <= *f && *f <= last)
        .collect();
    if !time_fields.is_empty() {
        pieces.push("t");
    }
    let parts: Vec<&str> = text.split(' ').collect();
    let cant = || unsup(format!("INTERVAL text {text:?} for {start} TO {end}"));
    if parts.len() != pieces.len() {
        return Err(cant());
    }
    let (mut months, mut days, mut micros) = (0i64, 0i64, 0i64);
    for (piece, part) in pieces.iter().zip(parts) {
        match *piece {
            "ym" => {
                let c = re(&SIGNED_YM, r"^([+-]?)([0-9]+)-([0-9]+)$")
                    .captures(part)
                    .ok_or_else(cant)?;
                let years: i64 = c[2].parse().map_err(|_| cant())?;
                let mons: i64 = c[3].parse().map_err(|_| cant())?;
                if mons > 11 {
                    return Err(unsup("INTERVAL month field above 11 in Y-M"));
                }
                months = years.checked_mul(12).ok_or_else(cant)? + mons;
                if &c[1] == "-" {
                    months = -months;
                }
            }
            "m" | "d" => {
                let c = re(&SIGNED_COUNT, r"^([+-]?)([0-9]+)$")
                    .captures(part)
                    .ok_or_else(cant)?;
                let mut n: i64 = c[2].parse().map_err(|_| cant())?;
                if &c[1] == "-" {
                    n = -n;
                }
                if *piece == "m" {
                    months = n;
                } else {
                    days = n;
                }
            }
            _ => {
                let c = re(
                    &SIGNED_TIME,
                    r"^([+-]?)([0-9]+(?::[0-9]+){0,2}(?:\.[0-9]+)?)$",
                )
                .captures(part)
                .ok_or_else(cant)?;
                let body = &c[2];
                let (whole, fraction) = match body.split_once('.') {
                    Some((w, f)) => (w, Some(f)),
                    None => (body, None),
                };
                let numbers: Vec<&str> = whole.split(':').collect();
                if numbers.len() != time_fields.len()
                    || (fraction.is_some() && *time_fields.last().unwrap() != 5)
                {
                    return Err(cant());
                }
                let mut total: i64 = 0;
                for (index, (field, number)) in time_fields.iter().zip(&numbers).enumerate() {
                    let n: i64 = number.parse().map_err(|_| cant())?;
                    if index > 0 && n > 59 {
                        return Err(unsup("INTERVAL minute or second field above 59"));
                    }
                    let unit = match field {
                        3 => MICROS_PER_HOUR,
                        4 => MICROS_PER_MINUTE,
                        _ => MICROS_PER_SECOND,
                    };
                    total = total
                        .checked_add(n.checked_mul(unit).ok_or_else(cant)?)
                        .ok_or_else(cant)?;
                }
                total += micros_of_fraction(fraction)? as i64;
                micros = if &c[1] == "-" { -total } else { total };
            }
        }
    }
    check_interval(Interval::new(months, days, micros))
}

/// `CAST(STRING AS INTERVAL)`: ISO 8601 (`P1Y2M3DT4H5M6.789S`) or `[sign]Y-M [sign]D [sign]H:M:S[.F]`.
pub fn interval_from_string(text: &str) -> R<Interval> {
    static ISO: OnceLock<Regex> = OnceLock::new();
    static CANON: OnceLock<Regex> = OnceLock::new();
    static COUNT: OnceLock<Regex> = OnceLock::new();
    let invalid = || rt(format!("Invalid INTERVAL value '{text}'"));
    let num = |s: Option<regex::Match>| -> R<i64> {
        s.map_or(Ok(0), |m| m.as_str().parse::<i64>().map_err(|_| invalid()))
    };
    if text.starts_with('P') && text != "P" && text != "PT" && !text.ends_with('T') {
        if let Some(c) = re(
            &ISO,
            r"^P(?:(-?[0-9]+)Y)?(?:(-?[0-9]+)M)?(?:(-?[0-9]+)D)?(?:T(?:(-?[0-9]+)H)?(?:(-?[0-9]+)M)?(?:(-?)([0-9]+)(?:\.([0-9]+))?S)?)?$",
        )
        .captures(text)
        {
            let tail = num(c.get(7))? * MICROS_PER_SECOND + micros_of_fraction(c.get(8).map(|m| m.as_str()))? as i64;
            let tail = if c.get(6).is_some_and(|m| m.as_str() == "-") { -tail } else { tail };
            let micros = num(c.get(4))? * MICROS_PER_HOUR + num(c.get(5))? * MICROS_PER_MINUTE + tail;
            return check_interval(Interval::new(num(c.get(1))? * 12 + num(c.get(2))?, num(c.get(3))?, micros));
        }
    }
    if let Some(c) = re(
        &CANON,
        r"^([+-]?)([0-9]+)-([0-9]+)(?: ([+-]?[0-9]+)(?: ([+-]?)([0-9]+):([0-9]+):([0-9]+)(?:\.([0-9]+))?)?)?$",
    )
    .captures(text)
    {
        let mons = num(c.get(3))?;
        if mons > 11 || c.get(7).is_some() && (num(c.get(7))? > 59 || num(c.get(8))? > 59) {
            return Err(invalid());
        }
        let months = num(c.get(2))? * 12 + mons;
        let mut micros = 0;
        if c.get(6).is_some() {
            micros = num(c.get(6))? * MICROS_PER_HOUR
                + num(c.get(7))? * MICROS_PER_MINUTE
                + num(c.get(8))? * MICROS_PER_SECOND
                + micros_of_fraction(c.get(9).map(|m| m.as_str()))? as i64;
            if c.get(5).is_some_and(|m| m.as_str() == "-") {
                micros = -micros;
            }
        }
        return check_interval(Interval::new(
            if &c[1] == "-" { -months } else { months },
            num(c.get(4))?,
            micros,
        ));
    }
    if text.starts_with('P') || re(&COUNT, r"^[+-]?[0-9]+$").is_match(text) {
        return Err(invalid());
    }
    Err(unsup(format!("CAST of {text:?} to INTERVAL")))
}

fn trunc_div(a: i64, b: i64) -> i64 {
    a / b
}

pub fn interval_divide(v: Interval, divisor: i64) -> R<Interval> {
    if divisor == 0 {
        return Err(rt("division by zero: INTERVAL / 0"));
    }
    if v.months % divisor == 0 && v.days % divisor == 0 {
        return check_interval(Interval::new(
            v.months / divisor,
            v.days / divisor,
            v.micros / divisor,
        ));
    }
    Err(unsup("INTERVAL / INT64 with a month or day remainder"))
}

fn sign_fix_pair(high: i64, low: i64, factor: i64) -> (i64, i64) {
    if high > 0 && low < 0 {
        (high - 1, low + factor)
    } else if high < 0 && low > 0 {
        (high + 1, low - factor)
    } else {
        (high, low)
    }
}

pub fn justify_hours(v: Interval) -> R<Interval> {
    let whole = trunc_div(v.micros, MICROS_PER_DAY);
    let (days, micros) = sign_fix_pair(
        v.days + whole,
        v.micros - whole * MICROS_PER_DAY,
        MICROS_PER_DAY,
    );
    check_interval(Interval::new(v.months, days, micros))
}

pub fn justify_days(v: Interval) -> R<Interval> {
    let whole = trunc_div(v.days, 30);
    let (months, days) = sign_fix_pair(v.months + whole, v.days - whole * 30, 30);
    check_interval(Interval::new(months, days, v.micros))
}

pub fn justify_interval(v: Interval) -> R<Interval> {
    let (mut months, mut days, mut micros) = (v.months, v.days, v.micros);
    let whole = trunc_div(micros, MICROS_PER_DAY);
    days += whole;
    micros -= whole * MICROS_PER_DAY;
    let whole = trunc_div(days, 30);
    months += whole;
    days -= whole * 30;
    if (months > 0 && (days < 0 || (days == 0 && micros < 0)))
        || (months < 0 && (days > 0 || (days == 0 && micros > 0)))
    {
        if days == 0 && micros != 0 {
            return Err(unsup(
                "JUSTIFY_INTERVAL of a month with a time remainder of opposite sign",
            ));
        }
        (months, days) = sign_fix_pair(months, days, 30);
    }
    (days, micros) = sign_fix_pair(days, micros, MICROS_PER_DAY);
    check_interval(Interval::new(months, days, micros))
}

pub fn extract_interval(v: &Interval, part: &str) -> R<i64> {
    let sign = if v.micros < 0 { -1 } else { 1 };
    let rest = v.micros.abs();
    Ok(match part {
        "YEAR" => trunc_div(v.months, 12),
        "MONTH" => v.months - trunc_div(v.months, 12) * 12,
        "DAY" => v.days,
        "HOUR" => trunc_div(v.micros, MICROS_PER_HOUR),
        "MINUTE" => sign * (rest / MICROS_PER_MINUTE % 60),
        "SECOND" => sign * (rest / MICROS_PER_SECOND % 60),
        "MILLISECOND" => sign * (rest % MICROS_PER_SECOND / 1000),
        "MICROSECOND" => sign * (rest % MICROS_PER_SECOND),
        "NANOSECOND" => return Err(unsup("EXTRACT(NANOSECOND FROM INTERVAL)")),
        other => {
            return Err(anal(format!(
                "EXTRACT from INTERVAL does not support {other}"
            )))
        }
    })
}

// --- calendar arithmetic ---------------------------------------------------------------------------------------

fn days_in_month(year: i32, month: u32) -> u32 {
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    };
    (next.unwrap() - NaiveDate::from_ymd_opt(year, month, 1).unwrap()).num_days() as u32
}

/// GoogleSQL month arithmetic: the day is clamped to the end of the month.
pub fn add_months(d: NaiveDate, months: i64) -> R<NaiveDate> {
    let total = (d.year() as i64 * 12 + (d.month() as i64 - 1))
        .checked_add(months)
        .ok_or_else(|| rt("Date out of range"))?;
    let year = total.div_euclid(12);
    if !(1..=9999).contains(&year) {
        return Err(rt("Date out of range"));
    }
    let month = total.rem_euclid(12) as u32 + 1;
    let day = d.day().min(days_in_month(year as i32, month));
    Ok(NaiveDate::from_ymd_opt(year as i32, month, day).unwrap())
}

pub fn add_days(d: NaiveDate, days: i64) -> R<NaiveDate> {
    if days.unsigned_abs() > 4_000_000 {
        return Err(rt("Date out of range"));
    }
    let r = d
        .checked_add_signed(Duration::days(days))
        .ok_or_else(|| rt("Date out of range"))?;
    if !date_in_range(&r) {
        return Err(rt("Date out of range"));
    }
    Ok(r)
}

/// DATE plus `count` of DAY, WEEK, MONTH, QUARTER or YEAR.
pub fn add_date_part(d: NaiveDate, part: &str, count: i64) -> R<NaiveDate> {
    let ovf = || rt("Date out of range");
    match part {
        "DAY" => add_days(d, count),
        "WEEK" => add_days(d, count.checked_mul(7).ok_or_else(ovf)?),
        "MONTH" => add_months(d, count),
        "QUARTER" => add_months(d, count.checked_mul(3).ok_or_else(ovf)?),
        "YEAR" => add_months(d, count.checked_mul(12).ok_or_else(ovf)?),
        other => Err(anal(format!("Unsupported date part {other}"))),
    }
}

pub fn datetime_add_date_part(v: NaiveDateTime, part: &str, count: i64) -> R<NaiveDateTime> {
    let date = add_date_part(v.date(), part, count).map_err(|e| match e {
        EvalFailure::RuntimeError(_) => rt("DATETIME out of range"),
        other => other,
    })?;
    Ok(date.and_time(v.time()))
}

pub fn datetime_add_micros(v: NaiveDateTime, micros: i64) -> R<NaiveDateTime> {
    let r = v
        .checked_add_signed(Duration::microseconds(micros))
        .ok_or_else(|| rt("DATETIME out of range"))?;
    if !in_range(&r) {
        return Err(rt("DATETIME out of range"));
    }
    Ok(r)
}

pub fn micros_of_part(part: &str) -> Option<i64> {
    Some(match part {
        "MICROSECOND" => 1,
        "MILLISECOND" => 1000,
        "SECOND" => MICROS_PER_SECOND,
        "MINUTE" => MICROS_PER_MINUTE,
        "HOUR" => MICROS_PER_HOUR,
        "DAY" => MICROS_PER_DAY,
        _ => return None,
    })
}

/// DATE or DATETIME plus INTERVAL: months (day clamped), then days, then the time part.
pub fn datetime_add_interval(v: NaiveDateTime, i: Interval) -> R<NaiveDateTime> {
    check_interval(i)?;
    let mut value = v;
    let range = || rt("DATETIME out of range");
    if i.months != 0 {
        value = add_months(value.date(), i.months)
            .map_err(|_| range())?
            .and_time(value.time());
    }
    if i.days != 0 {
        value = add_days(value.date(), i.days)
            .map_err(|_| range())?
            .and_time(value.time());
    }
    if i.micros != 0 {
        value = datetime_add_micros(value, i.micros)?;
    }
    Ok(value)
}

/// TIMESTAMP plus INTERVAL: months and days are calendar steps in the time zone, the time part is absolute.
pub fn timestamp_add_interval(micros: i64, i: Interval, zone: Zone) -> R<i64> {
    check_interval(i)?;
    if i.months == 0 && i.days == 0 {
        return check_timestamp(
            micros
                .checked_add(i.micros)
                .ok_or_else(|| rt("Timestamp out of range"))?,
        );
    }
    let civil = to_civil(micros, zone)?;
    let mut date = civil.date();
    let range = || rt("TIMESTAMP out of range");
    if i.months != 0 {
        date = add_months(date, i.months).map_err(|_| range())?;
    }
    if i.days != 0 {
        date = add_days(date, i.days).map_err(|_| range())?;
    }
    let moved = from_civil(&date.and_time(civil.time()), zone)?;
    check_timestamp(moved.checked_add(i.micros).ok_or_else(range)?)
}

pub fn week_start_of(part: &str, start: Option<u32>) -> u32 {
    if part == "ISOWEEK" {
        0
    } else {
        start.unwrap_or(SUNDAY)
    }
}

pub fn weekday0(d: &NaiveDate) -> u32 {
    d.weekday().num_days_from_monday()
}

/// Week of the year: the first `start` weekday of the year begins week 1 (days before it are week 0).
pub fn week_number(d: &NaiveDate, start: u32) -> i64 {
    let yday = d.ordinal0() as i64;
    let relative = ((weekday0(d) as i64 - start as i64) % 7 + 7) % 7;
    (yday + 7 - relative).div_euclid(7)
}

fn ordinal(d: &NaiveDate) -> i64 {
    d.num_days_from_ce() as i64
}

/// Number of `part` boundaries crossed from `b` to `a`.
pub fn date_diff(a: &NaiveDate, b: &NaiveDate, part: &str, start: Option<u32>) -> R<i64> {
    Ok(match part {
        "DAY" => (*a - *b).num_days(),
        "WEEK" | "ISOWEEK" => {
            let ws = week_start_of(part, start) as i64;
            (ordinal(a) - 1 - ws).div_euclid(7) - (ordinal(b) - 1 - ws).div_euclid(7)
        }
        "MONTH" => {
            a.year() as i64 * 12 + a.month() as i64 - (b.year() as i64 * 12 + b.month() as i64)
        }
        "QUARTER" => {
            a.year() as i64 * 4 + (a.month() as i64 - 1) / 3
                - (b.year() as i64 * 4 + (b.month() as i64 - 1) / 3)
        }
        "YEAR" => a.year() as i64 - b.year() as i64,
        "ISOYEAR" => a.iso_week().year() as i64 - b.iso_week().year() as i64,
        other => return Err(anal(format!("Unsupported date part {other}"))),
    })
}

fn civil_micros(v: &NaiveDateTime) -> i64 {
    (*v - datetime_min()).num_microseconds().unwrap_or(i64::MAX)
}

pub fn datetime_diff(
    a: &NaiveDateTime,
    b: &NaiveDateTime,
    part: &str,
    start: Option<u32>,
) -> R<i64> {
    if let Some(unit) = micros_of_part(part) {
        if part != "DAY" {
            return Ok(civil_micros(a).div_euclid(unit) - civil_micros(b).div_euclid(unit));
        }
    }
    date_diff(&a.date(), &b.date(), part, start)
}

pub fn time_micros(t: &NaiveTime) -> i64 {
    t.num_seconds_from_midnight() as i64 * MICROS_PER_SECOND + (t.nanosecond() / 1000) as i64
}

pub fn time_of_micros(micros: i64) -> NaiveTime {
    let m = micros.rem_euclid(MICROS_PER_DAY);
    let secs = (m / MICROS_PER_SECOND) as u32;
    NaiveTime::from_num_seconds_from_midnight_opt(secs, ((m % MICROS_PER_SECOND) * 1000) as u32)
        .unwrap()
}

pub fn time_diff(a: &NaiveTime, b: &NaiveTime, part: &str) -> R<i64> {
    let unit =
        micros_of_part(part).ok_or_else(|| anal(format!("TIME_DIFF does not support {part}")))?;
    let (ta, tb) = (time_micros(a), time_micros(b));
    let boundaries = ta.div_euclid(unit) - tb.div_euclid(unit);
    let whole = trunc_div(ta - tb, unit);
    if boundaries != whole {
        return Err(unsup(
            "TIME_DIFF between times that are not a whole number of units apart",
        ));
    }
    Ok(boundaries)
}

pub fn timestamp_diff(a: i64, b: i64, part: &str) -> R<i64> {
    let unit = micros_of_part(part)
        .ok_or_else(|| anal(format!("TIMESTAMP_DIFF does not support {part}")))?;
    Ok(trunc_div(a - b, unit))
}

pub fn trunc_date(d: &NaiveDate, part: &str, start: Option<u32>) -> R<NaiveDate> {
    let range = || rt("Date out of range");
    Ok(match part {
        "DAY" => *d,
        "WEEK" | "ISOWEEK" => {
            let ws = week_start_of(part, start);
            let back = (weekday0(d) as i64 - ws as i64).rem_euclid(7);
            let r = *d - Duration::days(back);
            if !date_in_range(&r) {
                return Err(range());
            }
            r
        }
        "MONTH" => d.with_day(1).unwrap(),
        "QUARTER" => NaiveDate::from_ymd_opt(d.year(), 3 * ((d.month() - 1) / 3) + 1, 1).unwrap(),
        "YEAR" => NaiveDate::from_ymd_opt(d.year(), 1, 1).unwrap(),
        "ISOYEAR" => {
            let r = NaiveDate::from_isoywd_opt(d.iso_week().year(), 1, Weekday::Mon)
                .ok_or_else(range)?;
            if !date_in_range(&r) {
                return Err(range());
            }
            r
        }
        other => return Err(anal(format!("Unsupported date part {other}"))),
    })
}

pub fn trunc_datetime(v: &NaiveDateTime, part: &str, start: Option<u32>) -> R<NaiveDateTime> {
    if let Some(unit) = micros_of_part(part) {
        if part != "DAY" {
            let m = time_micros(&v.time());
            return Ok(v.date().and_time(time_of_micros(m - m % unit)));
        }
    }
    Ok(trunc_date(&v.date(), part, start)?
        .and_hms_opt(0, 0, 0)
        .unwrap())
}

pub fn trunc_time(t: &NaiveTime, part: &str) -> R<NaiveTime> {
    let unit =
        micros_of_part(part).ok_or_else(|| anal(format!("TIME_TRUNC does not support {part}")))?;
    let m = time_micros(t);
    Ok(time_of_micros(m - m % unit))
}

pub fn trunc_timestamp(micros: i64, part: &str, start: Option<u32>, zone: Zone) -> R<i64> {
    let civil = to_civil(micros, zone)?;
    if part == "MICROSECOND" {
        return Ok(micros);
    }
    if matches!(part, "MILLISECOND" | "SECOND" | "MINUTE" | "HOUR") {
        let unit = micros_of_part(part).unwrap();
        return Ok(micros - time_micros(&civil.time()) % unit);
    }
    check_timestamp(from_civil(&trunc_datetime(&civil, part, start)?, zone)?)
}

pub fn last_day(d: &NaiveDate, part: &str, start: Option<u32>) -> R<NaiveDate> {
    let range = || rt("Date out of range");
    Ok(match part {
        "MONTH" => d.with_day(days_in_month(d.year(), d.month())).unwrap(),
        "QUARTER" => {
            let month = 3 * ((d.month() - 1) / 3) + 3;
            NaiveDate::from_ymd_opt(d.year(), month, days_in_month(d.year(), month)).unwrap()
        }
        "YEAR" => NaiveDate::from_ymd_opt(d.year(), 12, 31).unwrap(),
        "WEEK" | "ISOWEEK" => {
            let r = trunc_date(d, part, start)? + Duration::days(6);
            if !date_in_range(&r) {
                return Err(range());
            }
            r
        }
        "ISOYEAR" => {
            let next = NaiveDate::from_isoywd_opt(d.iso_week().year() + 1, 1, Weekday::Mon)
                .ok_or_else(range)?;
            let r = next - Duration::days(1);
            if !date_in_range(&r) {
                return Err(range());
            }
            r
        }
        other => {
            return Err(anal(format!(
                "LAST_DAY does not support the date part {other}"
            )))
        }
    })
}

pub fn extract_date_part(d: &NaiveDate, part: &str, start: Option<u32>) -> R<i64> {
    Ok(match part {
        "YEAR" => d.year() as i64,
        "ISOYEAR" => d.iso_week().year() as i64,
        "QUARTER" => (d.month() as i64 - 1) / 3 + 1,
        "MONTH" => d.month() as i64,
        "WEEK" => week_number(d, start.unwrap_or(SUNDAY)),
        "ISOWEEK" => d.iso_week().week() as i64,
        "DAY" => d.day() as i64,
        "DAYOFWEEK" => (d.weekday().number_from_monday() % 7 + 1) as i64,
        "DAYOFYEAR" => d.ordinal() as i64,
        other => {
            return Err(anal(format!(
                "EXTRACT does not support {other} from a date"
            )))
        }
    })
}

pub fn extract_time_part(t: &NaiveTime, part: &str) -> R<i64> {
    Ok(match part {
        "HOUR" => t.hour() as i64,
        "MINUTE" => t.minute() as i64,
        "SECOND" => t.second() as i64,
        "MILLISECOND" => (t.nanosecond() / 1_000_000) as i64,
        "MICROSECOND" => (t.nanosecond() / 1000) as i64,
        other => {
            return Err(anal(format!(
                "EXTRACT does not support {other} from a time"
            )))
        }
    })
}

pub const MAX_GENERATED: usize = 10_000;

pub fn generate_dates(
    start: NaiveDate,
    end: NaiveDate,
    step: i64,
    part: &str,
) -> R<Vec<NaiveDate>> {
    if step == 0 {
        return Err(rt("Sequence step cannot be 0."));
    }
    let beyond = |d: &NaiveDate| if step > 0 { *d > end } else { *d < end };
    let edge = || unsup("GENERATE_DATE_ARRAY running into the end of the DATE range");
    let mut out = Vec::new();
    let mut k: i64 = 0;
    loop {
        let current = add_date_part(start, part, k.checked_mul(step).ok_or_else(edge)?)
            .map_err(|_| edge())?;
        if beyond(&current) {
            break;
        }
        out.push(current);
        if out.len() > MAX_GENERATED {
            return Err(unsup("a generated array of this size"));
        }
        k += 1;
    }
    if matches!(part, "MONTH" | "QUARTER" | "YEAR") && start.day() > 28 {
        let mut chained = Vec::new();
        let mut current = start;
        while !beyond(&current) && chained.len() <= out.len() {
            chained.push(current);
            current = add_date_part(current, part, step).map_err(|_| edge())?;
        }
        if chained != out {
            return Err(unsup(
                "GENERATE_DATE_ARRAY stepping months from a day above 28",
            ));
        }
    }
    Ok(out)
}

pub fn generate_timestamps(start: i64, end: i64, step: i64, part: &str) -> R<Vec<i64>> {
    if step == 0 {
        return Err(rt("Sequence step cannot be 0."));
    }
    let unit = micros_of_part(part)
        .ok_or_else(|| anal(format!("GENERATE_TIMESTAMP_ARRAY does not support {part}")))?;
    let delta = step
        .checked_mul(unit)
        .ok_or_else(|| unsup("GENERATE_TIMESTAMP_ARRAY step beyond INT64"))?;
    let mut out = Vec::new();
    let mut current = start;
    while if delta > 0 {
        current <= end
    } else {
        current >= end
    } {
        out.push(current);
        if out.len() > MAX_GENERATED {
            return Err(unsup("a generated array of this size"));
        }
        match current.checked_add(delta) {
            Some(n) if (TIMESTAMP_MIN..=TIMESTAMP_MAX).contains(&n) => current = n,
            _ => break,
        }
    }
    Ok(out)
}

pub const UNIX_DATE_MIN: i64 = -719_162;
pub const UNIX_DATE_MAX: i64 = 2_932_896;

pub fn date_from_unix_date(days: i64) -> R<NaiveDate> {
    if !(UNIX_DATE_MIN..=UNIX_DATE_MAX).contains(&days) {
        return Err(rt(format!("Invalid DATE value {days}")));
    }
    Ok(NaiveDate::from_ymd_opt(1970, 1, 1).unwrap() + Duration::days(days))
}

pub fn unix_date(d: &NaiveDate) -> i64 {
    (*d - NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()).num_days()
}

// --- FORMAT_* ----------------------------------------------------------------------------------------------------

fn token_re() -> &'static Regex {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    re(&TOKEN, r"(?s)%(E(?:[0-9]+|\*)[SfY]|Ez|[A-Za-z%])|(\s+)|(.)")
}

fn year_text(year: i32) -> R<String> {
    if year < 1000 {
        return Err(unsup("a year below 1000 under %Y (padding not documented)"));
    }
    Ok(year.to_string())
}

const DATE_ONLY: &str = "AaBbhCdejmQUuWwVGgYyDFx";
const TIME_ONLY: &str = "HIklMPpRSTX";

/// FORMAT_DATE / FORMAT_TIME / FORMAT_DATETIME / FORMAT_TIMESTAMP: the documented elements, else `Unsupported`.
/// `stamp` is `(micros, zone)` for a TIMESTAMP.
pub fn format_elements(
    fmt: &str,
    kind: &str,
    day: Option<NaiveDate>,
    tod: Option<NaiveTime>,
    stamp: Option<(i64, Zone)>,
) -> R<String> {
    let mut out = String::new();
    for c in token_re().captures_iter(fmt) {
        if let Some(code) = c.get(1) {
            out.push_str(&element(code.as_str(), kind, day, tod, stamp)?);
        } else if c.get(3).is_some_and(|m| m.as_str() == "%") {
            return Err(unsup("a format string with a stray %"));
        } else {
            out.push_str(c.get(0).unwrap().as_str());
        }
    }
    Ok(out)
}

fn two(n: i64) -> String {
    format!("{n:02}")
}

fn element(
    code: &str,
    kind: &str,
    day: Option<NaiveDate>,
    tod: Option<NaiveTime>,
    stamp: Option<(i64, Zone)>,
) -> R<String> {
    match code {
        "%" => return Ok("%".into()),
        "n" => return Ok("\n".into()),
        "t" => return Ok("\t".into()),
        _ => {}
    }
    let single = code.len() == 1;
    let needs_date = (single && (DATE_ONLY.contains(code) || code == "c"))
        || (code.starts_with('E') && code.ends_with('Y'));
    let needs_time = (single && (TIME_ONLY.contains(code) || code == "c"))
        || (code.starts_with('E') && (code.ends_with('S') || code.ends_with('f')));
    if (needs_date && day.is_none()) || (needs_time && tod.is_none()) {
        return Err(unsup(format!("format element %{code} on a {kind}")));
    }
    if matches!(code, "Z" | "z" | "s" | "Ez") {
        let Some((micros, zone)) = stamp else {
            return Err(unsup(format!("format element %{code} on a {kind}")));
        };
        if code == "s" {
            return Ok(micros.div_euclid(MICROS_PER_SECOND).to_string());
        }
        let offset = zone.offset_at(micros)?;
        let sign = if offset < 0 { '-' } else { '+' };
        let (h, m) = (offset.abs() / 60, offset.abs() % 60);
        return match code {
            "z" => Ok(format!("{sign}{h:02}{m:02}")),
            "Ez" => Ok(format!("{sign}{h:02}:{m:02}")),
            _ => {
                if zone.is_utc() {
                    Ok("UTC".into())
                } else if zone.named.is_some() {
                    Err(unsup(
                        "%Z in a named time zone (its abbreviation is not certain)",
                    ))
                } else {
                    Err(unsup("%Z in a fixed-offset time zone"))
                }
            }
        };
    }
    if let (Some(d), true) = (day, needs_date) {
        let wd = weekday0(&d) as usize;
        let month = d.month() as usize;
        return Ok(match code {
            "A" => DAY_NAMES[wd].to_string(),
            "a" => DAY_NAMES[wd][..3].to_string(),
            "B" => MONTH_NAMES[month - 1].to_string(),
            "b" | "h" => MONTH_NAMES[month - 1][..3].to_string(),
            "C" => two(d.year() as i64 / 100),
            "d" => two(d.day() as i64),
            "e" => format!("{:2}", d.day()),
            "j" => format!("{:03}", d.ordinal()),
            "m" => two(month as i64),
            "Q" => ((month - 1) / 3 + 1).to_string(),
            "U" => two(week_number(&d, SUNDAY)),
            "W" => two(week_number(&d, 0)),
            "u" => d.weekday().number_from_monday().to_string(),
            "w" => (d.weekday().number_from_monday() % 7).to_string(),
            "V" => two(d.iso_week().week() as i64),
            "G" => year_text(d.iso_week().year())?,
            "g" => two((d.iso_week().year() % 100) as i64),
            "Y" => year_text(d.year())?,
            "E4Y" => format!("{:04}", d.year()),
            "y" => two((d.year() % 100) as i64),
            "D" | "x" => format!(
                "{}/{}/{}",
                two(month as i64),
                two(d.day() as i64),
                two((d.year() % 100) as i64)
            ),
            "F" => format!(
                "{}-{}-{}",
                year_text(d.year())?,
                two(month as i64),
                two(d.day() as i64)
            ),
            "c" => {
                let t = tod.unwrap();
                format!(
                    "{} {} {:2} {}:{}:{} {}",
                    &DAY_NAMES[wd][..3],
                    &MONTH_NAMES[month - 1][..3],
                    d.day(),
                    two(t.hour() as i64),
                    two(t.minute() as i64),
                    two(t.second() as i64),
                    year_text(d.year())?
                )
            }
            _ => return Err(unsup(format!("format element %{code}"))),
        });
    }
    if let (Some(t), true) = (tod, needs_time) {
        let h = t.hour() as i64;
        return Ok(match code {
            "H" => two(h),
            "I" => two((h + 11) % 12 + 1),
            "k" => format!("{h:2}"),
            "l" => format!("{:2}", (h + 11) % 12 + 1),
            "M" => two(t.minute() as i64),
            "S" => two(t.second() as i64),
            "p" => if h < 12 { "AM" } else { "PM" }.into(),
            "P" => if h < 12 { "am" } else { "pm" }.into(),
            "R" => format!("{}:{}", two(h), two(t.minute() as i64)),
            "T" | "X" => format!(
                "{}:{}:{}",
                two(h),
                two(t.minute() as i64),
                two(t.second() as i64)
            ),
            _ if code.starts_with('E') => {
                let digits = &code[1..code.len() - 1];
                let n: usize = match digits.parse() {
                    Ok(n) if (1..=9).contains(&n) => n,
                    _ => return Err(unsup(format!("format element %{code}"))),
                };
                let mut fraction = format!("{:06}", t.nanosecond() / 1000);
                while fraction.len() < n {
                    fraction.push('0');
                }
                fraction.truncate(n);
                if code.ends_with('f') {
                    fraction
                } else {
                    format!("{}.{}", two(t.second() as i64), fraction)
                }
            }
            _ => return Err(unsup(format!("format element %{code}"))),
        });
    }
    Err(unsup(format!("format element %{code}")))
}

// --- PARSE_* -----------------------------------------------------------------------------------------------------

#[derive(Default)]
struct Fields {
    year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
    yday: Option<u32>,
    weekday: Option<u32>,
    hour: Option<u32>,
    hour12: Option<u32>,
    pm: Option<bool>,
    minute: Option<u32>,
    second: Option<u32>,
    micro: Option<u32>,
    offset: Option<i32>,
    date: bool,
    time: bool,
    has_offset: bool,
}

enum Tok {
    Elem(String),
    Space,
    Lit(char),
}

fn tokens(fmt: &str) -> R<Vec<Tok>> {
    let mut out = Vec::new();
    for c in token_re().captures_iter(fmt) {
        if let Some(code) = c.get(1) {
            let expansion = match code.as_str() {
                "F" => Some("%Y-%m-%d"),
                "T" => Some("%H:%M:%S"),
                "R" => Some("%H:%M"),
                "D" => Some("%m/%d/%y"),
                _ => None,
            };
            match expansion {
                Some(e) => out.extend(tokens(e)?),
                None => out.push(Tok::Elem(code.as_str().to_string())),
            }
        } else if c.get(2).is_some() {
            out.push(Tok::Space);
        } else {
            let ch = c.get(3).unwrap().as_str().chars().next().unwrap();
            if ch == '%' {
                return Err(unsup("a format string with a stray %"));
            }
            out.push(Tok::Lit(ch));
        }
    }
    Ok(out)
}

fn failed(text: &str) -> EvalFailure {
    rt(format!("Failed to parse input string \"{text}\""))
}

fn digits(
    text: &[char],
    pos: usize,
    low: i64,
    high: i64,
    limit: usize,
    original: &str,
) -> R<(i64, usize)> {
    let mut end = pos;
    while end < text.len() && end - pos < limit && text[end].is_ascii_digit() {
        end += 1;
    }
    if end == pos {
        return Err(failed(original));
    }
    let value: i64 = text[pos..end].iter().collect::<String>().parse().unwrap();
    if value < low || value > high {
        return Err(failed(original));
    }
    Ok((value, end))
}

fn word_at(text: &[char], pos: usize) -> (String, usize) {
    let mut end = pos;
    while end < text.len() && text[end].is_ascii_alphabetic() {
        end += 1;
    }
    (
        text[pos..end]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase(),
        end,
    )
}

fn parse_fields(fmt: &str, original: &str) -> R<Fields> {
    let text: Vec<char> = original.chars().collect();
    let mut f = Fields::default();
    let mut pos = 0;
    while pos < text.len() && text[pos].is_whitespace() {
        pos += 1;
    }
    for tok in tokens(fmt)? {
        match tok {
            Tok::Space => {
                while pos < text.len() && text[pos].is_whitespace() {
                    pos += 1;
                }
            }
            Tok::Lit(ch) => {
                if pos < text.len() && text[pos] == ch {
                    pos += 1;
                } else if pos < text.len() && text[pos].to_lowercase().eq(ch.to_lowercase()) {
                    return Err(unsup("a literal matched only by ignoring case"));
                } else {
                    return Err(failed(original));
                }
            }
            Tok::Elem(code) => match code.as_str() {
                "%" => {
                    if pos < text.len() && text[pos] == '%' {
                        pos += 1;
                    } else {
                        return Err(failed(original));
                    }
                }
                "Y" => {
                    let (v, e) = digits(&text, pos, 1, 9999, 4, original)?;
                    f.year = Some(v as i32);
                    pos = e;
                    f.date = true;
                }
                "y" => {
                    let (v, e) = digits(&text, pos, 0, 99, 2, original)?;
                    f.year = Some(if v < 69 {
                        2000 + v as i32
                    } else {
                        1900 + v as i32
                    });
                    pos = e;
                    f.date = true;
                }
                "m" => {
                    let (v, e) = digits(&text, pos, 1, 12, 2, original)?;
                    f.month = Some(v as u32);
                    pos = e;
                    f.date = true;
                }
                "d" | "e" => {
                    if code == "e" && pos < text.len() && text[pos] == ' ' {
                        pos += 1;
                    }
                    let (v, e) = digits(&text, pos, 1, 31, 2, original)?;
                    f.day = Some(v as u32);
                    pos = e;
                    f.date = true;
                }
                "j" => {
                    let (v, e) = digits(&text, pos, 1, 366, 3, original)?;
                    f.yday = Some(v as u32);
                    pos = e;
                    f.date = true;
                }
                "b" | "h" | "B" => {
                    let (w, e) = word_at(&text, pos);
                    let full = code == "B";
                    let names: Vec<String> =
                        MONTH_NAMES.iter().map(|m| m.to_ascii_lowercase()).collect();
                    if let Some(i) = names.iter().position(|n| *n == w) {
                        if !full && w != "may" {
                            return Err(unsup("%b over a full month name"));
                        }
                        f.month = Some(i as u32 + 1);
                    } else if let Some(i) = names.iter().position(|n| n[..3] == w) {
                        if full {
                            return Err(unsup("%B over an abbreviated month name"));
                        }
                        f.month = Some(i as u32 + 1);
                    } else {
                        return Err(failed(original));
                    }
                    pos = e;
                    f.date = true;
                }
                "a" | "A" => {
                    let (w, e) = word_at(&text, pos);
                    let full = code == "A";
                    let names: Vec<String> =
                        DAY_NAMES.iter().map(|m| m.to_ascii_lowercase()).collect();
                    if let Some(i) = names.iter().position(|n| *n == w) {
                        if !full {
                            return Err(unsup("%a over a full weekday name"));
                        }
                        f.weekday = Some(i as u32);
                    } else if let Some(i) = names.iter().position(|n| n[..3] == w) {
                        if full {
                            return Err(unsup("%A over an abbreviated weekday name"));
                        }
                        f.weekday = Some(i as u32);
                    } else {
                        return Err(failed(original));
                    }
                    pos = e;
                    f.date = true;
                }
                "H" => {
                    let (v, e) = digits(&text, pos, 0, 23, 2, original)?;
                    f.hour = Some(v as u32);
                    pos = e;
                    f.time = true;
                }
                "I" => {
                    let (v, e) = digits(&text, pos, 1, 12, 2, original)?;
                    f.hour12 = Some(v as u32);
                    pos = e;
                    f.time = true;
                }
                "M" => {
                    let (v, e) = digits(&text, pos, 0, 59, 2, original)?;
                    f.minute = Some(v as u32);
                    pos = e;
                    f.time = true;
                }
                "S" => {
                    let (v, e) = digits(&text, pos, 0, 59, 2, original)?;
                    f.second = Some(v as u32);
                    pos = e;
                    f.time = true;
                }
                "p" => {
                    let w: String = text[pos..(pos + 2).min(text.len())]
                        .iter()
                        .collect::<String>()
                        .to_ascii_lowercase();
                    if w != "am" && w != "pm" {
                        return Err(failed(original));
                    }
                    f.pm = Some(w == "pm");
                    pos += 2;
                    f.time = true;
                }
                "E*S" => {
                    let (v, e) = digits(&text, pos, 0, 59, 2, original)?;
                    f.second = Some(v as u32);
                    pos = e;
                    if pos < text.len() && text[pos] == '.' {
                        let mut end = pos + 1;
                        while end < text.len() && text[end].is_ascii_digit() {
                            end += 1;
                        }
                        if end == pos + 1 {
                            return Err(failed(original));
                        }
                        let frac: String = text[pos + 1..end].iter().collect();
                        f.micro = Some(micros_of_fraction(Some(&frac))?);
                        pos = end;
                    }
                    f.time = true;
                }
                "z" | "Ez" => {
                    let rest: String = text[pos..].iter().collect();
                    static Z: OnceLock<Regex> = OnceLock::new();
                    static EZ: OnceLock<Regex> = OnceLock::new();
                    let pattern = if code == "z" {
                        re(&Z, r"^([+-])([0-9]{2}):?([0-9]{2})")
                    } else {
                        re(&EZ, r"^([+-])([0-9]{2}):([0-9]{2})")
                    };
                    let c = pattern.captures(&rest).ok_or_else(|| failed(original))?;
                    let (hh, mm): (i32, i32) = (c[2].parse().unwrap(), c[3].parse().unwrap());
                    if mm > 59 || hh > 23 || (code == "z" && c[0].contains(':')) {
                        return Err(failed(original));
                    }
                    let minutes = hh * 60 + mm;
                    f.offset = Some(if &c[1] == "-" { -minutes } else { minutes });
                    pos += c[0].chars().count();
                    f.has_offset = true;
                }
                other => return Err(unsup(format!("parse element %{other}"))),
            },
        }
    }
    while pos < text.len() && text[pos].is_whitespace() {
        pos += 1;
    }
    if pos != text.len() {
        return Err(failed(original));
    }
    Ok(f)
}

fn civil_date(f: &Fields, text: &str) -> R<NaiveDate> {
    let year = f.year.unwrap_or(1970);
    let d = if let Some(yday) = f.yday {
        if f.month.is_some() || f.day.is_some() {
            return Err(unsup("%j together with a month or day"));
        }
        let leap = days_in_month(year, 2) == 29;
        if yday > if leap { 366 } else { 365 } {
            return Err(failed(text));
        }
        NaiveDate::from_ymd_opt(year, 1, 1).unwrap() + Duration::days(yday as i64 - 1)
    } else {
        NaiveDate::from_ymd_opt(year, f.month.unwrap_or(1), f.day.unwrap_or(1))
            .ok_or_else(|| failed(text))?
    };
    if let Some(w) = f.weekday {
        if weekday0(&d) != w {
            return Err(unsup("a weekday name that does not match the date"));
        }
    }
    Ok(d)
}

fn civil_time(f: &Fields) -> R<NaiveTime> {
    let hour = if let Some(h12) = f.hour12 {
        if f.hour.is_some() || f.pm.is_none() {
            return Err(unsup("%I without %p, or with %H"));
        }
        h12 % 12 + if f.pm == Some(true) { 12 } else { 0 }
    } else {
        if f.pm.is_some() {
            return Err(unsup("%p without %I"));
        }
        f.hour.unwrap_or(0)
    };
    Ok(NaiveTime::from_hms_micro_opt(
        hour,
        f.minute.unwrap_or(0),
        f.second.unwrap_or(0),
        f.micro.unwrap_or(0),
    )
    .unwrap())
}

pub fn parse_date_fmt(fmt: &str, text: &str) -> R<NaiveDate> {
    let f = parse_fields(fmt, text)?;
    if f.time || f.has_offset {
        return Err(unsup("PARSE_DATE with time or offset elements"));
    }
    civil_date(&f, text)
}

pub fn parse_time_fmt(fmt: &str, text: &str) -> R<NaiveTime> {
    let f = parse_fields(fmt, text)?;
    if f.date || f.has_offset {
        return Err(unsup("PARSE_TIME with date or offset elements"));
    }
    civil_time(&f)
}

pub fn parse_datetime_fmt(fmt: &str, text: &str) -> R<NaiveDateTime> {
    let f = parse_fields(fmt, text)?;
    if f.has_offset {
        return Err(unsup("PARSE_DATETIME with a time zone element"));
    }
    Ok(civil_date(&f, text)?.and_time(civil_time(&f)?))
}

pub fn parse_timestamp_fmt(fmt: &str, text: &str, zone: Zone) -> R<i64> {
    let f = parse_fields(fmt, text)?;
    let civil = civil_date(&f, text)?.and_time(civil_time(&f)?);
    if let Some(offset) = f.offset {
        return check_timestamp(
            civil_micros_since_epoch(&civil) - offset as i64 * MICROS_PER_MINUTE,
        );
    }
    check_timestamp(from_civil(&civil, zone)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timestamps_with_offsets() {
        let t = parse_timestamp("2020-01-01 00:00:00+01", Zone::UTC).unwrap();
        assert_eq!(t, 1_577_833_200_000_000);
        // midnight in New York (EST, -5) is 05:00 UTC
        assert_eq!(
            parse_timestamp("2020-01-01 America/New_York", Zone::UTC).unwrap(),
            1_577_854_800_000_000
        );
        assert!(zone("Europe/Paris").unwrap().named.is_some());
        for unknown in ["europe/paris", "Mars/Phobos"] {
            assert!(
                matches!(zone(unknown), Err(EvalFailure::Unsupported(_))),
                "{unknown}"
            );
        }
        assert_eq!(zone("+05:30").unwrap().minutes, 330);
        assert!(zone("Etc/UTC").unwrap().is_utc());
    }

    #[test]
    fn week_numbers() {
        let d = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(); // a Monday
        assert_eq!(week_number(&d, SUNDAY), 0);
        assert_eq!(week_number(&d, 0), 1);
        let a = NaiveDate::from_ymd_opt(2024, 1, 8).unwrap();
        assert_eq!(date_diff(&a, &d, "WEEK", None).unwrap(), 1);
    }

    #[test]
    fn formats_and_parses() {
        let d = NaiveDate::from_ymd_opt(2024, 3, 5).unwrap();
        assert_eq!(
            format_elements("%Y/%m/%d %A", "DATE", Some(d), None, None).unwrap(),
            "2024/03/05 Tuesday"
        );
        assert_eq!(parse_date_fmt("%Y%m%d", "20240305").unwrap(), d);
    }
}
