//! Calendar checks: a table with a period column is complete, unduplicated, continuous and
//! fresh against a calendar definition.
//!
//! Reporting tables keyed by week or fiscal period break quietly when a period is missing,
//! repeated or out of sequence. [`PeriodCalendar`] generates one zero-row BigQuery query per
//! rule over a named table and period column, with the calendar named by a [`CalendarSource`]:
//!
//! | Rule | Rows returned |
//! | --- | --- |
//! | [`CalendarRule::Coverage`] | each calendar period that overlaps `[from, to]` and has no row (`missing_period`), or a note that the range runs past the calendar (`range_outside_calendar`) |
//! | [`CalendarRule::Duplicates`] | each (entity, period) with more than one row (`duplicate_period`) |
//! | [`CalendarRule::Continuity`] | each hole between two consecutive present periods of one entity (`gap`), and rows whose period is `NULL` (`null_period`) or in no calendar period (`outside_calendar`) |
//! | [`CalendarRule::Freshness`] | one row when the latest period is more than `max_lag` periods behind the period that holds `CURRENT_DATE()` (`stale`), the table has no dated rows (`no_periods`) or today is not in the calendar (`today_outside_calendar`) |
//!
//! **The calendar decides what "consecutive" means.** Periods are numbered by the calendar's own
//! order (`ROW_NUMBER` over the period start), and two periods are consecutive when their numbers
//! differ by one. Nothing adds seven days and assumes 52 weeks a year:
//!
//! * [`CalendarSource::IsoWeek`]: ISO 8601 weeks (Monday to Sunday), labelled
//!   `<ISOYEAR>-W<ISOWEEK>` from `EXTRACT(ISOYEAR ...)` and `EXTRACT(ISOWEEK ...)`. Whether a year
//!   has 52 or 53 weeks follows from those functions.
//! * [`CalendarSource::FiscalYearStarts`]: a week-aligned fiscal calendar (a retail 4-5-4, 4-4-5
//!   or 5-4-4 calendar groups weeks into months, which does not change which weeks exist) given
//!   by the date each fiscal year starts. A year runs to the day before the next start, so a
//!   53-week year is simply one whose two start dates are 371 days apart. The last listed date
//!   only closes the previous year.
//! * [`CalendarSource::Table`]: a calendar table with a period key, first date and last date
//!   (inclusive) per period, for any granularity (weeks, fiscal months).
//!
//! The period column holds a `DATE` inside the period (or, for a calendar table with
//! [`PeriodValue::Key`], the calendar's period key). [`CalendarIntegrity`] checks a calendar
//! table itself, because a duplicated, overlapping or holed calendar would make every other
//! result wrong.
//!
//! Freshness reads `CURRENT_DATE()` (UTC), so the same data can pass today and fail later. Its
//! description and script header say so. Every other rule depends on the data only.
//!
//! Text only: nothing is executed, and generating a query is not evidence that it ran.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::typed::{
    fresh, ident, invalid, key_aliases, require_column, require_columns, require_table,
};
pub use crate::typed::{BusinessAssertion, BusinessCheckSql, TypedCheckError};

/// The check kind of [`PeriodCalendar`] in [`BusinessCheckSql::kind`].
pub const KIND: &str = "period_calendar";

/// The check kind of [`CalendarIntegrity`] in [`BusinessCheckSql::kind`].
pub const INTEGRITY_KIND: &str = "calendar_integrity";

/// The most fiscal year start dates in one definition.
pub const MAX_YEAR_STARTS: usize = 128;

/// The most weeks a fiscal year may have. Only a guard against a mistyped start date: a year
/// longer than this is refused, any length up to it (52, 53, ...) is read as written.
pub const MAX_WEEKS_PER_YEAR: u32 = 60;

/// What a period column holds, for a [`CalendarSource::Table`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodValue {
    /// A `DATE` inside the period. It is matched to the period whose `start` and `end` hold it.
    Date,
    /// The calendar's own period key, matched with `=`.
    Key,
}

