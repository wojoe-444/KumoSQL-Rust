//! Malloy timeframes for [`crate::malloy_serving`]: truncation (`x.month`), extraction
//! (`month(x)`, `day_of_week(x)`), offsets (`x + 7 days`) and interval measurement
//! (`days(a to b)`), written as BigQuery SQL the way Malloy's BigQuery dialect writes them.
//!
//! | Malloy | DATE `d` | TIMESTAMP `t` (query timezone `tz`) |
//! |---|---|---|
//! | `x.month` | `DATE_TRUNC(d, MONTH)` | `TIMESTAMP(DATETIME_TRUNC(DATETIME(t, tz), MONTH), tz)` |
//! | `x + 2 months` | `DATE_ADD(d, INTERVAL 2 MONTH)` | `TIMESTAMP(DATETIME_ADD(DATETIME(t, tz), INTERVAL 2 MONTH), tz)` |
//! | `x + 3 hours` | refused | `TIMESTAMP_ADD(t, INTERVAL 3 HOUR)` |
//! | `month(x)` | `EXTRACT(MONTH FROM d)` | `EXTRACT(MONTH FROM DATETIME(t, tz))` |
//! | `days(a to b)` | `FLOOR(TIMESTAMP_DIFF(TIMESTAMP(b), TIMESTAMP(a), HOUR) / 24.0)` | `FLOOR(TIMESTAMP_DIFF(b, a, HOUR) / 24.0)` |
//! | `months(a to b)` | whole calendar months from `a` to `b` | refused (Malloy measures calendar units between dates only) |
//!
//! Truncation, and offsets by days or longer, work in the civil time of the query timezone;
//! offsets by hours, minutes or seconds are exact durations. Weeks start on Sunday (BigQuery's
//! `WEEK`). Without a query timezone (or with UTC) the same values are written with the shorter
//! `TIMESTAMP_TRUNC` / `TIMESTAMP_ADD` where BigQuery has them.

/// A Malloy timeframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TimeUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl TimeUnit {
    /// The unit a Malloy timeframe word names, singular or plural (`month`, `months`).
    pub(crate) fn of(word: &str) -> Option<TimeUnit> {
        let lower = word.to_ascii_lowercase();
        let w = lower.strip_suffix('s').unwrap_or(&lower);
        Some(match w {
            "second" => TimeUnit::Second,
            "minute" => TimeUnit::Minute,
            "hour" => TimeUnit::Hour,
            "day" => TimeUnit::Day,
            "week" => TimeUnit::Week,
            "month" => TimeUnit::Month,
            "quarter" => TimeUnit::Quarter,
            "year" => TimeUnit::Year,
            _ => return None,
        })
    }

    /// Malloy's name of the unit.
    pub(crate) fn name(self) -> &'static str {
        match self {
            TimeUnit::Second => "second",
            TimeUnit::Minute => "minute",
            TimeUnit::Hour => "hour",
            TimeUnit::Day => "day",
            TimeUnit::Week => "week",
            TimeUnit::Month => "month",
            TimeUnit::Quarter => "quarter",
            TimeUnit::Year => "year",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            TimeUnit::Second => "SECOND",
            TimeUnit::Minute => "MINUTE",
            TimeUnit::Hour => "HOUR",
            TimeUnit::Day => "DAY",
            TimeUnit::Week => "WEEK",
            TimeUnit::Month => "MONTH",
            TimeUnit::Quarter => "QUARTER",
            TimeUnit::Year => "YEAR",
        }
    }

    /// Whether a DATE has this unit (`day` and longer).
    pub(crate) fn is_date_unit(self) -> bool {
        self >= TimeUnit::Day
    }
}

/// What a Malloy extraction function (`month(x)`, `day_of_week(x)`) reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtractUnit {
    Unit(TimeUnit),
    DayOfWeek,
    DayOfYear,
}

impl ExtractUnit {
    /// The extraction function `name` (singular or plural unit, `day_of_week`, `day_of_year`).
    pub(crate) fn of(name: &str) -> Option<ExtractUnit> {
        match name.to_ascii_lowercase().as_str() {
            "day_of_week" => Some(ExtractUnit::DayOfWeek),
            "day_of_year" => Some(ExtractUnit::DayOfYear),
            other => TimeUnit::of(other).map(ExtractUnit::Unit),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            ExtractUnit::Unit(u) => u.name(),
            ExtractUnit::DayOfWeek => "day_of_week",
            ExtractUnit::DayOfYear => "day_of_year",
        }
    }

