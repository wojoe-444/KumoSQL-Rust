//! Malloy temporal filter literals (`ts ~ f'last 7 days'`) read into conditions on one value,
//! for [`crate::malloy_serving`].
//!
//! The forms follow Malloy's temporal filter expression language. Times are civil times in the
//! query timezone (UTC when none is set), weeks start on Sunday, and every range is half-open
//! `[begin, end)`. `T` below is the start of the current unit (`today` for days):
//!
//! | form | range |
//! |---|---|
//! | `2024`, `2024-Q2`, `2024-03`, `2024-03-10-WK`, `2024-03-10`, `2024-03-10 09`, `2024-03-10 09:30` | that year, quarter, month, Sunday week, day, hour or minute |
//! | `2024-03-10 09:30:15` | that moment (`=`) |
//! | `now` | the current time (`=`) |
//! | `today`, `yesterday`, `tomorrow` | that day |
//! | `this <unit>`, `last <unit>`, `next <unit>` | `[T, T+1)`, `[T-1, T)`, `[T+1, T+2)` |
//! | `last N <units>`, `next N <units>` | `[T-N, T)`, `[T+1, T+N+1)` (the current unit excluded) |
//! | `N <units>` | `[T-(N-1), T+1)` (the current unit included) |
//! | `N <units> ago`, `N <units> from now` | `[T-N, T-N+1)`, `[T+N, T+N+1)` |
//! | `monday` (or `last monday`), `next monday` | the latest Monday before today, the first after it |
//! | `X to Y`, `X for N <units>` | `[begin X, begin Y)`, `[begin X, begin X + N)` |
//! | `before X`, `starting X`, `after X`, `through X` | `< begin X`, `>= begin X`, `>= end X`, `< end X` |
//! | `null`, `not null`, `none` | `IS NULL`, `IS NOT NULL`, nothing |
//! | `not ...`, `... and ...`, `... or ...`, `( ... )` | combinations |
//!
//! Units are `second`, `minute`, `hour`, `day`, `week`, `month`, `quarter` and `year`, singular or
//! plural. Bounds are computed as BigQuery `DATETIME` values and converted to the compared
//! value's type: `TIMESTAMP(x, tz)` for a `TIMESTAMP`, `DATE(x)` for a `DATE` (whole-day bounds use
//! `DATE` functions directly). Anything else is refused with a reason that names the construct,
//! never the literal's text.

use chrono::{Datelike, NaiveDate};

/// The type of the value a filter literal is applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Domain {
    Date,
    Timestamp,
}

/// A condition on the filtered value, with bounds as BigQuery SQL of the value's type.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TCond {
    /// `value >= begin AND value < end`.
    Range(String, String),
    Eq(String),
    Lt(String),
    Gt(String),
    Ge(String),
    /// `IS NULL` (`false`) or `IS NOT NULL` (`true`).
    IsNull(bool),
    Const(bool),
    And(Vec<TCond>),
    Or(Vec<TCond>),
}