/// Where the periods come from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CalendarSource {
    /// ISO 8601 weeks. The period column is a `DATE` inside the week.
    IsoWeek,
    /// Week-aligned fiscal years given by their start dates (`YYYY-MM-DD`, ascending). The
    /// period column is a `DATE` inside the week.
    FiscalYearStarts {
        /// The start date of every fiscal year, then the start of the year after the last.
        year_starts: Vec<String>,
    },
    /// A calendar table with one row per period.
    Table {
        /// The BigQuery table path of the calendar.
        table: String,
        /// The period key column.
        key: String,
        /// The first date of the period.
        start: String,
        /// The last date of the period, inclusive.
        end: String,
        /// What the checked table's period column holds.
        period_value: PeriodValue,
    },
}

/// One fiscal year of a [`CalendarSource::FiscalYearStarts`] definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FiscalYear {
    /// The first day, `YYYY-MM-DD`.
    pub start: String,
    /// The number of weeks until the next start date.
    pub weeks: u32,
}

impl CalendarSource {
    /// The fiscal years a [`CalendarSource::FiscalYearStarts`] defines, with the week count each
    /// date range gives. Empty for other sources.
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] when the dates are malformed, not strictly ascending, or
    /// a year is not a whole number of weeks.
    pub fn fiscal_years(&self) -> Result<Vec<FiscalYear>, TypedCheckError> {
        let CalendarSource::FiscalYearStarts { year_starts } = self else {
            return Ok(Vec::new());
        };
        if year_starts.len() < 2 {
            return Err(invalid(
                "calendar.year_starts",
                "at least two dates are required: each year start and the start after the last year",
            ));
        }
        if year_starts.len() > MAX_YEAR_STARTS {
            return Err(invalid("calendar.year_starts", "too many year start dates"));
        }
        let days: Vec<i64> = year_starts
            .iter()
            .map(|d| {
                parse_date(d).ok_or(invalid(
                    "calendar.year_starts",
                    "dates must be real dates written YYYY-MM-DD",
                ))
            })
            .collect::<Result<_, _>>()?;
        let mut years = Vec::with_capacity(days.len() - 1);
        for (pair, text) in days.windows(2).zip(year_starts) {
            let span = pair[1] - pair[0];
            if span <= 0 {
                return Err(invalid(
                    "calendar.year_starts",
                    "dates must be strictly ascending",
                ));
            }
            if span % 7 != 0 {
                return Err(invalid(
                    "calendar.year_starts",
                    "every fiscal year must be a whole number of weeks",
                ));
            }
            let weeks = (span / 7) as u32;
            if weeks > MAX_WEEKS_PER_YEAR {
                return Err(invalid(
                    "calendar.year_starts",
                    "a fiscal year is longer than the sanity limit; check the dates",
                ));
            }
            years.push(FiscalYear {
                start: text.clone(),
                weeks,
            });
        }
        Ok(years)
    }

    fn validate(&self) -> Result<(), TypedCheckError> {
        match self {
            CalendarSource::IsoWeek => Ok(()),
            CalendarSource::FiscalYearStarts { .. } => self.fiscal_years().map(|_| ()),
            CalendarSource::Table {
                table,
                key,
                start,
                end,
                ..
            } => {
                require_table("calendar.table", table)?;
                require_column("calendar.key", key)?;
                require_column("calendar.start", start)?;
                require_column("calendar.end", end)?;
                let distinct: BTreeSet<&String> = [key, start, end].into_iter().collect();
                if distinct.len() != 3 {
                    return Err(invalid(
                        "calendar",
                        "key, start and end must be different columns",
                    ));
                }
                Ok(())
            }
        }
    }

    fn words(&self) -> String {
        match self {
            CalendarSource::IsoWeek => "the ISO week calendar".to_owned(),
            CalendarSource::FiscalYearStarts { year_starts } => format!(
                "the fiscal calendar starting {} ({} dates)",
                year_starts.first().map_or("", String::as_str),
                year_starts.len()
            ),
            CalendarSource::Table { table, .. } => format!("the calendar table {table}"),
        }
    }
}

/// The period rule to check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarRule {
    /// Every calendar period in `[from, to]` has at least one row.
    Coverage,
    /// No (entity, period) has more than one row.
    Duplicates,
    /// The periods present, per entity, are consecutive in the calendar's order.
    Continuity,
    /// The latest period is at most `max_lag` periods behind the one holding `CURRENT_DATE()`.
    Freshness,
}

