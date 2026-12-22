//! The draft `.malloy` file, the text suggested for what the model lacks, and the checks that
//! settle what is not proven.

use std::collections::BTreeSet;

use super::canon::{self, Types};
use super::catalogue::Catalogue;
use super::matching::{self, path_of, Mapped};
use super::shape::BranchShape;
use super::{CandidateLabel, ColumnLabel, ColumnRole, FieldKind, SuggestedMalloy};
use crate::metrics::diff::readable;
use crate::metrics::{
    AggregateFunction, MetricDefinition, MetricGrain, PredicateOrigin, RoundingFunction,
};

pub(super) struct Drafted {
    pub text: String,
    /// The sources the runs read.
    pub sources: Vec<String>,
    pub not_carried_over: Vec<String>,
}

/// The source one branch runs.
struct RunSource {
    /// `None`: the model has no source over the branch's table.
    index: Option<usize>,
    name: String,
    file: String,
    /// A `source:` statement the draft needs first.
    declaration: Option<String>,
}

pub(super) fn write(
    report: &str,
    catalogue: &Catalogue,
    types: &Types,
    shapes: &[BranchShape],
    mapped: &mut [Mapped],
) -> Drafted {
    let short = report.rsplit('.').next().unwrap_or(report);
    let mut imports: BTreeSet<String> = BTreeSet::new();
    let mut sources: Vec<String> = Vec::new();
    let mut declared: BTreeSet<String> = BTreeSet::new();
    let mut blocks: Vec<String> = Vec::new();
    let mut not_carried: Vec<String> = Vec::new();

    for (branch, shape) in shapes.iter().enumerate() {
        same_rows(types, branch, mapped);
        let columns: Vec<usize> = (0..mapped.len())
            .filter(|&i| mapped[i].branch_index == branch)
            .collect();
        let Some(run) = run_source(catalogue, types, shape, &columns, mapped) else {
            let mut block = String::new();
            for &i in &columns {
                let reason = "the table the report reads could not be told";
                block.push_str(&comment(&format!(
                    "{}: not mapped: {reason}",
                    mapped[i].map.column
                )));
                set_check(
                    &mut mapped[i],
                    format!("read the FROM of the report: {}", shape.problems.join("; ")),
                );
            }
            blocks.push(block);
            continue;
        };
        if let Some(index) = run.index {
            let file = &catalogue.sources[index].file;
            if !file.is_empty() {
                imports.insert(file.clone());
            }
        }
        if !sources.contains(&run.name) {
            sources.push(run.name.clone());
        }

        let mut where_items: Vec<String> = Vec::new();
        let mut having_items: Vec<String> = Vec::new();
        let mut group_by: Vec<(String, String)> = Vec::new();
        let mut aggregate: Vec<(String, String)> = Vec::new();
        let mut measures: Vec<(String, String)> = Vec::new();
        let mut comments: Vec<String> = Vec::new();
        let mut taken: BTreeSet<String> = run
            .index
            .map(|i| catalogue.sources[i].names.clone())
            .unwrap_or_default();
        let field = |meaning: &str| -> Option<String> {
            match run.index {
                Some(i) => path_of(catalogue, i, shape, meaning),
                None => canon::split_column(meaning)
                    .filter(|(t, _)| Some(*t) == shape.driving.as_deref())
                    .map(|(_, c)| canon::quote(c)),
            }
        };

        // Row and group filters.
        for &i in &columns {
            let definition = &mapped[i].definition;
            for clause in canon::clause_sets(
                matching::row_filters(definition)
                    .iter()
                    .map(|p| p.predicate.as_str()),
                types,
            ) {
                let text = canon::clause_text(&clause);
                match canon::to_malloy(&text, &field, types) {
                    Some(m) => push_once(&mut where_items, m),
                    None => push_once(
                        &mut not_carried,
                        format!("the filter `{}`", readable(&text)),
                    ),
                }
            }
            for p in definition
                .row_scope
                .iter()
                .chain(definition.time_window.iter())
            {
                match p.origin {
                    PredicateOrigin::Having => {
                        let text = canon::canonical(&p.predicate, types).replace("agg:", "");
                        match canon::to_malloy(&text, &field, types) {
                            Some(m) => push_once(&mut having_items, m),
                            None => push_once(
                                &mut not_carried,
                                format!("HAVING `{}`", readable(&p.predicate)),
                            ),
                        }
                    }
                    PredicateOrigin::Qualify => push_once(
                        &mut not_carried,
                        format!("QUALIFY `{}`", readable(&p.predicate)),
                    ),
                    PredicateOrigin::InnerJoin => push_once(
                        &mut not_carried,
                        format!(
                            "the inner join that drops rows without a match (`{}`)",
                            readable(&p.predicate)
                        ),
                    ),
                    _ => {}
                }
            }
        }

        // Outputs.
        let mut grouped: Vec<String> = Vec::new();
        for &i in &columns {
            let column = mapped[i].map.column.clone();
            let role = mapped[i].map.role;
            let output = canon::quote(&column);
            let proven = mapped[i]
                .matches
                .iter()
                .find(|(f, c)| {
                    c.label == CandidateLabel::Proven
                        && Some(catalogue.fields[*f].source) == run.index
                })
                .map(|(f, _)| matching::quote_path(&catalogue.fields[*f].name));
            let suggestion = suggest(types, shape, &field, &mapped[i].definition, role);
            let expression = match (&proven, &suggestion) {
                (Some(path), _) => Some(path.clone()),
                (None, Ok(expr)) if role == ColumnRole::Measure => {
                    let name = fresh(&column, &mut taken);
                    measures.push((name.clone(), expr.clone()));
                    Some(name)
                }
                (None, Ok(expr)) => Some(expr.clone()),
                (None, Err(_)) => None,
            };
            if mapped[i].map.label != ColumnLabel::Proven {
                if let (Ok(expr), false) = (&suggestion, role == ColumnRole::Constant) {
                    let keyword = if role == ColumnRole::Measure {
                        "measure"
                    } else {
                        "dimension"
                    };
                    let name = if role == ColumnRole::Measure {
                        expression.clone().unwrap_or_else(|| output.clone())
                    } else {
                        output.clone()
                    };
                    mapped[i].map.suggested_malloy = Some(SuggestedMalloy {
                        source: run.name.clone(),
                        file: run.file.clone(),
                        text: format!("{keyword}: {name} is {expr}"),
                    });
                }
                let mut check = check_of(catalogue, shape, &mapped[i], &suggestion);
                for (field, computes) in &mapped[i].lookalikes {
                    check.push_str(&format!(
                        "; `{field}` has a similar name but computes {computes}, so it is not this column"
                    ));
                }
                set_check(&mut mapped[i], check);
            }
            match expression {
                Some(expr) if role == ColumnRole::Measure => aggregate.push((output, expr)),
                Some(expr) => {
                    if let Some(m) = &mapped[i].definition.measure {
                        grouped.push(canon::canonical(&m.expression, types));
                    }
                    group_by.push((output, expr));
                }
                None => comments.push(format!(
                    "{column}: not mapped: {}",
                    suggestion.err().unwrap_or_default()
                )),
            }
        }

        // Group keys the report does not output.
        let grain = columns
            .iter()
            .find(|&&i| mapped[i].map.role == ColumnRole::Measure)
            .map(|&i| mapped[i].definition.grain.clone());
        if let Some(MetricGrain::Keys(keys)) = grain {
            for key in keys {
                let key = canon::canonical(&key, types);
                if grouped.contains(&key) {
                    continue;
                }
                let base = canon::columns_of(&key)
                    .into_iter()
                    .next()
                    .map_or_else(|| "group_key".to_string(), |(_, c)| c);
                match canon::to_malloy(&key, &field, types) {
                    Some(expr) => group_by.push((fresh(&base, &mut taken), expr)),
                    None => push_once(
                        &mut not_carried,
                        format!("the group key `{}`", readable(&key)),
                    ),
                }
            }
        }
        if shape.row_level && !shape.distinct {
            push_once(
                &mut not_carried,
                "the report is row by row; group_by returns each distinct row once".to_string(),
            );
        }

        let mut order_by: Vec<String> = Vec::new();
        let mut limit: Option<String> = None;
        let ending = &shape.ending;
        if ending.limit_unread {
            push_once(&mut not_carried, "ORDER BY or LIMIT".to_string());
        }
        if ending.order_by.is_some() || ending.limit.is_some() {
            let outputs: Vec<&str> = group_by
                .iter()
                .chain(&aggregate)
                .map(|(n, _)| n.as_str())
                .collect();
            let entries: Option<Vec<String>> = ending
                .order_by
                .iter()
                .flatten()
                .map(|(name, desc)| {
                    let name = canon::quote(name);
                    outputs
                        .contains(&name.as_str())
                        .then(|| format!("{name}{}", if *desc { " desc" } else { "" }))
                })
                .collect();
            match entries {
                Some(entries) if shapes.len() == 1 && !entries.is_empty() => {
                    order_by = entries;
                    limit = ending.limit.clone();
                }
                _ => {
                    if ending.order_by.is_some() {
                        push_once(&mut not_carried, "ORDER BY".to_string());
                    }
                    if ending.limit.is_some() {
                        push_once(&mut not_carried, "LIMIT".to_string());
                    }
                }
            }
        }

        // Text.
        let mut block = String::new();
        if shapes.len() > 1 {
            block.push_str(&comment(&format!(
                "branch {} of {}",
                branch + 1,
                shapes.len()
            )));
        }
        for c in &comments {
            block.push_str(&comment(c));
        }
        if group_by.is_empty() && aggregate.is_empty() {
            blocks.push(block);
            continue;
        }
        if let Some(declaration) = &run.declaration {
            if declared.insert(run.name.clone()) {
                block.push_str(declaration);
            }
        }
        let mut name = run.name.clone();
        if !measures.is_empty() {
            let mut refined = format!("{short}_{}", run.name);
            if shapes.len() > 1 {
                refined.push_str(&format!("_{}", branch + 1));
            }
            name = canon::quote(&refined);
            block.push_str(&format!(
                "source: {name} is {} extend {{\n  measure:\n",
                canon::quote(&run.name)
            ));
            for (m, expr) in &measures {
                block.push_str(&format!("    {m} is {expr}\n"));
            }
            block.push_str("}\n\n");
        } else {
            name = canon::quote(&name);
        }
        block.push_str(&format!("run: {name} -> {{\n"));
        section(&mut block, "where", &where_items);
        let named = |items: &[(String, String)]| -> Vec<String> {
            items.iter().map(|(n, e)| format!("{n} is {e}")).collect()
        };
        section(&mut block, "group_by", &named(&group_by));
        section(&mut block, "aggregate", &named(&aggregate));
        section(&mut block, "having", &having_items);
        section(&mut block, "order_by", &order_by);
        if let Some(limit) = limit {
            block.push_str(&format!("  limit: {limit}\n"));
        }
        block.push_str("}\n");
        blocks.push(block);
    }

    if shapes.iter().any(|s| s.union_distinct) {
        not_carried.push("UNION drops duplicate rows across the branches".to_string());
    }
    let mut text = comment(&format!(
        "Draft mapping of `{report}` onto the Malloy model. Review before use."
    ));
    for c in &not_carried {
        text.push_str(&comment(&format!("Not carried over: {c}")));
    }
    for file in &imports {
        text.push_str(&format!("import \"{file}\"\n"));
    }
    for block in blocks {
        text.push('\n');
        text.push_str(&block);
    }
    Drafted {
        text,
        sources,
        not_carried_over: not_carried,
    }
}

