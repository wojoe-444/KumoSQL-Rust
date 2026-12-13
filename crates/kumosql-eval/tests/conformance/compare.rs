//! Typed comparison of an evaluator result with a printed reference result.
//!
//! The rules (see `docs/googlesql-conformance.md`):
//!
//! * Schema: the same number of columns, the same names (exact, case-sensitive; an anonymous column
//!   must be anonymous), and the same types including STRUCT field names. A header `ARRAY<>` whose
//!   element type no value carried matches any array type and is counted as a wildcard.
//! * Rows: `known order` compares as a list, `unknown order` as a multiset. Arrays inside values
//!   follow their own marker. Arrays printed without a marker have fewer than two elements.
//! * NULL equals only NULL. The column type is checked separately, so a typed NULL is checked too.
//! * FLOAT64: NaN equals NaN, `0` equals `-0`, and other values may differ by at most
//!   [`MAX_ULPS`] units in the last place. This tolerance is a compliance-scoring allowance only and
//!   is reported whenever it is used. Every other type compares exactly.

use kumosql_eval::{EvalResult, EvalType, Value as EV};
use kumosql_googlesql_fixtures::types::FixtureType;
use kumosql_googlesql_fixtures::value::{Decimal, Order, RowSet, Value as FV};

use super::convert;

/// The largest FLOAT64 difference, in units in the last place, that still counts as equal.
pub const MAX_ULPS: u64 = 4;

/// What part of a result disagrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiffKind {
    ValueTable,
    ColumnCount,
    ColumnName,
    ColumnType,
    RowCount,
    /// The same multiset of rows in a different order, where the order is known.
    RowOrder,
    Rows,
}

impl DiffKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DiffKind::ValueTable => "value_table",
            DiffKind::ColumnCount => "column_count",
            DiffKind::ColumnName => "column_name",
            DiffKind::ColumnType => "column_type",
            DiffKind::RowCount => "row_count",
            DiffKind::RowOrder => "row_order",
            DiffKind::Rows => "rows",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Equal {
        /// A FLOAT64 matched only within [`MAX_ULPS`].
        tolerance: bool,
        /// Header `ARRAY<>` types checked only as "some array".
        type_wildcards: usize,
    },
    Differ {
        kind: DiffKind,
        detail: String,
    },
}

impl Verdict {
    pub fn is_equal(&self) -> bool {
        matches!(self, Verdict::Equal { .. })
    }

    pub fn kind(&self) -> Option<DiffKind> {
        match self {
            Verdict::Differ { kind, .. } => Some(*kind),
            Verdict::Equal { .. } => None,
        }
    }
}

fn differ(kind: DiffKind, detail: impl Into<String>) -> Verdict {
    Verdict::Differ {
        kind,
        detail: detail.into(),
    }
}

/// How strictly to compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The rules above.
    Strict,
    /// Every array and the top level compare as multisets. Used only to tell an answer that
    /// differs in an order the evaluator flagged as undetermined from one that is simply wrong.
    IgnoreOrder,
}