impl CalendarRule {
    fn word(self) -> &'static str {
        match self {
            CalendarRule::Coverage => "coverage",
            CalendarRule::Duplicates => "duplicates",
            CalendarRule::Continuity => "continuity",
            CalendarRule::Freshness => "freshness",
        }
    }
}

/// A calendar rule over a table and period column.
///
/// Serialized, `entity` and `calendar` are always present; omitted `entity` deserializes as empty.
/// `from` and `to` (coverage) and `max_lag` (freshness) are written only for the rule that uses
/// them, and a rule given a field it does not use is refused. Unknown fields are rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeriodCalendar {
    /// The rule.
    pub rule: CalendarRule,
    /// The BigQuery table path (`project.dataset.table`), written as one quoted path.
    pub table: String,
    /// The period column.
    pub period: String,
    /// The entity key columns (compared with `=`; `NULL` entities group together). Empty or
    /// omitted for one series per table. Must be empty (or omitted) for coverage and freshness.
    #[serde(default)]
    pub entity: Vec<String>,
    /// The calendar.
    pub calendar: CalendarSource,
    /// Coverage: the first date of the range, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Coverage: the last date of the range, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Freshness: the most periods the latest period may trail the current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lag: Option<u32>,
}

impl PeriodCalendar {
    fn base(
        rule: CalendarRule,
        table: impl Into<String>,
        period: impl Into<String>,
        calendar: CalendarSource,
    ) -> Self {
        Self {
            rule,
            table: table.into(),
            period: period.into(),
            entity: Vec::new(),
            calendar,
            from: None,
            to: None,
            max_lag: None,
        }
    }