fn comment(text: &str) -> String {
    format!("// {}\n", text.replace(['\n', '\r'], " "))
}

fn push_once(items: &mut Vec<String>, item: String) {
    if !items.contains(&item) {
        items.push(item);
    }
}

fn section(out: &mut String, keyword: &str, items: &[String]) {
    if !items.is_empty() {
        out.push_str(&format!("  {keyword}:\n    {}\n", items.join(",\n    ")));
    }
}

/// A name no field of the source and no earlier suggestion uses.
fn fresh(column: &str, taken: &mut BTreeSet<String>) -> String {
    let mut name = column.to_string();
    if taken.contains(&name.to_ascii_lowercase()) {
        name = format!("report_{column}");
        let mut n = 2;
        while taken.contains(&name.to_ascii_lowercase()) {
            name = format!("report_{column}_{n}");
            n += 1;
        }
    }
    taken.insert(name.to_ascii_lowercase());
    canon::quote(&name)
}

fn set_check(mapped: &mut Mapped, check: String) {
    mapped.map.check = Some(check);
}

/// The run has one `where:`, so a column that reads other rows than most of its branch is not
/// proven by it.
fn same_rows(types: &Types, branch: usize, mapped: &mut [Mapped]) {
    let rows = |m: &Mapped| {
        let mut sets = canon::clause_sets(
            matching::row_filters(&m.definition)
                .iter()
                .map(|p| p.predicate.as_str()),
            types,
        );
        sets.sort();
        sets
    };
    let columns: Vec<usize> = (0..mapped.len())
        .filter(|&i| mapped[i].branch_index == branch && mapped[i].map.role != ColumnRole::Constant)
        .collect();
    let all: Vec<_> = columns.iter().map(|&i| rows(&mapped[i])).collect();
    let Some(common) = all
        .iter()
        .max_by_key(|s| all.iter().filter(|o| o == s).count())
        .cloned()
    else {
        return;
    };
    for (&i, own) in columns.iter().zip(&all) {
        if *own == common {
            continue;
        }
        let m = &mut mapped[i];
        let difference =
            "the column reads different rows than the other columns of the report".to_string();
        for (_, c) in m.matches.iter_mut() {
            if c.label == CandidateLabel::Proven {
                c.label = CandidateLabel::Likely;
                c.differences.push(difference.clone());
            }
        }
        for c in &mut m.map.candidates {
            if c.label == CandidateLabel::Proven {
                c.label = CandidateLabel::Likely;
                c.differences.push(difference.clone());
            }
        }
        if m.map.label == ColumnLabel::Proven {
            m.map.label = ColumnLabel::Likely;
        }
    }
}