impl TCond {
    /// The negation, pushed down to the comparisons (three-valued logic kept: a NULL value
    /// matches neither a range nor its negation).
    fn negate(self) -> TCond {
        match self {
            TCond::Range(b, e) => TCond::Or(vec![TCond::Lt(b), TCond::Ge(e)]),
            TCond::Eq(b) => TCond::Or(vec![TCond::Lt(b.clone()), TCond::Gt(b)]),
            TCond::Lt(b) => TCond::Ge(b),
            TCond::Ge(b) => TCond::Lt(b),
            TCond::Gt(b) => TCond::Or(vec![TCond::Lt(b.clone()), TCond::Eq(b)]),
            TCond::IsNull(n) => TCond::IsNull(!n),
            TCond::Const(c) => TCond::Const(!c),
            TCond::And(items) => TCond::Or(items.into_iter().map(TCond::negate).collect()),
            TCond::Or(items) => TCond::And(items.into_iter().map(TCond::negate).collect()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl Unit {
    fn of(word: &str) -> Option<Unit> {
        let w = word.strip_suffix('s').unwrap_or(word);
        Some(match w {
            "second" => Unit::Second,
            "minute" => Unit::Minute,
            "hour" => Unit::Hour,
            "day" => Unit::Day,
            "week" => Unit::Week,
            "month" => Unit::Month,
            "quarter" => Unit::Quarter,
            "year" => Unit::Year,
            _ => return None,
        })
    }
    fn sql(self) -> &'static str {
        match self {
            Unit::Second => "SECOND",
            Unit::Minute => "MINUTE",
            Unit::Hour => "HOUR",
            Unit::Day => "DAY",
            Unit::Week => "WEEK",
            Unit::Month => "MONTH",
            Unit::Quarter => "QUARTER",
            Unit::Year => "YEAR",
        }
    }
    fn whole_days(self) -> bool {
        self >= Unit::Day
    }
}

const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

/// A point in civil time, as SQL.
#[derive(Debug, Clone, PartialEq)]
enum Point {
    /// A `DATE` expression.
    Date(String),
    /// A `DATETIME` expression.
    Civil(String),
    /// The current moment.
    Now,
}

/// Where a literal begins: a whole day, or a civil time (`DATETIME '...'`).
#[derive(Debug, Clone, PartialEq)]
enum LitBegin {
    Day(NaiveDate),
    Civil(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Num(String),
    /// A literal time with its granularity (`None`: a moment).
    Lit(LitBegin, Option<Unit>),
    Open,
    Close,
}

struct Ctx {
    domain: Domain,
    tz: Option<String>,
}

impl Ctx {
    fn tz_arg(&self) -> String {
        match &self.tz {
            Some(tz) => format!("'{}'", tz.replace(['\'', '\\'], "")),
            None => String::new(),
        }
    }
    fn tz_suffix(&self) -> String {
        match &self.tz {
            Some(_) => format!(", {}", self.tz_arg()),
            None => String::new(),
        }
    }

    fn now_civil(&self) -> String {
        format!("CURRENT_DATETIME({})", self.tz_arg())
    }

    fn today(&self) -> Point {
        match self.domain {
            Domain::Date => Point::Date(format!("CURRENT_DATE({})", self.tz_arg())),
            Domain::Timestamp => Point::Civil(format!("DATETIME_TRUNC({}, DAY)", self.now_civil())),
        }
    }

    /// The start of the current `unit`.
    fn start_of(&self, unit: Unit) -> Point {
        if unit == Unit::Day {
            return self.today();
        }
        if unit.whole_days() {
            if let Point::Date(d) = self.today() {
                return Point::Date(format!("DATE_TRUNC({d}, {})", unit.sql()));
            }
        }
        Point::Civil(format!(
            "DATETIME_TRUNC({}, {})",
            self.now_civil(),
            unit.sql()
        ))
    }

    fn offset(&self, p: Point, n: i64, unit: Unit) -> Point {
        if n == 0 {
            return p;
        }
        let (op, k) = if n > 0 { ("ADD", n) } else { ("SUB", -n) };
        let interval = format!("INTERVAL {k} {}", unit.sql());
        match p {
            Point::Date(d) if unit.whole_days() => {
                Point::Date(format!("DATE_{op}({d}, {interval})"))
            }
            Point::Date(d) => Point::Civil(format!("DATETIME_{op}(DATETIME({d}), {interval})")),
            Point::Civil(c) => Point::Civil(format!("DATETIME_{op}({c}, {interval})")),
            Point::Now => Point::Civil(format!("DATETIME_{op}({}, {interval})", self.now_civil())),
        }
    }

    /// A literal date as a point.
    fn date(&self, d: NaiveDate) -> Point {
        let text = d.format("%Y-%m-%d").to_string();
        match self.domain {
            Domain::Date => Point::Date(format!("DATE '{text}'")),
            Domain::Timestamp => Point::Civil(format!("DATETIME '{text} 00:00:00'")),
        }
    }

    /// The point as SQL of the filtered value's type.
    fn bound(&self, p: &Point) -> String {
        match (self.domain, p) {
            (Domain::Date, Point::Date(d)) => d.clone(),
            (Domain::Date, Point::Civil(c)) => format!("DATE({c})"),
            (Domain::Date, Point::Now) => format!("CURRENT_DATE({})", self.tz_arg()),
            (Domain::Timestamp, Point::Date(d)) => format!("TIMESTAMP({d}{})", self.tz_suffix()),
            (Domain::Timestamp, Point::Civil(c)) => format!("TIMESTAMP({c}{})", self.tz_suffix()),
            (Domain::Timestamp, Point::Now) => "CURRENT_TIMESTAMP()".into(),
        }
    }
}

/// A moment or a range of time: `begin`, and `end` (`None`: zero width, the moment itself).
#[derive(Debug, Clone)]
struct Span {
    begin: Point,
    end: Option<Point>,
}

fn err(what: &str) -> String {
    format!("a temporal filter literal (`f'...'`) {what}")
}

fn lex(text: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '(' {
            out.push(Tok::Open);
            i += 1;
        } else if c == ')' {
            out.push(Tok::Close);
            i += 1;
        } else if c.is_ascii_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            out.push(Tok::Word(
                chars[start..i]
                    .iter()
                    .collect::<String>()
                    .to_ascii_lowercase(),
            ));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '-' | ':' | '.'))
            {
                i += 1;
            }
            let mut chunk: String = chars[start..i].iter().collect();
            // `2024-03-10 09:30`: a time after a whole date, separated by one space
            if chunk.len() == 10
                && chunk.as_bytes()[4] == b'-'
                && chunk.as_bytes()[7] == b'-'
                && chars.get(i) == Some(&' ')
                && chars.get(i + 1).is_some_and(char::is_ascii_digit)
                && chars.get(i + 2).is_some_and(char::is_ascii_digit)
                && chars
                    .get(i + 3)
                    .is_none_or(|c| *c == ':' || c.is_whitespace() || *c == ')')
            {
                let mut j = i + 1;
                while j < chars.len()
                    && (chars[j].is_ascii_digit() || matches!(chars[j], ':' | '.'))
                {
                    j += 1;
                }
                chunk.push('T');
                chunk.extend(&chars[i + 1..j]);
                i = j;
            }
            if chunk.bytes().all(|b| b.is_ascii_digit()) {
                out.push(Tok::Num(chunk));
            } else {
                let (p, u) = literal(&chunk)?;
                out.push(Tok::Lit(p, u));
            }
        } else {
            return Err(err("has a character this compiler does not read"));
        }
    }
    Ok(out)
}