    /// Every calendar period overlapping `[from, to]` (dates `YYYY-MM-DD`) has a row.
    pub fn coverage(
        table: impl Into<String>,
        period: impl Into<String>,
        calendar: CalendarSource,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Self {
        let mut check = Self::base(CalendarRule::Coverage, table, period, calendar);
        check.from = Some(from.into());
        check.to = Some(to.into());
        check
    }

    /// No period has more than one row per `entity`.
    pub fn duplicates<C: Into<String>>(
        table: impl Into<String>,
        period: impl Into<String>,
        entity: impl IntoIterator<Item = C>,
        calendar: CalendarSource,
    ) -> Self {
        let mut check = Self::base(CalendarRule::Duplicates, table, period, calendar);
        check.entity = entity.into_iter().map(Into::into).collect();
        check
    }

    /// The periods present per `entity` are consecutive in the calendar's order.
    pub fn continuity<C: Into<String>>(
        table: impl Into<String>,
        period: impl Into<String>,
        entity: impl IntoIterator<Item = C>,
        calendar: CalendarSource,
    ) -> Self {
        let mut check = Self::base(CalendarRule::Continuity, table, period, calendar);
        check.entity = entity.into_iter().map(Into::into).collect();
        check
    }

    /// The latest period is within `max_lag` periods of the one holding `CURRENT_DATE()`.
    pub fn freshness(
        table: impl Into<String>,
        period: impl Into<String>,
        calendar: CalendarSource,
        max_lag: u32,
    ) -> Self {
        let mut check = Self::base(CalendarRule::Freshness, table, period, calendar);
        check.max_lag = Some(max_lag);
        check
    }

    /// Checks the structure of the rule: names, the calendar, and that the rule gets exactly the
    /// fields it uses.
    pub fn validate(&self) -> Result<(), TypedCheckError> {
        require_table("table", &self.table)?;
        require_column("period", &self.period)?;
        if !self.entity.is_empty() {
            require_columns("entity", &self.entity)?;
            if self.entity.contains(&self.period) {
                return Err(invalid(
                    "entity",
                    "the period column is not an entity column",
                ));
            }
        }
        self.calendar.validate()?;
        let uses_entity = matches!(
            self.rule,
            CalendarRule::Duplicates | CalendarRule::Continuity
        );
        if !uses_entity && !self.entity.is_empty() {
            return Err(invalid(
                "entity",
                "this rule is checked per table and takes no entity columns",
            ));
        }
        let coverage = self.rule == CalendarRule::Coverage;
        match (coverage, &self.from, &self.to) {
            (true, Some(from), Some(to)) => {
                let (Some(f), Some(t)) = (parse_date(from), parse_date(to)) else {
                    return Err(invalid(
                        "from",
                        "from and to must be dates written YYYY-MM-DD",
                    ));
                };
                if f > t {
                    return Err(invalid("from", "from must not be after to"));
                }
            }
            (true, _, _) => return Err(invalid("from", "coverage requires both from and to")),
            (false, None, None) => {}
            (false, _, _) => return Err(invalid("from", "only coverage takes from and to")),
        }
        match (self.rule == CalendarRule::Freshness, self.max_lag) {
            (true, Some(_)) | (false, None) => {}
            (true, None) => return Err(invalid("max_lag", "freshness requires max_lag")),
            (false, Some(_)) => return Err(invalid("max_lag", "only freshness takes max_lag")),
        }
        Ok(())
    }

    /// The rule in words.
    pub fn description(&self) -> String {
        let table = &self.table;
        let period = &self.period;
        let calendar = self.calendar.words();
        match self.rule {
            CalendarRule::Coverage => format!(
                "every period of {calendar} from {} to {} has a row in {table} ({period})",
                self.from.as_deref().unwrap_or(""),
                self.to.as_deref().unwrap_or(""),
            ),
            CalendarRule::Duplicates => format!(
                "{table} has at most one row per period ({period}) of {calendar}{}",
                per(&self.entity)
            ),
            CalendarRule::Continuity => format!(
                "the periods ({period}) present in {table} are consecutive in {calendar}{}",
                per(&self.entity)
            ),
            CalendarRule::Freshness => format!(
                "the latest period ({period}) in {table} is at most {} periods behind the period \
                 of {calendar} holding the current date. Time-dependent: reads CURRENT_DATE() \
                 (UTC), so the same data can pass today and fail later",
                self.max_lag.unwrap_or(0)
            ),
        }
    }

    /// Generates the zero-row violation query.
    ///
    /// Output columns by rule (`period_key` is the calendar's key: an ISO or fiscal label such
    /// as `2024-W05`, or the calendar table's key):
    ///
    /// * coverage: `violation`, `period_key`, `period_start`
    /// * duplicates: the entity columns, `period_key`, `period_start`, `violation`,
    ///   `violation_count` (rows)
    /// * continuity: the entity columns, `violation`, `period_key` (the last period before a
    ///   gap), `next_period_key`, `violation_count` (periods missing, or rows)
    /// * freshness: `violation`, `latest_period_key`, `current_period_key`, `periods_behind`,
    ///   `max_lag`
    ///
    /// A name that an entity column already uses gets a trailing `_`.
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] when [`PeriodCalendar::validate`] fails.
    pub fn violation_sql(&self) -> Result<BusinessCheckSql, TypedCheckError> {
        self.validate()?;
        let (sql, columns) = match self.rule {
            CalendarRule::Coverage => self.coverage_sql(),
            CalendarRule::Duplicates => self.duplicates_sql(),
            CalendarRule::Continuity => self.continuity_sql(),
            CalendarRule::Freshness => self.freshness_sql(),
        };
        Ok(BusinessCheckSql {
            kind: KIND.to_owned(),
            description: format!("{}: {}", self.rule.word(), self.description()),
            sql,
            columns,
        })
    }

    // ------------------------------------------------------------------------ shared parts

    fn period_expr(&self) -> String {
        format!("t.{}", ident(&self.period))
    }