/// The source over the branch's table that serves the most columns.
fn run_source(
    catalogue: &Catalogue,
    types: &Types,
    shape: &BranchShape,
    columns: &[usize],
    mapped: &[Mapped],
) -> Option<RunSource> {
    let table = shape.driving.as_deref()?;
    let best = catalogue
        .sources
        .iter()
        .enumerate()
        .filter(|(_, s)| s.table.as_deref() == Some(table))
        .map(|(index, source)| {
            let proven = columns
                .iter()
                .filter(|&&i| {
                    mapped[i].matches.iter().any(|(f, c)| {
                        c.label == CandidateLabel::Proven && catalogue.fields[*f].source == index
                    })
                })
                .count();
            let fits = source.unread.is_empty();
            let extra = columns
                .iter()
                .map(|&i| {
                    let filters = canon::clause_sets(
                        matching::row_filters(&mapped[i].definition)
                            .iter()
                            .map(|p| p.predicate.as_str()),
                        types,
                    );
                    source
                        .filters
                        .iter()
                        .filter(|f| !canon::implied(&filters, f))
                        .count()
                })
                .max()
                .unwrap_or(0);
            (
                (extra == 0, fits, proven, usize::MAX - source.filters.len()),
                index,
            )
        })
        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    Some(match best {
        Some((_, index)) => {
            let source = &catalogue.sources[index];
            RunSource {
                index: Some(index),
                name: source.name.clone(),
                file: source.file.clone(),
                declaration: None,
            }
        }
        None => {
            let base = table.rsplit('.').next().unwrap_or(table);
            let used = catalogue.sources.iter().any(|s| s.name == base);
            let name = if used {
                format!("{base}_table")
            } else {
                base.to_string()
            };
            RunSource {
                index: None,
                file: format!("{name}.malloy"),
                declaration: Some(format!(
                    "source: {} is bigquery.table('{table}') extend {{}}\n\n",
                    canon::quote(&name)
                )),
                name,
            }
        }
    })
}