    fn sql(self) -> &'static str {
        match self {
            ExtractUnit::Unit(u) => u.sql(),
            ExtractUnit::DayOfWeek => "DAYOFWEEK",
            ExtractUnit::DayOfYear => "DAYOFYEAR",
        }
    }
}

/// An offset after an optional truncation: `+`/`-` `count` `unit`. `count` is SQL that can stand
/// after `INTERVAL` (a literal or a bracketed expression).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Offset<'a> {
    pub add: bool,
    pub count: &'a str,
    pub unit: TimeUnit,
}

fn tz_literal(tz: &str) -> String {
    format!("'{}'", tz.replace(['\'', '\\'], ""))
}

/// `value` truncated to `trunc`, then moved by `offset`. `date`: `value` is a DATE (only date
/// units reach here), else a TIMESTAMP read in `tz` (`None`: UTC).
pub(crate) fn shift_sql(
    value: &str,
    date: bool,
    tz: Option<&str>,
    trunc: Option<TimeUnit>,
    offset: Option<Offset<'_>>,
) -> String {
    let civil = |base: String, fun: &str| {
        let mut sql = base;
        if let Some(t) = trunc {
            sql = format!("{fun}_TRUNC({sql}, {})", t.sql());
        }
        if let Some(o) = offset {
            let op = if o.add { "ADD" } else { "SUB" };
            sql = format!("{fun}_{op}({sql}, INTERVAL {} {})", o.count, o.unit.sql());
        }
        sql
    };
    if date {
        return civil(value.to_string(), "DATE");
    }
    // Malloy reads a timestamp in the query timezone to truncate it or to move it by days or
    // longer; an offset by hours or less is an exact duration.
    let zoned = trunc.is_some() || offset.is_some_and(|o| o.unit.is_date_unit());
    match tz.filter(|_| zoned) {
        Some(tz) => {
            let tz = tz_literal(tz);
            format!(
                "TIMESTAMP({}, {tz})",
                civil(format!("DATETIME({value}, {tz})"), "DATETIME")
            )
        }
        None => {
            let short = offset.is_none_or(|o| o.unit <= TimeUnit::Day);
            if short {
                // BigQuery's TIMESTAMP_ADD takes days and shorter units; in UTC it equals the
                // civil form
                let mut sql = value.to_string();
                if let Some(t) = trunc {
                    sql = format!("TIMESTAMP_TRUNC({sql}, {})", t.sql());
                }
                if let Some(o) = offset {
                    let op = if o.add { "ADD" } else { "SUB" };
                    sql = format!(
                        "TIMESTAMP_{op}({sql}, INTERVAL {} {})",
                        o.count,
                        o.unit.sql()
                    );
                }
                sql
            } else {
                format!(
                    "TIMESTAMP({})",
                    civil(format!("DATETIME({value})"), "DATETIME")
                )
            }
        }
    }
}

/// `EXTRACT` of `unit` from `value` (a DATE when `date`, else a TIMESTAMP read in `tz`).
pub(crate) fn extract_sql(value: &str, unit: ExtractUnit, date: bool, tz: Option<&str>) -> String {
    let from = match tz {
        Some(tz) if !date => format!("DATETIME({value}, {})", tz_literal(tz)),
        _ => value.to_string(),
    };
    format!("EXTRACT({} FROM {from})", unit.sql())
}

