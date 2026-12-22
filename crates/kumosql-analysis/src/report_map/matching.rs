//! Ranking the fields against one report column, and what each one shares with it.

use kumosql_core::num::round_half_away;
use std::collections::BTreeSet;

use super::canon::{self, Types};
use super::catalogue::{Catalogue, Field, Hop, Source};
use super::shape::BranchShape;
use super::{
    CandidateLabel, ColumnFormula, ColumnLabel, ColumnMap, ColumnRole, Evidence, FieldCandidate,
    FieldKind,
};
use crate::metrics::diff::readable;
use crate::metrics::{
    diff_metrics, split_words, stem, AggregateFunction, MetricDefinition, MetricDifference,
    MetricGrain, NoMatchResult, PredicateOrigin, ScopedPredicate, ZeroDenominator,
    BUILTIN_ABBREVIATIONS, GENERIC_WEIGHT,
};

/// A name that shares this much with the column is worth listing by itself.
const NAME_THRESHOLD: f64 = 0.2;

pub(super) const SUM_NOTE: &str =
    "Malloy's sum gives 0 where SQL SUM gives NULL for a group with no values";
pub(super) const JOINED_SIDE: &str = "the aggregated column reaches the report from the joined side of a join: a filter on that side may not be recorded, and rows can be missing or repeated";
const DIVISION_NOTE: &str = "the report's `/` fails on a zero denominator; Malloy's gives NULL";
const DATE_NOTE: &str = "Malloy casts a timestamp to a date in the query timezone (UTC unless set)";

/// One column of one branch with every field that shares something with it.
pub(super) struct Mapped {
    pub map: ColumnMap,
    pub branch_index: usize,
    pub definition: MetricDefinition,
    /// Every candidate, best first, with its field.
    pub matches: Vec<(usize, FieldCandidate)>,
    /// Measures with a similar name that provably total another column of the same rows, as
    /// `(field, what it computes)`; set only when no field matches.
    pub lookalikes: Vec<(String, String)>,
}

impl Mapped {
    pub fn unmapped_reason(&self) -> String {
        if let Some(u) = self.definition.unresolved.first() {
            return format!(
                "the report's {} could not be read ({}): {}",
                u.part, u.reason, self.map.formula.text
            );
        }
        match self.map.role {
            ColumnRole::Constant => format!(
                "the column is the constant {}, which no field of the model holds",
                self.map.formula.text
            ),
            _ => format!("no field of the model computes {}", self.map.formula.text),
        }
    }
}

/// The conditions of a report column that limit rows one by one (`WHERE`; not `HAVING`,
/// `QUALIFY`, a join's `ON` or the existence of a joined row).
pub(super) fn row_filters(definition: &MetricDefinition) -> Vec<&ScopedPredicate> {
    definition
        .row_scope
        .iter()
        .chain(definition.time_window.iter())
        .filter(|p| {
            matches!(
                p.origin,
                PredicateOrigin::Where | PredicateOrigin::DataSourceFilter
            )
        })
        .collect()
}

pub(super) fn role_of(definition: &MetricDefinition) -> ColumnRole {
    if definition.aggregate.is_some() || definition.ratio.is_some() {
        return ColumnRole::Measure;
    }
    let Some(measure) = &definition.measure else {
        return ColumnRole::Dimension;
    };
    if measure.expression.contains("agg:")
        || definition.unresolved.iter().any(|u| u.part == "aggregate")
    {
        ColumnRole::Measure
    } else if measure.sources.is_empty()
        && !measure.expression.contains("col:")
        && !measure.expression.starts_with("opaque:")
        && definition.unresolved.iter().all(|u| u.part == "grain")
    {
        ColumnRole::Constant
    } else {
        ColumnRole::Dimension
    }
}

// ------------------------------------------------------------------ joins and paths

/// Whether the report joins the way `hop` does.
pub(super) fn joined(shape: &BranchShape, hop: &Hop) -> bool {
    shape
        .joins
        .iter()
        .any(|j| j.pairs.as_ref() == Some(&hop.pairs))
}