/// Compares the evaluator's result with the expected rows.
pub fn compare(expected: &RowSet, actual: &EvalResult, mode: Mode) -> Verdict {
    // A `SELECT AS STRUCT` result prints exactly like an ordinary result, so the evaluator's single
    // STRUCT column is unwrapped into columns. Nothing the reference prints is lost by this.
    let mut columns: Vec<(Option<String>, EvalType)> = actual.columns.clone();
    let mut rows: Vec<Vec<EV>> = actual.rows.clone();
    if actual.value_table && !expected.value_table {
        match actual.columns.as_slice() {
            [(_, EvalType::Struct(fields))] => {
                columns = fields.clone();
                let mut unwrapped = Vec::with_capacity(rows.len());
                for row in &rows {
                    match row.as_slice() {
                        [EV::Struct(values)] => {
                            unwrapped.push(values.iter().map(|(_, v)| v.clone()).collect())
                        }
                        _ => {
                            return differ(
                                DiffKind::Rows,
                                "a SELECT AS STRUCT row that is not a STRUCT",
                            )
                        }
                    }
                }
                rows = unwrapped;
            }
            _ => {
                return differ(
                    DiffKind::ValueTable,
                    "expected ordinary rows, got a value table",
                )
            }
        }
    } else if actual.value_table != expected.value_table {
        return differ(
            DiffKind::ValueTable,
            format!(
                "expected value_table={}, got value_table={}",
                expected.value_table, actual.value_table
            ),
        );
    }

    if columns.len() != expected.columns.len() {
        return differ(
            DiffKind::ColumnCount,
            format!(
                "expected {} columns, got {}",
                expected.columns.len(),
                columns.len()
            ),
        );
    }
    if !expected.value_table {
        for (i, (e, (name, _))) in expected.columns.iter().zip(&columns).enumerate() {
            if e.name != *name {
                return differ(
                    DiffKind::ColumnName,
                    format!(
                        "column {}: expected name {}, got {}",
                        i + 1,
                        show_name(&e.name),
                        show_name(name)
                    ),
                );
            }
        }
    }
    let mut type_wildcards = 0;
    for (i, (e, (_, t))) in expected.columns.iter().zip(&columns).enumerate() {
        if let Err(why) = type_match(&e.resolved_type, t, &mut type_wildcards) {
            return differ(
                DiffKind::ColumnType,
                format!(
                    "column {}: expected {}, got {t} ({why})",
                    i + 1,
                    e.resolved_type
                ),
            );
        }
    }

    let types: Vec<EvalType> = columns.into_iter().map(|(_, t)| t).collect();
    let row_eq = |e: &Vec<FV>, a: &Vec<EV>, allow: bool, tol: &mut bool| {
        e.len() == a.len()
            && e.iter()
                .zip(a)
                .zip(&types)
                .all(|((x, y), t)| value_eq(x, y, t, mode, allow, tol))
    };
    let render_e = |r: &Vec<FV>| render_row(r);
    let render_a = |r: &Vec<EV>| {
        format!(
            "{{{}}}",
            r.iter().map(EV::display).collect::<Vec<_>>().join(", ")
        )
    };

    let bag = match bag_match(&expected.rows, &rows, &row_eq) {
        Ok(tolerance) => Some(tolerance),
        Err((missing, extra)) => {
            let kind = if expected.rows.len() != rows.len() {
                DiffKind::RowCount
            } else {
                DiffKind::Rows
            };
            let mut detail = format!("expected {} rows, got {}", expected.rows.len(), rows.len());
            if !missing.is_empty() {
                detail.push_str(&format!(
                    "; {} expected rows not returned, e.g. {}",
                    missing.len(),
                    sample(&missing, |&i| render_e(&expected.rows[i]))
                ));
            }
            if !extra.is_empty() {
                detail.push_str(&format!(
                    "; {} returned rows not expected, e.g. {}",
                    extra.len(),
                    sample(&extra, |&i| render_a(&rows[i]))
                ));
            }
            return differ(kind, detail);
        }
    };
    let ordered = expected.order == Order::Known && mode == Mode::Strict;
    if !ordered {
        return Verdict::Equal {
            tolerance: bag.unwrap_or(false),
            type_wildcards,
        };
    }
    let mut tolerance = false;
    for (i, (e, a)) in expected.rows.iter().zip(&rows).enumerate() {
        let mut tol = false;
        if !(row_eq(e, a, false, &mut tol) || row_eq(e, a, true, &mut tol)) {
            return differ(
                DiffKind::RowOrder,
                format!(
                    "the same rows in another order; row {}: expected {}, got {}",
                    i + 1,
                    render_e(e),
                    render_a(a)
                ),
            );
        }
        tolerance |= tol;
    }
    Verdict::Equal {
        tolerance,
        type_wildcards,
    }
}

fn show_name(n: &Option<String>) -> String {
    match n {
        Some(n) => format!("`{n}`"),
        None => "(anonymous)".into(),
    }
}

fn sample<T>(items: &[T], f: impl Fn(&T) -> String) -> String {
    let mut parts: Vec<String> = items.iter().take(3).map(f).collect();
    if items.len() > 3 {
        parts.push("...".into());
    }
    parts.join(", ")
}

/// Whether the evaluator type matches the printed type.
pub fn type_match(e: &FixtureType, a: &EvalType, wildcards: &mut usize) -> Result<(), String> {
    match (e, a) {
        (FixtureType::Array(None), EvalType::Array(_)) => {
            *wildcards += 1;
            Ok(())
        }
        (FixtureType::Array(Some(x)), EvalType::Array(y)) => type_match(x, y, wildcards),
        (FixtureType::Struct(fs), EvalType::Struct(gs)) => {
            if fs.len() != gs.len() {
                return Err(format!("{} fields against {}", fs.len(), gs.len()));
            }
            for (f, (n, t)) in fs.iter().zip(gs) {
                if f.name != *n {
                    return Err(format!(
                        "field {} against {}",
                        show_name(&f.name),
                        show_name(n)
                    ));
                }
                type_match(&f.ty, t, wildcards)?;
            }
            Ok(())
        }
        (FixtureType::Scalar(_), t) => match convert::eval_type(e) {
            Ok(x) if x == *t => Ok(()),
            Ok(_) => Err("different scalar type".into()),
            Err(why) => Err(why),
        },
        _ => Err("different type".into()),
    }
}

/// Matches two multisets: first exactly, then the leftovers within the FLOAT64 tolerance.
/// `Ok(tolerance used)`, or the unmatched indexes on each side.
fn bag_match<E, A>(
    exp: &[E],
    act: &[A],
    eq: &dyn Fn(&E, &A, bool, &mut bool) -> bool,
) -> Result<bool, (Vec<usize>, Vec<usize>)> {
    let mut used = vec![false; act.len()];
    let mut missing = Vec::new();
    for (i, e) in exp.iter().enumerate() {
        let hit = (0..act.len()).find(|&j| !used[j] && eq(e, &act[j], false, &mut false));
        match hit {
            Some(j) => used[j] = true,
            None => missing.push(i),
        }
    }
    let mut tolerance = false;
    let mut still_missing = Vec::new();
    for i in missing {
        let mut tol = false;
        let hit = (0..act.len()).find(|&j| !used[j] && eq(&exp[i], &act[j], true, &mut tol));
        match hit {
            Some(j) => {
                used[j] = true;
                tolerance = true;
            }
            None => still_missing.push(i),
        }
    }
    let extra: Vec<usize> = (0..act.len()).filter(|&j| !used[j]).collect();
    if still_missing.is_empty() && extra.is_empty() {
        Ok(tolerance)
    } else {
        Err((still_missing, extra))
    }
}