// ------------------------------------------------------------------ suggestions

/// The Malloy expression of what the report column computes, or why it cannot be written.
fn suggest(
    types: &Types,
    shape: &BranchShape,
    field: &dyn Fn(&str) -> Option<String>,
    definition: &MetricDefinition,
    role: ColumnRole,
) -> Result<String, String> {
    if let Some(u) = definition.unresolved.first() {
        return Err(format!("the {} could not be read ({})", u.part, u.reason));
    }
    if role == ColumnRole::Measure {
        return aggregate_malloy(types, shape, field, definition);
    }
    let measure = definition
        .measure
        .as_ref()
        .ok_or("the value could not be read")?;
    if definition.scale != Default::default() || definition.null_handling.result_default.is_some() {
        return Err("a scaled or defaulted row value is not written".into());
    }
    canon::to_malloy(&canon::canonical(&measure.expression, types), field, types).ok_or_else(|| {
        format!(
            "`{}` has no Malloy form here",
            readable(&measure.expression)
        )
    })
}

fn aggregate_malloy(
    types: &Types,
    shape: &BranchShape,
    field: &dyn Fn(&str) -> Option<String>,
    definition: &MetricDefinition,
) -> Result<String, String> {
    let core = match &definition.ratio {
        Some(ratio) => {
            let numerator = aggregate_malloy(types, shape, field, &ratio.numerator)?;
            let denominator = aggregate_malloy(types, shape, field, &ratio.denominator)?;
            format!("{numerator} / {denominator}")
        }
        None => single_malloy(types, shape, field, definition)?,
    };
    scaled(core, definition)
}