/// Whether every join of the report is a `join_one` of the source, so none repeats a row.
fn joins_accounted(shape: &BranchShape, source: &Source, catalogue_hops: &[&Hop]) -> bool {
    !shape.joins.is_empty()
        && shape.joins.iter().all(|j| {
            j.pairs.as_ref().is_some_and(|pairs| {
                source
                    .joins
                    .iter()
                    .chain(catalogue_hops.iter().copied())
                    .any(|h| &h.pairs == pairs)
            })
        })
}

/// The hops of every path from the source.
fn all_hops(catalogue: &Catalogue, source: usize) -> Vec<&Hop> {
    catalogue
        .fields
        .iter()
        .filter(|f| f.source == source)
        .flat_map(|f| f.hops.iter())
        .collect()
}

/// The Malloy path, from `source`, of the column `meaning` the report reads.
pub(super) fn path_of(
    catalogue: &Catalogue,
    source: usize,
    shape: &BranchShape,
    meaning: &str,
) -> Option<String> {
    let table = canon::split_column(meaning)?.0;
    let own = catalogue.sources[source].table.as_deref();
    let mut found: Vec<&Field> = catalogue
        .fields
        .iter()
        .filter(|f| {
            f.source == source
                && f.kind != FieldKind::Measure
                && f.meaning.as_deref() == Some(meaning)
                && f.hops.iter().all(|h| joined(shape, h))
                && (!f.hops.is_empty() || own == Some(table))
        })
        .collect();
    // the physical column, then a renaming dimension; the shortest path
    found.sort_by_key(|f| (f.hops.len(), f.kind != FieldKind::Column, f.name.clone()));
    found.first().map(|f| quote_path(&f.name))
}

pub(super) fn quote_path(name: &str) -> String {
    name.split('.')
        .map(canon::quote)
        .collect::<Vec<_>>()
        .join(".")
}

/// What one source can say of one report column.
pub(super) struct Context {
    /// The report's row filters as canonical conjuncts.
    pub filters: Vec<BTreeSet<String>>,
    /// Source filters the report does not imply.
    extra_filters: Vec<String>,
    /// Why the draft cannot express the report's rows from this source.
    problems: Vec<String>,
    discharged: bool,
}

pub(super) fn context(
    catalogue: &Catalogue,
    types: &Types,
    shape: &BranchShape,
    source: usize,
    definition: &MetricDefinition,
) -> Context {
    let s = &catalogue.sources[source];
    let mut problems = shape.problems.clone();
    if !s.unread.is_empty() {
        problems.push(format!(
            "parts of source `{}` were not read ({})",
            s.name,
            s.unread.join("; ")
        ));
    }
    let field = |m: &str| path_of(catalogue, source, shape, m);
    let filters = canon::clause_sets(
        row_filters(definition).iter().map(|p| p.predicate.as_str()),
        types,
    );
    for clause in &filters {
        let text = canon::clause_text(clause);
        if canon::to_malloy(&text, &field, types).is_none() {
            problems.push(format!(
                "the report's filter `{}` cannot be written in a `where:` of `{}`",
                readable(&text),
                s.name
            ));
        }
    }
    for p in definition
        .row_scope
        .iter()
        .chain(definition.time_window.iter())
    {
        let what = match p.origin {
            PredicateOrigin::InnerJoin => "an inner join drops rows without a match",
            PredicateOrigin::JoinOn => "a condition in a join's ON limits one side only",
            PredicateOrigin::Qualify => "a QUALIFY keeps some rows",
            PredicateOrigin::Having
                if canon::to_malloy(&p.predicate.replace("agg:", ""), &field, types).is_none() =>
            {
                "a HAVING that cannot be written in Malloy drops groups"
            }
            _ => continue,
        };
        problems.push(format!("{what} (`{}`)", readable(&p.predicate)));
    }
    if let MetricGrain::Keys(keys) = &definition.grain {
        for key in keys {
            if canon::to_malloy(&canon::canonical(key, types), &field, types).is_none() {
                problems.push(format!(
                    "the report groups by `{}`, which `{}` cannot express",
                    readable(key),
                    s.name
                ));
            }
        }
    }
    let extra_filters = s
        .filters
        .iter()
        .filter(|f| !canon::implied(&filters, f))
        .map(|f| readable(&canon::clause_text(f)))
        .collect();
    Context {
        filters,
        extra_filters,
        discharged: joins_accounted(shape, s, &all_hops(catalogue, source)),
        problems,
    }
}