/// Distance in units in the last place between two finite or infinite doubles.
pub fn ulps(x: f64, y: f64) -> u64 {
    fn ordered(v: f64) -> i128 {
        let bits = v.to_bits() as i64;
        i128::from(if bits < 0 { i64::MIN - bits } else { bits })
    }
    let d = (ordered(x) - ordered(y)).unsigned_abs();
    u64::try_from(d).unwrap_or(u64::MAX)
}

fn float_eq(x: f64, y: f64, allow: bool, tol: &mut bool) -> bool {
    if x.is_nan() || y.is_nan() {
        return x.is_nan() && y.is_nan();
    }
    if x == y {
        return true;
    }
    if allow && x.is_finite() && y.is_finite() && ulps(x, y) <= MAX_ULPS {
        *tol = true;
        return true;
    }
    false
}

fn decimal_eq(d: &Decimal, actual_text: String) -> bool {
    Decimal::parse(&actual_text).as_ref() == Some(d)
}

/// Whether a printed value equals an evaluator value of type `t`.
pub fn value_eq(e: &FV, a: &EV, t: &EvalType, mode: Mode, allow: bool, tol: &mut bool) -> bool {
    match (e, a) {
        (FV::Null, EV::Null) => true,
        (FV::Null, _) | (_, EV::Null) => false,
        (FV::Double(x), EV::Float64(y)) => float_eq(*x, *y, allow, tol),
        (FV::Numeric(d), EV::Numeric(n)) => decimal_eq(d, n.to_string()),
        (FV::BigNumeric(d), EV::BigNumeric(n)) => decimal_eq(d, n.to_string()),
        (FV::Array(arr), EV::Array(items)) => {
            let Some(elem) = t.elem() else {
                return false;
            };
            if arr.order == Order::Unknown || mode == Mode::IgnoreOrder {
                let eq = |x: &FV, y: &EV, allow: bool, tol: &mut bool| {
                    value_eq(x, y, elem, mode, allow, tol)
                };
                match bag_match(&arr.elements, items, &eq) {
                    Ok(used) => {
                        *tol |= used;
                        true
                    }
                    Err(_) => false,
                }
            } else {
                arr.elements.len() == items.len()
                    && arr
                        .elements
                        .iter()
                        .zip(items)
                        .all(|(x, y)| value_eq(x, y, elem, mode, allow, tol))
            }
        }
        (FV::Struct(values), EV::Struct(fields)) => {
            let types = t.fields();
            values.len() == fields.len()
                && types.len() == fields.len()
                && values
                    .iter()
                    .zip(fields)
                    .zip(types)
                    .all(|((x, (_, y)), (_, ft))| value_eq(x, y, ft, mode, allow, tol))
        }
        (FV::Raw { .. }, _) => false,
        (e, a) => convert::eval_value(e, t).is_ok_and(|v| v == *a),
    }
}

/// A short text of a printed value, for diagnostics.
pub fn render(v: &FV) -> String {
    match v {
        FV::Null => "NULL".into(),
        FV::Bool(b) => b.to_string(),
        FV::Int(i) => i.to_string(),
        FV::Double(x) => format!("{x:?}"),
        FV::Float(x) => format!("{x:?}"),
        FV::Numeric(d) | FV::BigNumeric(d) => d.to_string(),
        FV::String(s) => format!("{s:?}"),
        FV::Bytes(b) => format!("b{:?}", String::from_utf8_lossy(b)),
        FV::Date(d) => format!("{:04}-{:02}-{:02}", d.year, d.month, d.day),
        FV::Time(t) => format!(
            "{:02}:{:02}:{:02}.{:012}",
            t.hour, t.minute, t.second, t.picos
        ),
        FV::Datetime { date, time } => {
            format!("{} {}", render(&FV::Date(*date)), render(&FV::Time(*time)))
        }
        FV::Timestamp(ts) => format!("unix {}s + {}ps", ts.unix_seconds, ts.picos),
        FV::Interval(i) => format!("{}mo {}d {}ps", i.months, i.days, i.picos),
        FV::Array(a) => format!(
            "[{}{}]",
            match a.order {
                Order::Unknown => "unknown order: ",
                _ => "",
            },
            a.elements.iter().map(render).collect::<Vec<_>>().join(", ")
        ),
        FV::Struct(vs) => render_row(vs),
        FV::Raw { text, .. } => text.clone(),
    }
}

fn render_row(vs: &[FV]) -> String {
    format!(
        "{{{}}}",
        vs.iter().map(render).collect::<Vec<_>>().join(", ")
    )
}