/// A literal: where it begins and its unit (`None` for a moment).
fn literal(chunk: &str) -> Result<(LitBegin, Option<Unit>), String> {
    let bad = || err("has a time literal in a form this compiler does not read");
    let year = |s: &str| -> Result<i32, String> {
        if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().map_err(|_| bad())
        } else {
            Err(bad())
        }
    };
    let two = |s: &str| -> Result<u32, String> {
        if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse().map_err(|_| bad())
        } else {
            Err(bad())
        }
    };
    let (date_part, time_part) = match chunk.split_once(['T', 't']) {
        Some((d, t)) => (d, Some(t)),
        None => (chunk, None),
    };
    let parts: Vec<&str> = date_part.split('-').collect();
    let ymd = |y: i32, m: u32, d: u32| NaiveDate::from_ymd_opt(y, m, d).ok_or_else(bad);
    let (date, unit) = match parts.as_slice() {
        [y, q] if q.len() == 2 && (q.starts_with('Q') || q.starts_with('q')) => {
            let n: u32 = q[1..].parse().map_err(|_| bad())?;
            if !(1..=4).contains(&n) {
                return Err(bad());
            }
            (ymd(year(y)?, 3 * n - 2, 1)?, Unit::Quarter)
        }
        [y, m] => (ymd(year(y)?, two(m)?, 1)?, Unit::Month),
        [y, m, d] => (ymd(year(y)?, two(m)?, two(d)?)?, Unit::Day),
        [y, m, d, wk] if wk.eq_ignore_ascii_case("wk") => {
            let day = ymd(year(y)?, two(m)?, two(d)?)?;
            let back = day.weekday().num_days_from_sunday();
            (day - chrono::Duration::days(i64::from(back)), Unit::Week)
        }
        _ => return Err(bad()),
    };
    if unit == Unit::Week && time_part.is_some() {
        return Err(bad());
    }
    let Some(time) = time_part else {
        return Ok((LitBegin::Day(date), Some(unit)));
    };
    let text = date.format("%Y-%m-%d").to_string();
    if unit != Unit::Day {
        return Err(bad());
    }
    let pieces: Vec<&str> = time.split(':').collect();
    let (h, m, s, unit) = match pieces.as_slice() {
        [h] => (two(h)?, 0, String::from("00"), Some(Unit::Hour)),
        [h, m] => (two(h)?, two(m)?, String::from("00"), Some(Unit::Minute)),
        [h, m, s] => {
            let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
            if !frac.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 6 {
                return Err(bad());
            }
            let sec = two(whole)?;
            if sec > 59 {
                return Err(bad());
            }
            (two(h)?, two(m)?, s.to_string(), None)
        }
        _ => return Err(bad()),
    };
    if h > 23 || m > 59 {
        return Err(bad());
    }
    Ok((
        LitBegin::Civil(format!("DATETIME '{text} {h:02}:{m:02}:{s}'")),
        unit,
    ))
}