// ------------------------------------------------------------------ names

fn words(name: &str) -> BTreeSet<String> {
    split_words(name)
        .into_iter()
        .flat_map(|w| {
            let expanded = BUILTIN_ABBREVIATIONS
                .iter()
                .find(|(k, _)| *k == w)
                .map_or(w.clone(), |(_, v)| v.to_string());
            split_words(&expanded)
        })
        .map(|w| stem(&w))
        .collect()
}

fn overlap(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    const GENERIC: [&str; 9] = [
        "count", "total", "amount", "number", "sum", "average", "value", "day", "date",
    ];
    let weight = |w: &String| {
        if GENERIC.contains(&w.as_str()) {
            GENERIC_WEIGHT
        } else {
            1.0
        }
    };
    let shared: f64 = a.intersection(b).map(weight).sum();
    let all: f64 = a.union(b).map(weight).sum();
    if all > 0.0 {
        shared / all
    } else {
        0.0
    }
}

fn name_score(column: &str, field: &Field) -> f64 {
    let column = words(column);
    let full = overlap(&column, &words(&field.name.replace('.', "_")));
    let leaf = overlap(&column, &words(field.leaf()));
    round_half_away(full.max(leaf), 3)
}

// ------------------------------------------------------------------ measures

fn expression(definition: &MetricDefinition, types: &Types) -> Option<String> {
    definition
        .measure
        .as_ref()
        .map(|m| canon::canonical(&m.expression, types))
}

fn condition(definition: &MetricDefinition, types: &Types) -> Vec<BTreeSet<String>> {
    canon::clause_sets(
        definition.conditional.iter().map(|c| c.predicate.as_str()),
        types,
    )
}

fn same_aggregate(a: &MetricDefinition, b: &MetricDefinition) -> bool {
    match (&a.ratio, &b.ratio) {
        (Some(x), Some(y)) => {
            same_aggregate(&x.numerator, &y.numerator)
                && same_aggregate(&x.denominator, &y.denominator)
        }
        (None, None) => a.aggregate.is_some() && a.aggregate == b.aggregate,
        _ => false,
    }
}

fn same_column(a: &MetricDefinition, b: &MetricDefinition, types: &Types) -> bool {
    match (&a.ratio, &b.ratio) {
        (Some(x), Some(y)) => {
            same_column(&x.numerator, &y.numerator, types)
                && same_column(&x.denominator, &y.denominator, types)
        }
        (None, None) => {
            let a = expression(a, types);
            a.is_some() && a == expression(b, types)
        }
        _ => false,
    }
}

fn same_condition(a: &MetricDefinition, b: &MetricDefinition, types: &Types) -> bool {
    match (&a.ratio, &b.ratio) {
        (Some(x), Some(y)) => {
            same_condition(&x.numerator, &y.numerator, types)
                && same_condition(&x.denominator, &y.denominator, types)
        }
        (None, None) => condition(a, types) == condition(b, types),
        _ => false,
    }
}

/// The columns the measured values and conditions of `definition` read.
fn value_columns(definition: &MetricDefinition, out: &mut BTreeSet<(String, String)>) {
    if let Some(m) = &definition.measure {
        out.extend(canon::columns_of(&m.expression));
    }
    if let Some(c) = &definition.conditional {
        out.extend(canon::columns_of(&c.predicate));
    }
    if let Some(r) = &definition.ratio {
        value_columns(&r.numerator, out);
        value_columns(&r.denominator, out);
    }
}