    /// The CTEs that define `calendar`, over the dates the rule reads.
    fn calendar_ctes(&self, span: Span) -> String {
        match &self.calendar {
            CalendarSource::IsoWeek => {
                let p = self.period_expr();
                let table = ident(&self.table);
                let (first, last, from) = match span {
                    Span::Observed => (
                        format!("MIN({p})"),
                        format!("MAX({p})"),
                        format!(" FROM {table} AS t"),
                    ),
                    Span::ObservedAndToday => (
                        format!("LEAST(COALESCE(MIN({p}), CURRENT_DATE()), CURRENT_DATE())"),
                        format!("GREATEST(COALESCE(MAX({p}), CURRENT_DATE()), CURRENT_DATE())"),
                        format!(" FROM {table} AS t"),
                    ),
                    Span::Range => (
                        date_literal(self.from.as_deref()),
                        date_literal(self.to.as_deref()),
                        String::new(),
                    ),
                };
                format!(
                    "bounds AS (\n\
                     \x20 SELECT DATE_TRUNC({first}, ISOWEEK) AS first_week, \
                     DATE_TRUNC({last}, ISOWEEK) AS last_week{from}\n\
                     ),\n\
                     weeks AS (\n\
                     \x20 SELECT DISTINCT week_start AS period_start\n\
                     \x20 FROM bounds, UNNEST(GENERATE_DATE_ARRAY(first_week, last_week, INTERVAL 7 DAY)) AS week_start\n\
                     ),\n\
                     calendar AS (\n\
                     \x20 SELECT ROW_NUMBER() OVER (ORDER BY period_start) AS seq,\n\
                     \x20   FORMAT('%d-W%02d', EXTRACT(ISOYEAR FROM period_start), EXTRACT(ISOWEEK FROM period_start)) AS period_key,\n\
                     \x20   period_start,\n\
                     \x20   DATE_ADD(period_start, INTERVAL 6 DAY) AS period_end\n\
                     \x20 FROM weeks\n\
                     )"
                )
            }
            CalendarSource::FiscalYearStarts { year_starts } => {
                let dates = year_starts
                    .iter()
                    .map(|d| format!("DATE '{d}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "year_start_list AS (\n\
                     \x20 SELECT DISTINCT year_start\n\
                     \x20 FROM UNNEST([{dates}]) AS year_start\n\
                     ),\n\
                     year_starts AS (\n\
                     \x20 SELECT year_start, LEAD(year_start) OVER (ORDER BY year_start) AS next_start\n\
                     \x20 FROM year_start_list\n\
                     ),\n\
                     fiscal_weeks AS (\n\
                     \x20 SELECT DISTINCT\n\
                     \x20   week_start AS period_start,\n\
                     \x20   FORMAT('%d-W%02d', EXTRACT(YEAR FROM y.year_start), 1 + DIV(DATE_DIFF(week_start, y.year_start, DAY), 7)) AS period_key\n\
                     \x20 FROM year_starts AS y,\n\
                     \x20   UNNEST(GENERATE_DATE_ARRAY(y.year_start, DATE_SUB(y.next_start, INTERVAL 1 DAY), INTERVAL 7 DAY)) AS week_start\n\
                     \x20 WHERE y.next_start IS NOT NULL\n\
                     ),\n\
                     calendar AS (\n\
                     \x20 SELECT ROW_NUMBER() OVER (ORDER BY period_start, period_key) AS seq,\n\
                     \x20   period_key,\n\
                     \x20   period_start,\n\
                     \x20   DATE_ADD(period_start, INTERVAL 6 DAY) AS period_end\n\
                     \x20 FROM fiscal_weeks\n\
                     )"
                )
            }
            CalendarSource::Table {
                table,
                key,
                start,
                end,
                ..
            } => format!(
                "calendar_rows AS (\n\
                 \x20 SELECT DISTINCT c.{key} AS period_key, c.{start} AS period_start, c.{end} AS period_end\n\
                 \x20 FROM {table} AS c\n\
                 ),\n\
                 calendar AS (\n\
                 \x20 SELECT ROW_NUMBER() OVER (ORDER BY period_start, period_key, period_end) AS seq,\n\
                 \x20   period_key, period_start, period_end\n\
                 \x20 FROM calendar_rows\n\
                 )",
                table = ident(table),
                key = ident(key),
                start = ident(start),
                end = ident(end),
            ),
        }
    }

    /// The `mapped` CTE: every row of the table with its calendar period, or `NULL`s when the
    /// period is `NULL` or in no period.
    fn mapped_cte(&self) -> String {
        let keys = key_aliases(self.entity.len());
        let mut projected: Vec<String> = self
            .entity
            .iter()
            .zip(&keys)
            .map(|(c, k)| format!("t.{} AS {k}", ident(c)))
            .collect();
        projected.extend([
            "c.seq AS seq".to_owned(),
            "c.period_key AS period_key".to_owned(),
            "c.period_start AS period_start".to_owned(),
            format!("{} AS raw_period", self.period_expr()),
        ]);
        let on = match &self.calendar {
            CalendarSource::Table {
                period_value: PeriodValue::Key,
                ..
            } => format!("{} = c.period_key", self.period_expr()),
            _ => format!(
                "{} BETWEEN c.period_start AND c.period_end",
                self.period_expr()
            ),
        };
        format!(
            "mapped AS (\n\
             \x20 SELECT {}\n\
             \x20 FROM {} AS t LEFT JOIN calendar AS c ON {on}\n\
             )",
            projected.join(", "),
            ident(&self.table),
        )
    }

    /// Output names for `bases`, avoiding the entity column names and each other.
    fn names(&self, bases: &[&str]) -> Vec<String> {
        let mut taken: BTreeSet<String> = self.entity.iter().cloned().collect();
        bases
            .iter()
            .map(|b| {
                let name = fresh(b, &taken);
                taken.insert(name.clone());
                name
            })
            .collect()
    }

    fn entity_select(&self, keys: &[String]) -> Vec<String> {
        self.entity
            .iter()
            .zip(keys)
            .map(|(c, k)| format!("{k} AS {}", ident(c)))
            .collect()
    }

    // ------------------------------------------------------------------------ the rules

    fn coverage_sql(&self) -> (String, Vec<String>) {
        let from = date_literal(self.from.as_deref());
        let to = date_literal(self.to.as_deref());
        let names = self.names(&["violation", "period_key", "period_start"]);
        let (v, k, s) = (ident(&names[0]), ident(&names[1]), ident(&names[2]));
        let guard = match self.calendar {
            CalendarSource::IsoWeek => String::new(),
            _ => format!(
                "\nUNION ALL\n\
                 SELECT 'range_outside_calendar' AS {v}, NULL AS {k}, NULL AS {s}\n\
                 FROM (SELECT COUNT(*) AS n, MIN(period_start) AS first_start, MAX(period_end) AS last_end FROM calendar)\n\
                 WHERE n = 0 OR first_start > {from} OR last_end < {to}",
            ),
        };
        let sql = format!(
            "WITH {calendar},\n{mapped},\n\
             present AS (SELECT DISTINCT seq FROM mapped WHERE seq IS NOT NULL)\n\
             SELECT 'missing_period' AS {v}, r.period_key AS {k}, r.period_start AS {s}\n\
             FROM calendar AS r LEFT JOIN present AS p ON r.seq = p.seq\n\
             WHERE r.period_end >= {from} AND r.period_start <= {to} AND p.seq IS NULL{guard}",
            calendar = self.calendar_ctes(Span::Range),
            mapped = self.mapped_cte(),
        );
        (sql, names)
    }

    fn duplicates_sql(&self) -> (String, Vec<String>) {
        let keys = key_aliases(self.entity.len());
        let names = self.names(&["period_key", "period_start", "violation", "violation_count"]);
        let mut select = self.entity_select(&keys);
        select.push(format!("period_key AS {}", ident(&names[0])));
        select.push(format!("period_start AS {}", ident(&names[1])));
        select.push(format!("'duplicate_period' AS {}", ident(&names[2])));
        select.push(format!("COUNT(*) AS {}", ident(&names[3])));
        let ordinals = (1..=keys.len() + 2)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "WITH {calendar},\n{mapped}\n\
             SELECT {select}\n\
             FROM mapped\n\
             WHERE seq IS NOT NULL\n\
             GROUP BY {ordinals}\n\
             HAVING COUNT(*) > 1",
            calendar = self.calendar_ctes(Span::Observed),
            mapped = self.mapped_cte(),
            select = select.join(", "),
        );
        let mut columns = self.entity.clone();
        columns.extend(names);
        (sql, columns)
    }