/// How many whole `unit`s from `left` to `right` (negative when `right` is earlier). `date`: both
/// are DATEs, else both TIMESTAMPs. Calendar units (`week` and longer) between dates count whole
/// calendar periods; the rest count elapsed time, rounded down.
pub(crate) fn measure_sql(left: &str, right: &str, unit: TimeUnit, date: bool) -> String {
    if date && unit >= TimeUnit::Week {
        let u = unit.sql();
        let earlier = format!("LEAST({left}, {right})");
        let later = format!("GREATEST({left}, {right})");
        let candidate = format!("DATE_DIFF({later}, {earlier}, {u})");
        let anniversary = format!("DATE_ADD({earlier}, INTERVAL {candidate} {u})");
        let measured =
            format!("({candidate} - CASE WHEN {anniversary} > {later} THEN 1 ELSE 0 END)");
        return format!(
            "CASE WHEN {left} IS NULL OR {right} IS NULL THEN NULL WHEN {right} >= {left} THEN {measured} ELSE -{measured} END"
        );
    }
    let (within, ratio) = match unit {
        TimeUnit::Second => ("MILLISECOND", 1000),
        TimeUnit::Minute => ("SECOND", 60),
        TimeUnit::Hour => ("MINUTE", 60),
        TimeUnit::Day => ("HOUR", 24),
        _ => ("DAY", 7),
    };
    let (l, r) = if date {
        (format!("TIMESTAMP({left})"), format!("TIMESTAMP({right})"))
    } else {
        (left.to_string(), right.to_string())
    };
    format!("FLOOR(TIMESTAMP_DIFF({r}, {l}, {within}) / {ratio}.0)")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn off(add: bool, count: &str, unit: TimeUnit) -> Option<Offset<'_>> {
        Some(Offset { add, count, unit })
    }

    #[test]
    fn units_read_singular_and_plural() {
        assert_eq!(TimeUnit::of("Months"), Some(TimeUnit::Month));
        assert_eq!(TimeUnit::of("day"), Some(TimeUnit::Day));
        assert_eq!(TimeUnit::of("fortnight"), None);
        assert_eq!(ExtractUnit::of("day_of_week"), Some(ExtractUnit::DayOfWeek));
        assert_eq!(
            ExtractUnit::of("hours"),
            Some(ExtractUnit::Unit(TimeUnit::Hour))
        );
        assert_eq!(ExtractUnit::of("weekday"), None);
    }

    #[test]
    fn truncation_and_offsets() {
        use TimeUnit::*;
        assert_eq!(
            shift_sql("d", true, Some("Asia/Tokyo"), Some(Week), None),
            "DATE_TRUNC(d, WEEK)"
        );
        assert_eq!(
            shift_sql("d", true, None, Some(Month), off(false, "1", Month)),
            "DATE_SUB(DATE_TRUNC(d, MONTH), INTERVAL 1 MONTH)"
        );
        assert_eq!(
            shift_sql("t", false, None, Some(Quarter), None),
            "TIMESTAMP_TRUNC(t, QUARTER)"
        );
        assert_eq!(
            shift_sql("t", false, None, None, off(true, "7", Day)),
            "TIMESTAMP_ADD(t, INTERVAL 7 DAY)"
        );
        assert_eq!(
            shift_sql("t", false, None, None, off(true, "2", Month)),
            "TIMESTAMP(DATETIME_ADD(DATETIME(t), INTERVAL 2 MONTH))"
        );
        assert_eq!(
            shift_sql("t", false, Some("America/Chicago"), Some(Day), None),
            "TIMESTAMP(DATETIME_TRUNC(DATETIME(t, 'America/Chicago'), DAY), 'America/Chicago')"
        );
        // hours are exact durations, even under a timezone
        assert_eq!(
            shift_sql(
                "t",
                false,
                Some("America/Chicago"),
                None,
                off(false, "3", Hour)
            ),
            "TIMESTAMP_SUB(t, INTERVAL 3 HOUR)"
        );
        // after a truncation, the whole computation is civil time in the zone
        assert_eq!(
            shift_sql(
                "t",
                false,
                Some("America/Chicago"),
                Some(Day),
                off(true, "3", Hour)
            ),
            "TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(DATETIME(t, 'America/Chicago'), DAY), INTERVAL 3 HOUR), 'America/Chicago')"
        );
    }

    #[test]
    fn extraction_and_measurement() {
        assert_eq!(
            extract_sql("t", ExtractUnit::DayOfWeek, false, Some("Europe/Paris")),
            "EXTRACT(DAYOFWEEK FROM DATETIME(t, 'Europe/Paris'))"
        );
        assert_eq!(
            extract_sql(
                "d",
                ExtractUnit::Unit(TimeUnit::Year),
                true,
                Some("Europe/Paris")
            ),
            "EXTRACT(YEAR FROM d)"
        );
        assert_eq!(
            measure_sql("a", "b", TimeUnit::Day, false),
            "FLOOR(TIMESTAMP_DIFF(b, a, HOUR) / 24.0)"
        );
        assert_eq!(
            measure_sql("a", "b", TimeUnit::Second, true),
            "FLOOR(TIMESTAMP_DIFF(TIMESTAMP(b), TIMESTAMP(a), MILLISECOND) / 1000.0)"
        );
        assert!(measure_sql("a", "b", TimeUnit::Month, true)
            .starts_with("CASE WHEN a IS NULL OR b IS NULL THEN NULL WHEN b >= a THEN (DATE_DIFF(GREATEST(a, b), LEAST(a, b), MONTH) - CASE WHEN DATE_ADD(LEAST(a, b), INTERVAL DATE_DIFF(GREATEST(a, b), LEAST(a, b), MONTH) MONTH) > GREATEST(a, b) THEN 1 ELSE 0 END)"));
    }
}