/// One of the two is `COUNT(DISTINCT primary_key)` and the other counts rows.
fn key_count(a: &MetricDefinition, b: &MetricDefinition, source: &Source) -> bool {
    let (Some(x), Some(y), Some(key), Some(table)) = (
        &a.aggregate,
        &b.aggregate,
        &source.primary_key,
        &source.table,
    ) else {
        return false;
    };
    let key = format!("col:{table}.{}", key.trim_matches('`').to_ascii_lowercase());
    let counts = |d: &MetricDefinition| d.measure.as_ref().map(|m| m.expression.clone());
    let pair = |distinct: &MetricDefinition, rows: &MetricDefinition| {
        counts(distinct).is_some_and(|e| e.to_ascii_lowercase() == key)
            && counts(rows).as_deref() == Some("*")
    };
    x.function == AggregateFunction::Count
        && y.function == AggregateFunction::Count
        && ((x.distinct && !y.distinct && pair(a, b)) || (!x.distinct && y.distinct && pair(b, a)))
}

/// Whether the measure shares enough of the report column's structure to be a likely field.
fn shares_structure(
    report: &MetricDefinition,
    field: &MetricDefinition,
    source: &Source,
    types: &Types,
) -> bool {
    match (&report.ratio, &field.ratio) {
        (Some(x), Some(y)) => {
            let numerator = same_aggregate(&x.numerator, &y.numerator)
                && same_column(&x.numerator, &y.numerator, types)
                && expression(&x.numerator, types).as_deref() != Some("*");
            numerator && same_aggregate(&x.denominator, &y.denominator)
                || same_column(report, field, types) && same_aggregate(report, field)
        }
        (None, None) => {
            (same_aggregate(report, field) && same_column(report, field, types))
                || key_count(report, field, source)
        }
        _ => false,
    }
}

/// The two definitions as the draft would compute them, side by side: the field grouped as the
/// report is, over the report's rows and the source's filters.
struct Comparison {
    report: MetricDefinition,
    field: MetricDefinition,
    notes: Vec<String>,
}

fn align(
    report: &MetricDefinition,
    field: &MetricDefinition,
    context: &Context,
    source: &Source,
    types: &Types,
) -> Comparison {
    let mut r = report.clone();
    let mut f = field.clone();
    let mut notes = Vec::new();
    align_part(&mut r, &mut f, context, source, types, &mut notes);
    if let (Some(x), Some(y)) = (&mut r.ratio, &mut f.ratio) {
        if x.zero_denominator == ZeroDenominator::Error
            && y.zero_denominator == ZeroDenominator::Null
        {
            y.zero_denominator = ZeroDenominator::Error;
            notes.push(DIVISION_NOTE.to_string());
        }
        align_part(
            &mut x.numerator,
            &mut y.numerator,
            context,
            source,
            types,
            &mut notes,
        );
        align_part(
            &mut x.denominator,
            &mut y.denominator,
            context,
            source,
            types,
            &mut notes,
        );
    }
    notes.sort();
    notes.dedup();
    Comparison {
        report: r,
        field: f,
        notes,
    }
}

fn align_part(
    report: &mut MetricDefinition,
    field: &mut MetricDefinition,
    context: &Context,
    source: &Source,
    types: &Types,
    notes: &mut Vec<String>,
) {
    if context.discharged {
        report.fanout_risk.clear();
    }
    field.grain = report.grain.clone();
    let source_filters: Vec<ScopedPredicate> = source
        .filters
        .iter()
        .map(|clause| ScopedPredicate {
            predicate: canon::clause_text(clause),
            origin: PredicateOrigin::Where,
            origin_model: source.name.clone(),
            location: None,
        })
        .collect();
    // The report's own filters are carried in the draft, so the field reads them too.
    field.row_scope = report
        .row_scope
        .iter()
        .filter(|p| p.origin != PredicateOrigin::InnerJoin && p.origin != PredicateOrigin::Qualify)
        .cloned()
        .chain(source_filters)
        .collect();
    field.time_window = report
        .time_window
        .iter()
        .filter(|p| p.origin != PredicateOrigin::InnerJoin && p.origin != PredicateOrigin::Qualify)
        .cloned()
        .collect();
    for side in [&mut *report, &mut *field] {
        if let Some(c) = &mut side.conditional {
            c.predicate = canon::canonical(&c.predicate, types);
        }
        if let Some(m) = &mut side.measure {
            m.expression = canon::canonical(&m.expression, types);
        }
        for p in side.row_scope.iter_mut().chain(side.time_window.iter_mut()) {
            p.predicate = canon::canonical(&p.predicate, types);
        }
    }
    field.null_handling.empty_input_result = report.null_handling.empty_input_result;
    let sums = |d: &MetricDefinition| {
        d.aggregate
            .as_ref()
            .is_some_and(|a| a.function == AggregateFunction::Sum && !a.distinct)
    };
    if sums(report) && sums(field) {
        // `COALESCE(SUM(x), 0)` is what Malloy's sum gives; without it, NULL and 0 differ.
        if report.null_handling.result_default.as_deref() == Some("0") {
            report.null_handling.result_default = None;
        } else {
            if report.null_handling.measure_default.as_deref() == Some("0") {
                report.null_handling.measure_default = None;
            }
            if report.null_handling.no_match_result == NoMatchResult::Null {
                notes.push(SUM_NOTE.to_string());
            }
        }
        field.null_handling.no_match_result = report.null_handling.no_match_result;
    }
}