struct Parser<'a> {
    toks: &'a [Tok],
    pos: usize,
    ctx: &'a Ctx,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn peek_word(&self, n: usize) -> Option<&str> {
        match self.toks.get(self.pos + n) {
            Some(Tok::Word(w)) => Some(w.as_str()),
            _ => None,
        }
    }
    fn eat_word(&mut self, w: &str) -> bool {
        if self.peek_word(0) == Some(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn or(&mut self) -> Result<TCond, String> {
        let mut items = vec![self.and()?];
        while self.eat_word("or") {
            items.push(self.and()?);
        }
        Ok(if items.len() == 1 {
            items.pop().expect("one")
        } else {
            TCond::Or(items)
        })
    }

    fn and(&mut self) -> Result<TCond, String> {
        let mut items = vec![self.unary()?];
        while self.eat_word("and") {
            items.push(self.unary()?);
        }
        Ok(if items.len() == 1 {
            items.pop().expect("one")
        } else {
            TCond::And(items)
        })
    }

    fn unary(&mut self) -> Result<TCond, String> {
        if self.depth > 64 {
            return Err(err("nests too deeply"));
        }
        if self.eat_word("not") {
            self.depth += 1;
            let inner = self.unary();
            self.depth -= 1;
            return Ok(inner?.negate());
        }
        if self.peek() == Some(&Tok::Open) {
            self.pos += 1;
            self.depth += 1;
            let inner = self.or();
            self.depth -= 1;
            let inner = inner?;
            if self.peek() != Some(&Tok::Close) {
                return Err(err("has a `(` that never closes"));
            }
            self.pos += 1;
            return Ok(inner);
        }
        if self.eat_word("null") {
            return Ok(TCond::IsNull(false));
        }
        if self.eat_word("none") {
            return Ok(TCond::Const(false));
        }
        self.clause()
    }

    fn clause(&mut self) -> Result<TCond, String> {
        for (word, which) in [("before", 0), ("starting", 1), ("after", 2), ("through", 3)] {
            if self.eat_word(word) {
                let m = self.moment()?;
                let begin = self.ctx.bound(&m.begin);
                let end = self.ctx.bound(m.end.as_ref().unwrap_or(&m.begin));
                return Ok(match which {
                    0 => TCond::Lt(begin),
                    1 => TCond::Ge(begin),
                    2 => TCond::Ge(end),
                    _ => TCond::Lt(end),
                });
            }
        }
        // ranges that are not moments: `last N units`, `next N units`, `N units`
        let (dir, n_at) = match self.peek_word(0) {
            Some("last") => (Some(-1), 1),
            Some("next") => (Some(1), 1),
            _ => (None, 0),
        };
        if let (Some(Tok::Num(n)), Some(u)) = (
            self.toks.get(self.pos + n_at),
            self.peek_word(n_at + 1).and_then(Unit::of),
        ) {
            let follows_moment =
                dir.is_none() && matches!(self.peek_word(n_at + 2), Some("ago") | Some("from"));
            if !follows_moment {
                let n = count(n)?;
                self.pos += n_at + 2;
                let t = self.ctx.start_of(u);
                let (b, e) = match dir {
                    Some(-1) => (self.ctx.offset(t.clone(), -n, u), t),
                    Some(_) => (
                        self.ctx.offset(t.clone(), 1, u),
                        self.ctx.offset(t, n + 1, u),
                    ),
                    None => (
                        self.ctx.offset(t.clone(), 1 - n, u),
                        self.ctx.offset(t, 1, u),
                    ),
                };
                return self.range_tail(Span {
                    begin: b,
                    end: Some(e),
                });
            }
        }
        let m = self.moment()?;
        self.range_tail(m)
    }

    /// `X`, `X to Y` or `X for N units`.
    fn range_tail(&mut self, m: Span) -> Result<TCond, String> {
        if self.eat_word("to") {
            let other = self.moment()?;
            return Ok(TCond::Range(
                self.ctx.bound(&m.begin),
                self.ctx.bound(&other.begin),
            ));
        }
        if self.eat_word("for") {
            let (n, u) = match (self.peek(), self.peek_word(1).and_then(Unit::of)) {
                (Some(Tok::Num(n)), Some(u)) => (count(n)?, u),
                _ => return Err(err("has `for` without a number and a unit")),
            };
            self.pos += 2;
            let end = self.ctx.offset(m.begin.clone(), n, u);
            return Ok(TCond::Range(self.ctx.bound(&m.begin), self.ctx.bound(&end)));
        }
        Ok(match &m.end {
            Some(e) => TCond::Range(self.ctx.bound(&m.begin), self.ctx.bound(e)),
            None => TCond::Eq(self.ctx.bound(&m.begin)),
        })
    }

    fn unit_span(&self, begin: Point, unit: Unit) -> Span {
        let end = self.ctx.offset(begin.clone(), 1, unit);
        Span {
            begin,
            end: Some(end),
        }
    }

    fn weekday_span(&self, day: usize, next: bool) -> Span {
        let today = self.ctx.today();
        let names = [
            "SUNDAY",
            "MONDAY",
            "TUESDAY",
            "WEDNESDAY",
            "THURSDAY",
            "FRIDAY",
            "SATURDAY",
        ];
        let week = format!("WEEK({})", names[day]);
        // the latest such day strictly before today, or the first strictly after it
        let begin = match (today, next) {
            (Point::Date(d), false) => {
                Point::Date(format!("DATE_TRUNC(DATE_SUB({d}, INTERVAL 1 DAY), {week})"))
            }
            (Point::Date(d), true) => Point::Date(format!(
                "DATE_ADD(DATE_TRUNC({d}, {week}), INTERVAL 1 WEEK)"
            )),
            (Point::Civil(c), false) => Point::Civil(format!(
                "DATETIME_TRUNC(DATETIME_SUB({c}, INTERVAL 1 DAY), {week})"
            )),
            (Point::Civil(c), true) => Point::Civil(format!(
                "DATETIME_ADD(DATETIME_TRUNC({c}, {week}), INTERVAL 1 WEEK)"
            )),
            (Point::Now, _) => unreachable!("today is a date or a civil time"),
        };
        self.unit_span(begin, Unit::Day)
    }

    fn moment(&mut self) -> Result<Span, String> {
        let Some(tok) = self.peek().cloned() else {
            return Err(err("ends where a time was expected"));
        };
        match tok {
            Tok::Lit(at, unit) => {
                self.pos += 1;
                let begin = match at {
                    LitBegin::Day(d) => self.ctx.date(d),
                    LitBegin::Civil(c) => Point::Civil(c),
                };
                Ok(match unit {
                    Some(u) => self.unit_span(begin, u),
                    None => Span { begin, end: None },
                })
            }
            Tok::Num(n) => {
                if let Some(u) = self.peek_word(1).and_then(Unit::of) {
                    let k = count(&n)?;
                    let t = self.ctx.start_of(u);
                    if self.peek_word(2) == Some("ago") {
                        self.pos += 3;
                        return Ok(self.unit_span(self.ctx.offset(t, -k, u), u));
                    }
                    if self.peek_word(2) == Some("from") && self.peek_word(3) == Some("now") {
                        self.pos += 4;
                        return Ok(self.unit_span(self.ctx.offset(t, k, u), u));
                    }
                    return Err(err(
                        "has a number and a unit where a single time was expected",
                    ));
                }
                if n.len() == 4 {
                    self.pos += 1;
                    let year: i32 = n.parse().map_err(|_| err("has a year out of range"))?;
                    let d = NaiveDate::from_ymd_opt(year, 1, 1)
                        .ok_or_else(|| err("has a year out of range"))?;
                    return Ok(self.unit_span(self.ctx.date(d), Unit::Year));
                }
                Err(err("has a number without a unit"))
            }
            Tok::Word(w) => {
                self.pos += 1;
                let today = self.ctx.today();
                match w.as_str() {
                    "now" => Ok(Span {
                        begin: Point::Now,
                        end: None,
                    }),
                    "today" => Ok(self.unit_span(today, Unit::Day)),
                    "yesterday" => {
                        Ok(self.unit_span(self.ctx.offset(today, -1, Unit::Day), Unit::Day))
                    }
                    "tomorrow" => {
                        Ok(self.unit_span(self.ctx.offset(today, 1, Unit::Day), Unit::Day))
                    }
                    "this" | "last" | "next" => {
                        let step = match w.as_str() {
                            "this" => 0,
                            "last" => -1,
                            _ => 1,
                        };
                        let Some(next) = self.peek_word(0).map(str::to_string) else {
                            return Err(err(&format!("has `{w}` without a unit")));
                        };
                        if let Some(u) = Unit::of(&next) {
                            self.pos += 1;
                            let t = self.ctx.start_of(u);
                            return Ok(self.unit_span(self.ctx.offset(t, step, u), u));
                        }
                        if let Some(day) = WEEKDAYS.iter().position(|d| *d == next) {
                            if step == 0 {
                                return Err(err("has `this` before a weekday"));
                            }
                            self.pos += 1;
                            return Ok(self.weekday_span(day, step > 0));
                        }
                        Err(err(&format!("has `{w}` without a unit")))
                    }
                    other => match WEEKDAYS.iter().position(|d| *d == other) {
                        Some(day) => Ok(self.weekday_span(day, false)),
                        None => {
                            let known = [
                                "before", "after", "starting", "through", "to", "for", "and", "or",
                                "not", "null", "none", "ago", "from",
                            ];
                            if known.contains(&other) {
                                Err(err(&format!("has `{other}` where a time was expected")))
                            } else if Unit::of(other).is_some() {
                                Err(err("has a unit without a number"))
                            } else {
                                Err(err("has a word this compiler does not read"))
                            }
                        }
                    },
                }
            }
            Tok::Open | Tok::Close => Err(err("has a bracket where a time was expected")),
        }
    }
}

fn count(n: &str) -> Result<i64, String> {
    n.parse::<i64>()
        .ok()
        .filter(|n| *n <= 100_000)
        .ok_or_else(|| err("has a count that is too large"))
}

/// Read `text` (the contents of `f'...'`) as a temporal filter on a value of `domain`, with
/// relative times in `tz` (`None`: UTC).
pub(crate) fn compile(text: &str, domain: Domain, tz: Option<&str>) -> Result<TCond, String> {
    let toks = lex(text)?;
    if toks.is_empty() {
        return Err(err("is empty"));
    }
    let ctx = Ctx {
        domain,
        tz: tz.map(str::to_string),
    };
    let mut p = Parser {
        toks: &toks,
        pos: 0,
        ctx: &ctx,
        depth: 0,
    };
    let out = p.or()?;
    if p.pos != toks.len() {
        return Err(match p.peek() {
            Some(Tok::Word(w)) if ["to", "for", "and", "or"].contains(&w.as_str()) => {
                err(&format!("has `{w}` after a form that does not take it"))
            }
            _ => err("continues after a complete filter"),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(text: &str) -> TCond {
        compile(text, Domain::Timestamp, None).unwrap()
    }
    fn date(text: &str) -> TCond {
        compile(text, Domain::Date, None).unwrap()
    }

    #[test]
    fn relative_ranges_on_timestamps() {
        assert_eq!(
            ts("last 7 days"),
            TCond::Range(
                "TIMESTAMP(DATETIME_SUB(DATETIME_TRUNC(CURRENT_DATETIME(), DAY), INTERVAL 7 DAY))"
                    .into(),
                "TIMESTAMP(DATETIME_TRUNC(CURRENT_DATETIME(), DAY))".into()
            )
        );
        assert_eq!(
            ts("this month"),
            TCond::Range(
                "TIMESTAMP(DATETIME_TRUNC(CURRENT_DATETIME(), MONTH))".into(),
                "TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(CURRENT_DATETIME(), MONTH), INTERVAL 1 MONTH))"
                    .into()
            )
        );
        assert_eq!(
            ts("before today"),
            TCond::Lt("TIMESTAMP(DATETIME_TRUNC(CURRENT_DATETIME(), DAY))".into())
        );
        assert_eq!(ts("now"), TCond::Eq("CURRENT_TIMESTAMP()".into()));
        assert_eq!(
            ts("2 hours"),
            TCond::Range(
                "TIMESTAMP(DATETIME_SUB(DATETIME_TRUNC(CURRENT_DATETIME(), HOUR), INTERVAL 1 HOUR))"
                    .into(),
                "TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(CURRENT_DATETIME(), HOUR), INTERVAL 1 HOUR))"
                    .into()
            )
        );
        assert_eq!(
            compile("today", Domain::Timestamp, Some("America/Chicago")).unwrap(),
            TCond::Range(
                "TIMESTAMP(DATETIME_TRUNC(CURRENT_DATETIME('America/Chicago'), DAY), 'America/Chicago')".into(),
                "TIMESTAMP(DATETIME_ADD(DATETIME_TRUNC(CURRENT_DATETIME('America/Chicago'), DAY), INTERVAL 1 DAY), 'America/Chicago')".into()
            )
        );
    }

    #[test]
    fn literals_and_dates() {
        assert_eq!(
            date("2024"),
            TCond::Range(
                "DATE '2024-01-01'".into(),
                "DATE_ADD(DATE '2024-01-01', INTERVAL 1 YEAR)".into()
            )
        );
        assert_eq!(
            date("2024-Q2"),
            TCond::Range(
                "DATE '2024-04-01'".into(),
                "DATE_ADD(DATE '2024-04-01', INTERVAL 1 QUARTER)".into()
            )
        );
        assert_eq!(
            date("2024-01-03-WK"),
            TCond::Range(
                "DATE '2023-12-31'".into(),
                "DATE_ADD(DATE '2023-12-31', INTERVAL 1 WEEK)".into()
            )
        );
        assert_eq!(
            date("last 7 days"),
            TCond::Range(
                "DATE_SUB(CURRENT_DATE(), INTERVAL 7 DAY)".into(),
                "CURRENT_DATE()".into()
            )
        );
        assert_eq!(
            ts("2024-03-10 09:30"),
            TCond::Range(
                "TIMESTAMP(DATETIME '2024-03-10 09:30:00')".into(),
                "TIMESTAMP(DATETIME_ADD(DATETIME '2024-03-10 09:30:00', INTERVAL 1 MINUTE))".into()
            )
        );
        assert_eq!(
            ts("2024-03-10 09:30:15"),
            TCond::Eq("TIMESTAMP(DATETIME '2024-03-10 09:30:15')".into())
        );
        assert_eq!(
            ts("2024-03-10"),
            TCond::Range(
                "TIMESTAMP(DATETIME '2024-03-10 00:00:00')".into(),
                "TIMESTAMP(DATETIME_ADD(DATETIME '2024-03-10 00:00:00', INTERVAL 1 DAY))".into()
            )
        );
        assert_eq!(
            date("2024 to 2026"),
            TCond::Range("DATE '2024-01-01'".into(), "DATE '2026-01-01'".into())
        );
        assert_eq!(
            date("2024-03 for 2 months"),
            TCond::Range(
                "DATE '2024-03-01'".into(),
                "DATE_ADD(DATE '2024-03-01', INTERVAL 2 MONTH)".into()
            )
        );
    }

    #[test]
    fn combinations_negation_and_nulls() {
        assert_eq!(
            date("not today"),
            TCond::Or(vec![
                TCond::Lt("CURRENT_DATE()".into()),
                TCond::Ge("DATE_ADD(CURRENT_DATE(), INTERVAL 1 DAY)".into())
            ])
        );
        assert_eq!(date("not null"), TCond::IsNull(true));
        assert!(matches!(date("today or null"), TCond::Or(v) if v.len() == 2));
        assert!(matches!(date("(after 2024) and before tomorrow"), TCond::And(v) if v.len() == 2));
        assert_eq!(
            date("after 2024"),
            TCond::Ge("DATE_ADD(DATE '2024-01-01', INTERVAL 1 YEAR)".into())
        );
        assert_eq!(
            date("monday"),
            TCond::Range(
                "DATE_TRUNC(DATE_SUB(CURRENT_DATE(), INTERVAL 1 DAY), WEEK(MONDAY))".into(),
                "DATE_ADD(DATE_TRUNC(DATE_SUB(CURRENT_DATE(), INTERVAL 1 DAY), WEEK(MONDAY)), INTERVAL 1 DAY)".into()
            )
        );
    }

    #[test]
    fn unsupported_forms_are_refused_without_quoting() {
        for bad in [
            "",
            "last",
            "7 days ago to",
            "2024-13",
            "2024-02-30",
            "fortnight",
            "this monday",
            "2024-Q5",
            "days",
            "%foo%",
            "2024, 2025",
            "last 7 days 3",
        ] {
            let e = compile(bad, Domain::Date, None).unwrap_err();
            assert!(e.starts_with("a temporal filter literal"), "{bad}: {e}");
            assert!(!e.contains("fortnight") && !e.contains("foo"), "{e}");
        }
    }
}