fn single_malloy(
    types: &Types,
    shape: &BranchShape,
    field: &dyn Fn(&str) -> Option<String>,
    definition: &MetricDefinition,
) -> Result<String, String> {
    let (Some(aggregate), Some(measure)) = (&definition.aggregate, &definition.measure) else {
        return Err("the aggregate could not be read".into());
    };
    let expression = canon::canonical(&measure.expression, types);
    let rows = expression == "*";
    let repeats_matter = !aggregate.distinct
        && matches!(
            aggregate.function,
            AggregateFunction::Sum | AggregateFunction::Count | AggregateFunction::Avg
        );
    if repeats_matter
        && canon::columns_of(&expression)
            .iter()
            .any(|(t, _)| Some(t.as_str()) != shape.driving.as_deref())
    {
        return Err(
            "it aggregates a joined table's column, which Malloy counts once per joined row".into(),
        );
    }
    let value = if rows {
        String::new()
    } else {
        canon::to_malloy(&expression, field, types)
            .ok_or_else(|| format!("`{}` has no Malloy form here", readable(&expression)))?
    };
    let simple = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_.`".contains(c));
    let call = |name: &str| {
        if simple {
            format!("{value}.{name}()")
        } else {
            format!("{name}({value})")
        }
    };
    let mut conditions = Vec::new();
    let mut out = match (&aggregate.function, aggregate.distinct, rows) {
        (AggregateFunction::Count, false, true) => "count()".to_string(),
        (AggregateFunction::Count, true, false) => format!("count(distinct {value})"),
        (AggregateFunction::Count, false, false) => {
            conditions.push(format!("{value} is not null"));
            "count()".to_string()
        }
        (AggregateFunction::Sum, false, false) => call("sum"),
        (AggregateFunction::Avg, false, false) => call("avg"),
        (AggregateFunction::Min, _, false) => call("min"),
        (AggregateFunction::Max, _, false) => call("max"),
        (f, distinct, _) => {
            return Err(format!(
                "Malloy has no {}{} of this form",
                matching::function_name(f),
                if distinct { " DISTINCT" } else { "" }
            ))
        }
    };
    let sum = aggregate.function == AggregateFunction::Sum;
    let nulls = &definition.null_handling;
    if (nulls.result_default.is_some() && !(sum && nulls.result_default.as_deref() == Some("0")))
        || (nulls.measure_default.is_some()
            && !(sum && nulls.measure_default.as_deref() == Some("0")))
    {
        return Err("a COALESCE default has no Malloy form here".into());
    }
    if let Some(c) = &definition.conditional {
        let condition = canon::to_malloy(&canon::canonical(&c.predicate, types), field, types)
            .ok_or_else(|| {
                format!(
                    "the condition `{}` has no Malloy form here",
                    readable(&c.predicate)
                )
            })?;
        conditions.push(condition);
    }
    if !conditions.is_empty() {
        out.push_str(&format!(" {{ where: {} }}", conditions.join(" and ")));
    }
    Ok(out)
}

fn scaled(core: String, definition: &MetricDefinition) -> Result<String, String> {
    let scale = &definition.scale;
    let mut out = core;
    if scale.multiplier != "1" {
        out = match scale.multiplier.split_once('/') {
            Some(("1", d)) => format!("({out}) / {d}"),
            Some((n, d)) => format!("({out}) * {n} / {d}"),
            None => format!("({out}) * {}", scale.multiplier),
        };
    }
    if scale.offset != "0" {
        out = format!("{out} + {}", scale.offset);
    }
    if let Some(r) = &scale.rounding {
        if r.function != RoundingFunction::Round {
            return Err("only ROUND is written".into());
        }
        out = format!("round({out}, {})", r.digits);
    }
    Ok(out)
}

// ------------------------------------------------------------------ checks

/// The SQL of an aggregate over the base table, with the field's source filters when given.
fn sql_of(definition: &MetricDefinition, table: Option<&str>, more: &[String]) -> Option<String> {
    if let Some(r) = &definition.ratio {
        let ratio = format!(
            "SAFE_DIVIDE({}, {})",
            sql_of(&r.numerator, table, more)?,
            sql_of(&r.denominator, table, more)?
        );
        return scaled(ratio, definition).ok();
    }
    let measure = definition.measure.as_ref()?;
    let aggregate = definition.aggregate.as_ref()?;
    let value = canon::to_sql(&measure.expression, table);
    let mut conditions: Vec<String> = definition
        .conditional
        .iter()
        .map(|c| canon::to_sql(&c.predicate, table))
        .collect();
    conditions.extend(more.iter().map(|c| canon::to_sql(c, table)));
    let condition = conditions.join(" AND ");
    let name = matching::function_name(&aggregate.function);
    let distinct = if aggregate.distinct { "DISTINCT " } else { "" };
    let value = match (value.as_str(), condition.is_empty()) {
        ("*", true) => format!("{name}(*)"),
        ("*", false) => format!("COUNTIF({condition})"),
        (_, true) => format!("{name}({distinct}{value})"),
        (_, false) => format!("{name}({distinct}IF({condition}, {value}, NULL))"),
    };
    scaled(value, definition).ok()
}

fn comparison_query(
    definition: &MetricDefinition,
    field: Option<String>,
    table: Option<&str>,
) -> Option<String> {
    let table = table?;
    let report = sql_of(definition, Some(table), &[])?;
    let keys: Vec<String> = match &definition.grain {
        MetricGrain::Keys(keys) => keys.iter().map(|k| canon::to_sql(k, Some(table))).collect(),
        _ => Vec::new(),
    };
    let mut select = keys.clone();
    select.push(format!("{report} AS report_value"));
    if let Some(field) = field {
        select.push(format!("{field} AS field_value"));
    }
    let mut out = format!("SELECT {} FROM `{table}`", select.join(", "));
    let filters: Vec<String> = definition
        .row_scope
        .iter()
        .chain(definition.time_window.iter())
        .map(|p| format!("({})", canon::to_sql(&p.predicate, Some(table))))
        .collect();
    if !filters.is_empty() {
        out.push_str(&format!(" WHERE {}", filters.join(" AND ")));
    }
    if !keys.is_empty() {
        out.push_str(&format!(" GROUP BY {}", keys.join(", ")));
    }
    Some(out)
}

/// The concrete thing to run or supply that settles a column that is not proven.
fn check_of(
    catalogue: &Catalogue,
    shape: &BranchShape,
    mapped: &Mapped,
    suggestion: &Result<String, String>,
) -> String {
    let definition = &mapped.definition;
    let table = shape.driving.as_deref();
    if mapped.map.role == ColumnRole::Constant && suggestion.is_ok() {
        return "nothing to add to the model: the draft writes the constant itself".to_string();
    }
    if let Some(u) = definition.unresolved.first() {
        let place = definition
            .location
            .as_ref()
            .map(|l| format!(" ({}:{})", l.file, l.line))
            .unwrap_or_default();
        return format!(
            "the report's {} was not read ({}): give the missing tables' columns with a schema (--schema), or read the SQL of `{}`{place}",
            u.part, u.reason, mapped.map.column
        );
    }
    if let Some((index, candidate)) = mapped
        .matches
        .first()
        .filter(|(_, c)| c.label == CandidateLabel::Likely)
    {
        let field = &catalogue.fields[*index];
        let source = &catalogue.sources[field.source];
        if field.kind == FieldKind::Measure {
            if let Some(measure) = &field.definition {
                let filters: Vec<String> = source.filters.iter().map(canon::clause_text).collect();
                let sql = sql_of(measure, table, &filters);
                if let (true, Some(query)) = (
                    candidate.evidence.same_table,
                    comparison_query(definition, sql, table),
                ) {
                    let mut out = format!(
                        "run and compare report_value with field_value (`{}`): {query}",
                        candidate.field
                    );
                    if let (Some(key), Some(table)) = (&source.primary_key, &source.table) {
                        if candidate
                            .differences
                            .iter()
                            .any(|d| d.contains("primary_key"))
                        {
                            out.push_str(&format!(
                                "; and check `{key}` is unique: SELECT {key}, COUNT(*) FROM `{table}` GROUP BY {key} HAVING COUNT(*) > 1"
                            ));
                        }
                    }
                    return out;
                }
            }
        }
        if candidate
            .differences
            .iter()
            .any(|d| d == matching::JOINED_SIDE)
        {
            if let (Some(measure), Some(table)) = (&field.definition, &source.table) {
                if let Some(sql) = sql_of(measure, Some(table), &[]) {
                    return format!(
                        "read the WHERE of the joined side in the report's SQL, then compare the report's column with `{}` on the same group keys: SELECT {sql} AS field_value FROM `{table}`",
                        candidate.field
                    );
                }
            }
        }
        return format!(
            "compare the column with `{}` over the same rows: {}",
            candidate.field,
            candidate.differences.join("; ")
        );
    }
    match suggestion {
        Ok(_) => match comparison_query(definition, None, table) {
            Some(query) => format!(
                "add the suggested definition, run the draft and compare it with: {query}"
            ),
            None => {
                "add the suggested definition, run the draft and compare it with the report's column"
                    .into()
            }
        },
        Err(reason) => format!(
            "{reason}: compare the column by hand with the report's SQL ({})",
            mapped.map.formula.text
        ),
    }
}