fn shown(side: &Option<crate::metrics::DifferenceSide>) -> Option<String> {
    side.as_ref().map(|s| readable(&s.fragment))
}

/// One sentence for a difference, naming the report and the field.
fn sentence(difference: &MetricDifference) -> String {
    let what = difference.kind.name().replace('_', " ");
    if difference.kind == crate::metrics::DifferenceKind::Unresolved {
        return difference
            .explanation
            .replace("A's", "the report's")
            .replace("B's", "the field's")
            .replace("side A", "the report")
            .replace("side B", "the field");
    }
    let out = match (shown(&difference.left), shown(&difference.right)) {
        (Some(a), Some(b)) => format!("{what}: the report has `{a}`, the field has `{b}`"),
        (Some(a), None) => format!("{what}: the report has `{a}`, the field does not"),
        (None, Some(b)) => format!("{what}: the field has `{b}`, the report does not"),
        (None, None) => what,
    };
    match difference.nested.as_slice() {
        [] => out,
        nested => format!(
            "{out} ({})",
            nested.iter().map(sentence).collect::<Vec<_>>().join("; ")
        ),
    }
}

/// The rows the two sides of a ratio read are the rows of the column.
fn uneven_ratio(definition: &MetricDefinition, context: &Context, types: &Types) -> bool {
    definition.ratio.as_ref().is_some_and(|r| {
        [&r.numerator, &r.denominator].iter().any(|side| {
            let mut own = canon::clause_sets(
                row_filters(side).iter().map(|p| p.predicate.as_str()),
                types,
            );
            let mut whole = context.filters.clone();
            own.sort();
            whole.sort();
            own != whole
        })
    })
}

struct Scored {
    evidence: Evidence,
    differences: Vec<String>,
    notes: Vec<String>,
    structural: bool,
}