    fn continuity_sql(&self) -> (String, Vec<String>) {
        let keys = key_aliases(self.entity.len());
        let names = self.names(&[
            "violation",
            "period_key",
            "next_period_key",
            "violation_count",
        ]);
        let key_list = keys.join(", ");
        let lead_key = if keys.is_empty() {
            String::new()
        } else {
            format!("{key_list}, ")
        };
        let partition = if keys.is_empty() {
            "ORDER BY seq, period_key".to_owned()
        } else {
            format!("PARTITION BY {key_list} ORDER BY seq, period_key")
        };
        let mut gap = self.entity_select(&keys);
        gap.push(format!("'gap' AS {}", ident(&names[0])));
        gap.push(format!("period_key AS {}", ident(&names[1])));
        gap.push(format!("next_period_key AS {}", ident(&names[2])));
        gap.push(format!("next_seq - seq - 1 AS {}", ident(&names[3])));
        let mut stray = self.entity_select(&keys);
        stray.push(format!(
            "CASE WHEN raw_period IS NULL THEN 'null_period' ELSE 'outside_calendar' END AS {}",
            ident(&names[0])
        ));
        stray.push(format!("NULL AS {}", ident(&names[1])));
        stray.push(format!("NULL AS {}", ident(&names[2])));
        stray.push(format!("COUNT(*) AS {}", ident(&names[3])));
        let ordinals = (1..=keys.len() + 1)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "WITH {calendar},\n{mapped},\n\
             present AS (\n\
             \x20 SELECT DISTINCT {lead_key}seq, period_key FROM mapped WHERE seq IS NOT NULL\n\
             ),\n\
             ordered AS (\n\
             \x20 SELECT {lead_key}seq, period_key,\n\
             \x20   LEAD(seq) OVER ({partition}) AS next_seq,\n\
             \x20   LEAD(period_key) OVER ({partition}) AS next_period_key\n\
             \x20 FROM present\n\
             )\n\
             SELECT {gap}\n\
             FROM ordered\n\
             WHERE next_seq - seq > 1\n\
             UNION ALL\n\
             SELECT {stray}\n\
             FROM mapped\n\
             WHERE seq IS NULL\n\
             GROUP BY {ordinals}",
            calendar = self.calendar_ctes(Span::Observed),
            mapped = self.mapped_cte(),
            gap = gap.join(", "),
            stray = stray.join(", "),
        );
        let mut columns = self.entity.clone();
        columns.extend(names);
        (sql, columns)
    }

    fn freshness_sql(&self) -> (String, Vec<String>) {
        let lag = self.max_lag.unwrap_or(0);
        let sql = format!(
            "WITH {calendar},\n{mapped},\n\
             latest AS (SELECT MAX(seq) AS latest_seq FROM mapped WHERE seq IS NOT NULL),\n\
             today AS (\n\
             \x20 SELECT seq AS today_seq, period_key AS today_key FROM calendar\n\
             \x20 WHERE CURRENT_DATE() BETWEEN period_start AND period_end\n\
             )\n\
             SELECT\n\
             \x20 CASE\n\
             \x20   WHEN today.today_seq IS NULL THEN 'today_outside_calendar'\n\
             \x20   WHEN l.latest_seq IS NULL THEN 'no_periods'\n\
             \x20   ELSE 'stale'\n\
             \x20 END AS violation,\n\
             \x20 lc.period_key AS latest_period_key,\n\
             \x20 today.today_key AS current_period_key,\n\
             \x20 today.today_seq - l.latest_seq AS periods_behind,\n\
             \x20 {lag} AS max_lag\n\
             FROM latest AS l\n\
             LEFT JOIN calendar AS lc ON lc.seq = l.latest_seq\n\
             LEFT JOIN today ON TRUE\n\
             WHERE today.today_seq IS NULL OR l.latest_seq IS NULL OR today.today_seq - l.latest_seq > {lag}",
            calendar = self.calendar_ctes(Span::ObservedAndToday),
            mapped = self.mapped_cte(),
        );
        let columns = [
            "violation",
            "latest_period_key",
            "current_period_key",
            "periods_behind",
            "max_lag",
        ]
        .map(str::to_owned)
        .to_vec();
        (sql, columns)
    }
}