fn measure_match(
    catalogue: &Catalogue,
    types: &Types,
    shape: &BranchShape,
    report: &MetricDefinition,
    context: &Context,
    field: &Field,
    name: f64,
) -> Option<Scored> {
    let definition = field.definition.as_ref()?;
    let source = &catalogue.sources[field.source];
    let mut columns = BTreeSet::new();
    value_columns(report, &mut columns);
    let same_table = source.table.is_some()
        && source.table == shape.driving
        && columns
            .iter()
            .all(|(t, _)| Some(t.as_str()) == source.table.as_deref());
    let same_column = same_column(report, definition, types);
    let same_aggregate = same_aggregate(report, definition);
    let same_filter = same_condition(report, definition, types) && context.extra_filters.is_empty();
    let own_rows = same_table && shares_structure(report, definition, source, types);
    // A column of a joined relation: the definition may miss that side's filters, and its rows
    // are not the source's.
    let joined_side = !own_rows
        && !shape.joins.is_empty()
        && !columns.is_empty()
        && source.table != shape.driving
        && columns
            .iter()
            .all(|(t, _)| Some(t.as_str()) == source.table.as_deref())
        && same_aggregate
        && same_column;
    let structural = own_rows || joined_side;
    let evidence = Evidence {
        same_table,
        same_aggregate,
        same_column,
        same_filter,
        similar_name: name > 0.0,
        name_score: name,
    };
    let mut differences = Vec::new();
    let mut notes = Vec::new();
    if structural {
        let compared = align(report, definition, context, source, types);
        let diff = diff_metrics(&compared.report, &compared.field);
        differences.extend(diff.differences.iter().map(sentence));
        if differences.is_empty() && !diff.equal_definitions {
            differences.push("a part of the report or of the measure could not be read".into());
        }
        if !report.fully_resolved() && differences.is_empty() {
            differences.push("a part of the report's column could not be read".into());
        }
        if uneven_ratio(report, context, types) {
            differences.push("the numerator and the denominator read different rows".into());
        }
        if key_count(report, definition, source) {
            differences.push(format!(
                "one counts distinct `{}` and the other counts rows: equal only if the declared primary_key of `{}` is unique",
                source.primary_key.as_deref().unwrap_or_default(),
                source.name
            ));
        }
        differences.extend(context.problems.iter().cloned());
        for f in &context.extra_filters {
            let text = format!(
                "source `{}` filters on `{f}`, which the report does not",
                source.name
            );
            if !differences.iter().any(|d| d.contains(f.as_str())) {
                differences.push(text);
            }
        }
        if joined_side {
            differences.push(JOINED_SIDE.to_string());
        }
        notes = compared.notes;
        if context.discharged {
            notes.push(join_note(catalogue, field.source, shape));
        }
    } else {
        if !same_table {
            differences.push(table_difference(source, shape));
        }
        if !same_aggregate {
            differences.push("a different aggregate".into());
        }
        if !same_column {
            differences.push("a different column".into());
        }
    }
    Some(Scored {
        evidence,
        differences,
        notes,
        structural,
    })
}

fn table_difference(source: &Source, shape: &BranchShape) -> String {
    let short = |t: Option<&str>| {
        t.and_then(|t| t.rsplit('.').next())
            .unwrap_or("an unknown table")
            .to_string()
    };
    format!(
        "the report reads rows of `{}`; source `{}` is over `{}`",
        short(shape.driving.as_deref()),
        source.name,
        short(source.table.as_deref())
    )
}

fn join_note(catalogue: &Catalogue, source: usize, shape: &BranchShape) -> String {
    let keys: BTreeSet<String> = all_hops(catalogue, source)
        .into_iter()
        .chain(catalogue.sources[source].joins.iter())
        .filter(|h| joined(shape, h))
        .map(|h| readable(&h.key))
        .collect();
    format!(
        "assumes {} is unique, as the Malloy primary_key states",
        keys.into_iter().collect::<Vec<_>>().join(", ")
    )
}

// ------------------------------------------------------------------ dimensions

fn dimension_match(
    catalogue: &Catalogue,
    types: &Types,
    shape: &BranchShape,
    report: &MetricDefinition,
    context: &Context,
    field: &Field,
    name: f64,
) -> Option<Scored> {
    let source = &catalogue.sources[field.source];
    let written = report.measure.as_ref()?;
    let want = canon::canonical(&written.expression, types);
    let have = field.meaning.as_deref()?;
    let want_columns = canon::columns_of(&want);
    let have_columns = canon::columns_of(have);
    let same_column = want == have;
    let shares_column = !want_columns.is_empty() && want_columns == have_columns;
    let same_table = source.table.is_some()
        && source.table == shape.driving
        && field.hops.iter().all(|h| joined(shape, h));
    let structural = same_column || shares_column;
    let mut differences = Vec::new();
    let mut notes = Vec::new();
    if !same_column {
        differences.push(format!(
            "the report computes `{}`; the field is `{}`",
            readable(&want),
            readable(have)
        ));
    }
    if !same_table {
        if source.table != shape.driving {
            differences.push(table_difference(source, shape));
        } else {
            differences.push(format!(
                "the report does not join the way `{}.{}` does",
                source.name, field.name
            ));
        }
    }
    if !report.fully_resolved() {
        differences.push("a part of the report's column could not be read".into());
    }
    if structural {
        differences.extend(context.problems.iter().cloned());
        differences.extend(context.extra_filters.iter().map(|f| {
            format!(
                "source `{}` filters on `{f}`, which the report does not",
                source.name
            )
        }));
        if want.contains("DATE(col:")
            && want_columns
                .iter()
                .any(|(t, c)| types.of(&format!("col:{t}.{c}")) != Some("DATE"))
        {
            notes.push(DATE_NOTE.to_string());
        }
        if !field.hops.is_empty() {
            notes.push(join_note(catalogue, field.source, shape));
        }
    }
    Some(Scored {
        evidence: Evidence {
            same_table,
            same_aggregate: true,
            same_column,
            same_filter: context.extra_filters.is_empty(),
            similar_name: name > 0.0,
            name_score: name,
        },
        differences,
        notes,
        structural,
    })
}

// ------------------------------------------------------------------ one column

/// The aggregate (or ratio) a definition computes, readably.
fn value(d: &MetricDefinition) -> String {
    if let Some(r) = &d.ratio {
        return format!("{} / {}", value(&r.numerator), value(&r.denominator));
    }
    let expression = d
        .measure
        .as_ref()
        .map_or_else(|| "?".to_string(), |m| readable(&m.expression));
    let mut out = match &d.aggregate {
        Some(a) => format!(
            "{}({}{expression})",
            function_name(&a.function),
            if a.distinct { "DISTINCT " } else { "" }
        ),
        None => expression,
    };
    if let Some(c) = &d.conditional {
        out.push_str(&format!(" where {}", readable(&c.predicate)));
    }
    if d.scale.multiplier != "1" {
        out.push_str(&format!(" * {}", d.scale.multiplier));
    }
    if d.scale.offset != "0" {
        out.push_str(&format!(" + {}", d.scale.offset));
    }
    if d.scale.rounding.is_some() {
        out.push_str(" rounded");
    }
    out
}

fn formula(definition: &MetricDefinition, shape: &BranchShape) -> ColumnFormula {
    let filters: Vec<String> = definition
        .row_scope
        .iter()
        .chain(definition.time_window.iter())
        .map(|p| readable(&p.predicate))
        .collect();
    let grain: Vec<String> = match &definition.grain {
        MetricGrain::Keys(keys) => keys.iter().map(|k| readable(k)).collect(),
        MetricGrain::Table => Vec::new(),
        MetricGrain::Unknown(reason) => vec![format!("unknown ({reason})")],
    };
    let mut text = value(definition);
    if !filters.is_empty() {
        text.push_str(&format!("; rows: {}", filters.join(" and ")));
    }
    if role_of(definition) == ColumnRole::Measure && !grain.is_empty() {
        text.push_str(&format!("; grain: {}", grain.join(", ")));
    }
    let mut columns = BTreeSet::new();
    value_columns(definition, &mut columns);
    let columns = columns
        .into_iter()
        .map(|(t, c)| readable(&format!("col:{t}.{c}")))
        .collect();
    ColumnFormula {
        text,
        aggregate: definition.aggregate.as_ref().map(|a| {
            format!(
                "{}{}",
                function_name(&a.function),
                if a.distinct { " DISTINCT" } else { "" }
            )
        }),
        columns,
        filters,
        grain,
        trace: shape.trace.clone(),
        unresolved: definition.unresolved.clone(),
    }
}

pub(super) fn function_name(function: &AggregateFunction) -> String {
    match function {
        AggregateFunction::Sum => "SUM".into(),
        AggregateFunction::Count => "COUNT".into(),
        AggregateFunction::Avg => "AVG".into(),
        AggregateFunction::Min => "MIN".into(),
        AggregateFunction::Max => "MAX".into(),
        AggregateFunction::AnyValue => "ANY_VALUE".into(),
        AggregateFunction::ApproxCountDistinct => "APPROX_COUNT_DISTINCT".into(),
        AggregateFunction::ApproxQuantiles => "APPROX_QUANTILES".into(),
        AggregateFunction::Other(name) => name.clone(),
    }
}