/// The dates a generated ISO calendar must span.
#[derive(Clone, Copy)]
enum Span {
    /// The earliest to the latest date in the table.
    Observed,
    /// As `Observed`, widened to include the current date.
    ObservedAndToday,
    /// The rule's `from` to `to`.
    Range,
}

fn per(entity: &[String]) -> String {
    if entity.is_empty() {
        String::new()
    } else {
        format!(" per ({})", entity.join(", "))
    }
}

/// `DATE 'YYYY-MM-DD'`; the text was validated as a date, and anything else becomes `NULL`.
fn date_literal(text: Option<&str>) -> String {
    match text.filter(|t| parse_date(t).is_some()) {
        Some(t) => format!("DATE '{t}'"),
        None => "NULL".to_owned(),
    }
}

/// Days since 1970-01-01 of a `YYYY-MM-DD` date that exists (year 1 to 9999).
pub(crate) fn parse_date(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if y < 1 || d < 1 || d > month_days {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// The rule "a calendar table is itself a valid calendar": one row per period, no `NULL`s, no
/// reversed, duplicated or overlapping periods, and no days missing between periods.
///
/// Rows returned (`violation`, `period_key`, `period_start`, `period_end`): `null_value`,
/// `reversed_period`, `duplicate_key`, `overlapping_period` (starts on or before the previous
/// period's end) and `gap_before_period` (starts after the day following the previous period).
/// Zero rows means every period follows the one before without a hole. A first period that
/// starts late is not a gap; [`CalendarRule::Coverage`] reports a range that runs past the
/// calendar.
///
/// Only a calendar table can be checked; the ISO and fiscal-year definitions are generated and
/// consecutive by construction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalendarIntegrity {
    /// The calendar table.
    pub calendar: CalendarSource,
}

impl CalendarIntegrity {
    /// The rule over a calendar table.
    pub fn new(calendar: CalendarSource) -> Self {
        Self { calendar }
    }

    /// The structure check.
    pub fn validate(&self) -> Result<(), TypedCheckError> {
        self.calendar.validate()?;
        match self.calendar {
            CalendarSource::Table { .. } => Ok(()),
            _ => Err(invalid(
                "calendar",
                "only a calendar table can be checked for integrity",
            )),
        }
    }

    /// The rule in words.
    pub fn description(&self) -> String {
        format!(
            "{} has one row per period, with no NULL, reversed, duplicated, overlapping or holed periods",
            self.calendar.words()
        )
    }

    /// Generates the zero-row violation query.
    ///
    /// # Errors
    /// [`TypedCheckError::InvalidInput`] when [`CalendarIntegrity::validate`] fails.
    pub fn violation_sql(&self) -> Result<BusinessCheckSql, TypedCheckError> {
        self.validate()?;
        let CalendarSource::Table {
            table,
            key,
            start,
            end,
            ..
        } = &self.calendar
        else {
            return Err(invalid(
                "calendar",
                "only a calendar table can be checked for integrity",
            ));
        };
        let sql = format!(
            "WITH classified AS (\n\
             \x20 SELECT c.{key} AS period_key, c.{start} AS period_start, c.{end} AS period_end,\n\
             \x20   LAG(c.{end}) OVER (ORDER BY c.{start}) AS previous_end,\n\
             \x20   COUNT(*) OVER (PARTITION BY c.{key}) AS key_rows\n\
             \x20 FROM {table} AS c\n\
             ),\n\
             judged AS (\n\
             \x20 SELECT period_key, period_start, period_end,\n\
             \x20   CASE\n\
             \x20     WHEN period_key IS NULL OR period_start IS NULL OR period_end IS NULL THEN 'null_value'\n\
             \x20     WHEN period_start > period_end THEN 'reversed_period'\n\
             \x20     WHEN key_rows > 1 THEN 'duplicate_key'\n\
             \x20     WHEN previous_end IS NOT NULL AND period_start <= previous_end THEN 'overlapping_period'\n\
             \x20     WHEN previous_end IS NOT NULL AND period_start > DATE_ADD(previous_end, INTERVAL 1 DAY) THEN 'gap_before_period'\n\
             \x20   END AS violation\n\
             \x20 FROM classified\n\
             )\n\
             SELECT violation, period_key, period_start, period_end\n\
             FROM judged\n\
             WHERE violation IS NOT NULL",
            key = ident(key),
            start = ident(start),
            end = ident(end),
            table = ident(table),
        );
        Ok(BusinessCheckSql {
            kind: INTEGRITY_KIND.to_owned(),
            description: self.description(),
            sql,
            columns: ["violation", "period_key", "period_start", "period_end"]
                .map(str::to_owned)
                .to_vec(),
        })
    }
}