/// Matches one column of one branch against every field.
pub(super) fn map_column(
    catalogue: &Catalogue,
    types: &Types,
    shape: &BranchShape,
    column: &str,
    branch: Option<usize>,
    definition: MetricDefinition,
    top: usize,
) -> Mapped {
    let role = role_of(&definition);
    let contexts: Vec<Context> = (0..catalogue.sources.len())
        .map(|i| context(catalogue, types, shape, i, &definition))
        .collect();
    let mut matches: Vec<(usize, FieldCandidate, usize)> = Vec::new();
    for (index, field) in catalogue.fields.iter().enumerate() {
        let wanted = match role {
            ColumnRole::Measure => field.kind == FieldKind::Measure,
            ColumnRole::Dimension => field.kind != FieldKind::Measure,
            ColumnRole::Constant => false,
        };
        if !wanted {
            continue;
        }
        let name = name_score(column, field);
        let context = &contexts[field.source];
        let scored = match role {
            ColumnRole::Measure => {
                measure_match(catalogue, types, shape, &definition, context, field, name)
            }
            _ => dimension_match(catalogue, types, shape, &definition, context, field, name),
        };
        let scored = scored.unwrap_or_else(|| Scored {
            evidence: Evidence {
                same_table: false,
                same_aggregate: false,
                same_column: false,
                same_filter: false,
                similar_name: name > 0.0,
                name_score: name,
            },
            differences: vec!["the field's definition was not read".into()],
            notes: Vec::new(),
            structural: false,
        });
        let label = if scored.structural && scored.differences.is_empty() {
            CandidateLabel::Proven
        } else if scored.structural {
            CandidateLabel::Likely
        } else if name >= NAME_THRESHOLD {
            CandidateLabel::NameOnly
        } else {
            continue;
        };
        let e = &scored.evidence;
        let part = |b: bool, w: f64| if b { w } else { 0.0 };
        let score = match label {
            CandidateLabel::Proven => 0.9 + 0.1 * name,
            CandidateLabel::Likely => {
                part(e.same_table, 0.2)
                    + part(e.same_column, 0.2)
                    + part(e.same_aggregate, 0.2)
                    + part(e.same_filter, 0.15)
                    + 0.1 * name
            }
            CandidateLabel::NameOnly => 0.3 * name,
        };
        let source = &catalogue.sources[field.source];
        matches.push((
            index,
            FieldCandidate {
                field: format!("{}.{}", source.name, field.name),
                source: source.name.clone(),
                kind: field.kind,
                file: field.file.clone(),
                line: field.line,
                score: round_half_away(score, 3),
                evidence: scored.evidence,
                differences: scored.differences,
                notes: scored.notes,
                label,
            },
            // declared before physical, unfiltered and direct first
            usize::from(field.kind == FieldKind::Column) * 100
                + source.filters.len() * 10
                + field.hops.len(),
        ));
    }
    matches.sort_by(|a, b| {
        b.1.label
            .cmp(&a.1.label)
            .then(b.1.score.total_cmp(&a.1.score))
            .then(a.1.differences.len().cmp(&b.1.differences.len()))
            .then(a.2.cmp(&b.2))
            .then_with(|| a.1.field.cmp(&b.1.field))
    });
    let mut lookalikes = Vec::new();
    if role == ColumnRole::Measure
        && definition.fully_resolved()
        && matches
            .iter()
            .all(|m| m.1.label == CandidateLabel::NameOnly)
    {
        matches.retain(|(index, candidate, _)| {
            let Some(other) = &catalogue.fields[*index].definition else {
                return true;
            };
            let e = &candidate.evidence;
            let another_total =
                e.same_table && e.same_aggregate && !e.same_column && other.unresolved.is_empty();
            if another_total {
                lookalikes.push((candidate.field.clone(), value(other)));
            }
            !another_total
        });
    }
    let label = match matches.first().map(|m| m.1.label) {
        Some(CandidateLabel::Proven) => ColumnLabel::Proven,
        Some(CandidateLabel::Likely) => ColumnLabel::Likely,
        _ => ColumnLabel::NoMeasureYet,
    };
    let formula = formula(&definition, shape);
    let candidates = matches.iter().take(top).map(|m| m.1.clone()).collect();
    Mapped {
        map: ColumnMap {
            column: column.to_string(),
            branch,
            role,
            formula,
            label,
            candidates,
            suggested_malloy: None,
            check: None,
        },
        branch_index: branch.map_or(0, |b| b - 1),
        definition,
        matches: matches.into_iter().map(|(i, c, _)| (i, c)).collect(),
        lookalikes,
    }
}
