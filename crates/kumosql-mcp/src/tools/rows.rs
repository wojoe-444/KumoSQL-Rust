//! `rows_filtered`: where are rows dropped on the way to this column?
//!
//! The question behind "why don't my example rows show up?". It lists, in path order (the table
//! first, then each model upstream), the conditions that can remove rows on the way: every `WHERE`,
//! `QUALIFY` and `HAVING`, the `ON` of every inner join and the `EXISTS` / `IN (subquery)`
//! conditions, each with its model, clause, kind and whether it reads the column itself or a column
//! joined to it. The conditions of joined tables are followed too. Conditions come from the lineage
//! records the other tools use.
//!
//! With a `predicate` such as `status = 'cancelled'` each condition gets a `result`: `can_remove`
//! when the predicate prover **proved** that no row satisfying the predicate passes the condition,
//! `may_remove` when it cannot be told (another table, another column, an aggregate, or the proof
//! did not decide; `why` says which), and conditions the predicate provably passes are only counted
//! (`keeps`). A condition is compared with the predicate only when its columns can be followed
//! exactly to the table's column; anything else is an opaque value, which can make an answer less
//! certain and never more.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{
    ColumnFilter, ColumnRef, FilterEffect, FilterKind, LineageStatus, Transform,
};
use kumosql_prover::logic::{disjoint, implies, Decision, PredicateFacts};
use kumosql_sql::ast::{Expr, Ident, Query, Select, SetExpr, TableFactor, UnaryOperator};

use crate::answer::{clip, group_unknown, plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::reasons::tail;
use crate::registry::{string, Args, Tool};
use crate::tools::{PAGE, TABLE_ARG};

const MAX_TRACES: usize = 300;
const MAX_PROOFS: usize = 40;
const CLAUSE_CLIP: usize = 120;
const NONDETERMINISTIC: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
    "CURRENT_DATETIME",
    "CURRENT_TIME",
    "RAND",
    "GENERATE_UUID",
    "SESSION_USER",
    "NOW",
];

pub fn tool() -> Tool {
    Tool {
        name: "rows_filtered",
        title: "Where are rows dropped",
        description: "Why don't my example rows show up? Lists, from the table upstream towards the sources, the conditions that can remove rows \
on the way to a table or column: WHERE, QUALIFY, HAVING, inner joins and EXISTS / IN (subquery), each with its model, clause, kind and whether \
it is on the column itself or on a column joined to it. Omit both column and predicate for a table-level summary across its output columns. With a predicate (status = 'cancelled') it says which conditions can_remove the \
rows that satisfy it (proven), which may_remove them (cannot tell) and which could not be checked, with the reason. Reads only the loaded project.",
        properties: vec![
            ("table", string(TABLE_ARG)),
            ("column", string("An output column of the table whose rows are wanted (a STRUCT field may follow a dot).")),
            ("predicate", string("One simple condition on the table's columns for the rows you expect, such as status = 'cancelled' or region_code = 3.")),
        ],
        required: &["table"],
        open_world: false,
        run,
        assets: None,
    }
}

struct Entry {
    model: String,
    found: ColumnFilter,
    seq: usize,
    on: &'static str,
    kind: &'static str,
    node: Option<Expr>,
    parse_error: String,
    result: &'static str,
    why: String,
    inactive: bool,
}

impl Entry {
    fn row(&self, with_result: bool) -> J {
        let mut item = crate::obj! {
            "model" => tail(&self.model, 2),
            "kind" => self.kind,
            "clause" => clip(&self.found.condition, CLAUSE_CLIP),
            "on" => self.on,
        };
        if self.found.scope != "main" {
            item.insert("in", clip(&self.found.scope, 40));
        }
        if self.found.incremental_only {
            item.insert("incremental_only", true);
        }
        if self.inactive {
            item.insert("inactive_model", true);
        }
        if with_result {
            item.insert("result", self.result);
            if !self.why.is_empty() {
                item.insert("why", self.why.as_str());
            }
        }
        item
    }
}

fn nondeterministic(expr: &Expr) -> bool {
    kumosql_sql::expr_any(expr, true, |e| {
        matches!(
            e,
            Expr::Function(f)
                if NONDETERMINISTIC.contains(&f.name.base_name().to_uppercase().as_str())
        )
    })
}

fn has(expr: &Expr, test: &dyn Fn(&Expr) -> bool) -> bool {
    kumosql_sql::expr_any(expr, false, test)
}

fn is_subquery(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } | Expr::ArraySubquery(_)
    )
}

fn is_aggregate_or_window(e: &Expr) -> bool {
    match e {
        Expr::Function(f) => {
            f.over.is_some()
                || matches!(
                    f.name.base_name().to_uppercase().as_str(),
                    "SUM"
                        | "COUNT"
                        | "AVG"
                        | "MIN"
                        | "MAX"
                        | "ANY_VALUE"
                        | "ARRAY_AGG"
                        | "STRING_AGG"
                        | "COUNTIF"
                        | "LOGICAL_AND"
                        | "LOGICAL_OR"
                )
        }
        _ => false,
    }
}

fn column_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        _ => None,
    }
}

/// The predicate with each column renamed to its lower-case table column, and its columns.
fn parse_predicate(
    p: &Project,
    key: &str,
    text: &str,
) -> Result<(Expr, BTreeMap<String, ColumnRef>), ToolError> {
    let mut node = kumosql_sql::parse_expr(text).map_err(|_| {
        ToolError::new("the predicate is not valid SQL")
            .with_next("Write one condition on the table's columns, such as status = 'cancelled' or region_code = 3.")
    })?;
    if has(&node, &is_subquery) || has(&node, &is_aggregate_or_window) {
        return Err(ToolError::new("the predicate must be one simple condition")
            .with_next("Use comparisons, IN, BETWEEN, IS NULL, AND, OR and NOT on columns and literals; no subquery, aggregate or window."));
    }
    if nondeterministic(&node) {
        return Err(ToolError::new("the predicate depends on the time it runs")
            .with_next("Write the date or value out, such as region_code = 3."));
    }
    let short = crate::reasons::bare(key).to_lowercase();
    let mut written: Vec<String> = Vec::new();
    kumosql_sql::ast::walk_expr_mut(&mut node, false, &mut |e| {
        if let Some(parts) = column_parts(e) {
            let text = if parts.len() >= 2
                && (parts[0].to_lowercase() == short
                    || parts[..parts.len() - 1].join(".").eq_ignore_ascii_case(key))
            {
                parts[parts.len() - 1].clone()
            } else {
                parts.join(".")
            };
            written.push(text);
        }
    });
    if written.is_empty() {
        return Err(ToolError::new("the predicate names no column")
            .with_next("Name a column of the table, such as status = 'cancelled'."));
    }
    let mut variables: BTreeMap<String, ColumnRef> = BTreeMap::new();
    let mut names: Vec<String> = Vec::new();
    for w in &written {
        let (name, path) = p.need_column(key, w)?;
        if !path.is_empty() {
            return Err(
                ToolError::new("the predicate cannot name a field inside a STRUCT column")
                    .with_next(format!(
                        "Ask with column={w} for the conditions that reach it."
                    )),
            );
        }
        variables.insert(name.to_lowercase(), ColumnRef::new(key, name.as_str()));
        names.push(name.to_lowercase());
    }
    let mut i = 0;
    kumosql_sql::ast::walk_expr_mut(&mut node, false, &mut |e| {
        if column_parts(e).is_some() {
            *e = Expr::Identifier(Ident::new(names[i].clone()));
            i += 1;
        }
    });
    Ok((node, variables))
}

/// `start` and every column it is an unchanged copy of, back to the sources.
fn same_value(p: &Project, start: &ColumnRef) -> BTreeSet<ColumnRef> {
    let records = p.records();
    let mut found = BTreeSet::from([start.clone()]);
    let mut stack = vec![start.clone()];
    while let Some(item) = stack.pop() {
        let Some(record) = records.get(&item) else {
            continue;
        };
        if record.status != LineageStatus::Traced
            || !matches!(record.transform, Transform::Passthrough | Transform::Rename)
            || record.sources.len() != 1
        {
            continue;
        }
        if let Some(source) = record.sources.iter().next() {
            if found.insert(source.root()) {
                stack.push(source.root());
            }
        }
    }
    found
}

struct Compare<'a> {
    p: &'a Project,
    predicate: Expr,
    same: BTreeMap<ColumnRef, String>,
    proofs: usize,
    skipped: usize,
}

fn select_of<'q>(query: &'q Query, scope: &str) -> Option<&'q Select> {
    let body = |q: &'q Query| match &q.body {
        SetExpr::Select(s) => Some(&**s),
        _ => None,
    };
    if scope == "main" {
        return body(query);
    }
    query
        .with
        .as_ref()?
        .ctes
        .iter()
        .find(|c| c.name.value == scope)
        .and_then(|c| body(&c.query))
}

impl Compare<'_> {
    fn cte_names(query: &Query) -> BTreeSet<String> {
        query
            .with
            .as_ref()
            .map(|w| w.ctes.iter().map(|c| c.name.value.to_lowercase()).collect())
            .unwrap_or_default()
    }

    /// How many times the model's query reads `table` (a self join reads it twice).
    fn reads(&self, query: &Query, table: &str) -> usize {
        let ctes = Self::cte_names(query);
        let mut n = 0;
        query.walk_selects(|s| {
            for twj in &s.from {
                for factor in
                    std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation))
                {
                    if let TableFactor::Table { name, .. } = factor {
                        if !(name.0.len() == 1 && ctes.contains(&name.base_name().to_lowercase()))
                            && self.p.pipeline.resolve(&name.dotted()).as_deref() == Some(table)
                        {
                            n += 1;
                        }
                    }
                }
            }
        });
        n
    }

    /// The table column a condition's column names: only through a plain table of the clause's
    /// own `SELECT` that the query reads once.
    fn origin(&self, entry: &Entry, parts: &[String]) -> Option<ColumnRef> {
        if !entry.found.columns_complete {
            return None;
        }
        let query = self.p.pipeline.model_query(&entry.model)?;
        let select = select_of(query, &entry.found.scope)?;
        let ctes = Self::cte_names(query);
        let sources: Vec<&TableFactor> = select
            .from
            .iter()
            .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)))
            .collect();
        let (qualifier, column) = match parts {
            [column] => (None, column.clone()),
            [.., q, column] => (Some(q.to_lowercase()), column.clone()),
            _ => return None,
        };
        let candidates: Vec<&&TableFactor> = sources
            .iter()
            .filter(|f| match (&qualifier, f) {
                (None, _) => true,
                (Some(q), TableFactor::Table { name, alias, .. }) => {
                    alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_else(|| name.base_name().to_lowercase())
                        == *q
                }
                (Some(q), TableFactor::Derived { alias, .. }) => {
                    alias.as_ref().is_some_and(|a| a.value.to_lowercase() == *q)
                }
                _ => false,
            })
            .collect();
        if candidates.len() != 1 {
            return None;
        }
        let TableFactor::Table { name, .. } = candidates[0] else {
            return None;
        };
        if name.0.len() == 1 && ctes.contains(&name.base_name().to_lowercase()) {
            return None;
        }
        let table = self.p.pipeline.resolve(&name.dotted())?;
        if self.reads(query, &table) != 1 {
            return None;
        }
        entry
            .found
            .columns
            .iter()
            .find(|r| {
                r.table == table && r.column.eq_ignore_ascii_case(&column) && r.path.is_empty()
            })
            .cloned()
    }

    fn translate(&self, entry: &Entry) -> (Expr, BTreeSet<String>) {
        let mut node = entry.node.clone().unwrap_or(Expr::Default);
        let mut refs: Vec<(Vec<String>, Option<ColumnRef>)> = Vec::new();
        let _ = kumosql_sql::walk_expr_cf(&node, false, &mut |e| {
            if let Some(parts) = column_parts(e) {
                let lower: Vec<String> = parts.iter().map(|s| s.to_lowercase()).collect();
                if !refs.iter().any(|(p, _)| *p == lower) {
                    refs.push((lower, self.origin(entry, &parts)));
                }
            }
            std::ops::ControlFlow::<()>::Continue(())
        });
        // two names that end at the same table column are two row sets (a self join): neither is read as that column
        let taken: Vec<ColumnRef> = refs.iter().filter_map(|(_, r)| r.clone()).collect();
        let mut mapped = BTreeSet::new();
        let mut opaque: Vec<Vec<String>> = Vec::new();
        kumosql_sql::ast::walk_expr_mut(&mut node, false, &mut |e| {
            let Some(parts) = column_parts(e) else { return };
            let lower: Vec<String> = parts.iter().map(|s| s.to_lowercase()).collect();
            let found = refs
                .iter()
                .find(|(p, _)| *p == lower)
                .and_then(|(_, r)| r.clone());
            let found = found.filter(|r| taken.iter().filter(|t| *t == r).count() == 1);
            let var = found.and_then(|r| self.same.get(&r).cloned());
            let name = match var {
                Some(v) => {
                    mapped.insert(v.clone());
                    v
                }
                None => {
                    let index = match opaque.iter().position(|o| *o == lower) {
                        Some(i) => i,
                        None => {
                            opaque.push(lower);
                            opaque.len() - 1
                        }
                    };
                    format!("zz_other_{index}")
                }
            };
            *e = Expr::Identifier(Ident::new(name));
        });
        (node, mapped)
    }

    fn decide(&mut self, entry: &Entry) -> (&'static str, String) {
        if entry.found.incremental_only {
            return ("may_remove", "applies on incremental runs only".into());
        }
        let Some(node) = &entry.node else {
            if entry.found.condition.starts_with("USING (") {
                return ("may_remove", "a join on a key of another table".into());
            }
            return (
                "unknown",
                if entry.parse_error.is_empty() {
                    "unparsed".into()
                } else {
                    entry.parse_error.clone()
                },
            );
        };
        if nondeterministic(node) {
            return ("unknown", "non_deterministic_filter".into());
        }
        if matches!(entry.kind, "semi_join" | "anti_join") {
            return ("may_remove", "depends on the rows of another table".into());
        }
        if has(node, &is_aggregate_or_window) {
            return (
                "may_remove",
                "depends on the other rows of its group".into(),
            );
        }
        let (condition, mapped) = self.translate(entry);
        if mapped.is_empty() {
            return ("may_remove", "reads other columns".into());
        }
        if self.proofs >= MAX_PROOFS {
            self.skipped += 1;
            return ("may_remove", "not compared (limit reached)".into());
        }
        self.proofs += 1;
        let facts = PredicateFacts::default();
        match disjoint(&self.predicate, &condition, &facts) {
            Decision::Holds => return ("can_remove", String::new()),
            Decision::Unknown(_) | Decision::Fails(_) => {}
        }
        match implies(&self.predicate, &condition, &facts) {
            Decision::Holds => ("keeps", String::new()),
            _ => ("may_remove", "not provable either way".into()),
        }
    }
}

struct Gathered {
    filters: Vec<(String, ColumnFilter)>,
    primary: BTreeSet<ColumnRef>,
    unknown_models: BTreeSet<String>,
    unknown_steps: BTreeMap<ColumnRef, String>,
    sources: BTreeSet<ColumnRef>,
    limit_hit: bool,
}

fn gather(p: &Project, refs: &[ColumnRef]) -> Gathered {
    let mut g = Gathered {
        filters: Vec::new(),
        primary: refs.iter().cloned().collect(),
        unknown_models: BTreeSet::new(),
        unknown_steps: BTreeMap::new(),
        sources: BTreeSet::new(),
        limit_hit: false,
    };
    let mut covered: BTreeSet<ColumnRef> = refs.iter().cloned().collect();
    let mut queue: Vec<ColumnRef> = refs.to_vec();
    let mut index = 0;
    while index < queue.len() {
        let item = queue[index].clone();
        index += 1;
        let trace = p.pipeline.trace_column(&item);
        covered.extend(trace.upstream.iter().cloned());
        if index <= refs.len() {
            g.primary.extend(trace.upstream.iter().cloned());
            g.sources.extend(trace.sources.iter().cloned());
        }
        g.unknown_models
            .extend(trace.filters_unknown.iter().cloned());
        for (c, reason) in &trace.unknown {
            g.unknown_steps.insert(c.clone(), reason.clone());
        }
        for (model, f) in &trace.filters {
            if !g.filters.iter().any(|(m, x)| {
                m == model
                    && x.kind == f.kind
                    && x.scope == f.scope
                    && x.condition == f.condition
                    && x.effect == f.effect
            }) {
                g.filters.push((model.clone(), f.clone()));
            }
            if f.effect != FilterEffect::LimitsRows {
                continue;
            }
            for column in &f.columns {
                if !covered.contains(column) && !queue.contains(column) {
                    if queue.len() >= MAX_TRACES {
                        g.limit_hit = true;
                    } else {
                        queue.push(column.clone());
                    }
                }
            }
        }
    }
    g
}

fn kind_of(found: &ColumnFilter, node: Option<&Expr>) -> &'static str {
    let negated_sub = |e: &Expr| -> Option<bool> {
        match kumosql_sql::walk_expr_cf(e, false, &mut |x| match x {
            Expr::InSubquery { negated, .. } => std::ops::ControlFlow::Break(*negated),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } if matches!(expr.unnested(), Expr::Exists(_)) => std::ops::ControlFlow::Break(true),
            Expr::Exists(_) => std::ops::ControlFlow::Break(false),
            _ => std::ops::ControlFlow::Continue(()),
        }) {
            std::ops::ControlFlow::Break(negated) => Some(negated),
            std::ops::ControlFlow::Continue(()) => None,
        }
    };
    match found.kind {
        FilterKind::Exists | FilterKind::InSubquery => match node.and_then(negated_sub) {
            Some(true) => "anti_join",
            _ => "semi_join",
        },
        FilterKind::Where | FilterKind::Join => match node.and_then(negated_sub) {
            Some(true) => "anti_join",
            Some(false) => "semi_join",
            None if found.kind == FilterKind::Join => "inner_join",
            None => "where",
        },
        FilterKind::Having => "having",
        FilterKind::Qualify => "qualify",
    }
}

fn entries(p: &Project, g: &Gathered) -> (Vec<Entry>, Vec<(&'static str, usize)>) {
    let order = p.order();
    let mut out = Vec::new();
    let mut skipped = [
        ("outer_join_on", 0usize),
        ("scalar_subquery", 0),
        ("except", 0),
    ];
    for (seq, (model, f)) in g.filters.iter().enumerate() {
        match f.effect {
            FilterEffect::MatchesOnly => {
                skipped[0].1 += 1;
                continue;
            }
            FilterEffect::FeedsValue => {
                skipped[1].1 += 1;
                continue;
            }
            FilterEffect::ExcludesRows => {
                skipped[2].1 += 1;
                continue;
            }
            FilterEffect::LimitsRows => {}
        }
        let (node, parse_error) = match kumosql_sql::parse_expr(&f.condition) {
            Ok(n) => (Some(n), String::new()),
            Err(_) if f.condition.contains("${") => (
                None,
                "a Dataform expression or syntax the condition reader does not take".into(),
            ),
            Err(_) => (None, "the condition could not be read".into()),
        };
        let on = if f
            .columns
            .iter()
            .any(|c| g.primary.contains(c) || g.primary.contains(&c.root()))
        {
            "column"
        } else if f.columns.is_empty() && f.columns_complete {
            "constant"
        } else if f.columns.is_empty() {
            "unknown"
        } else {
            "joined"
        };
        out.push(Entry {
            model: model.clone(),
            kind: kind_of(f, node.as_ref()),
            found: f.clone(),
            seq,
            on,
            node,
            parse_error,
            result: "",
            why: String::new(),
            inactive: p.pipeline.models.get(model).is_some_and(|m| m.disabled),
        });
    }
    out.sort_by(|a, b| {
        order
            .get(&b.model)
            .unwrap_or(&0)
            .cmp(order.get(&a.model).unwrap_or(&0))
            .then_with(|| a.seq.cmp(&b.seq))
    });
    (out, skipped.into_iter().filter(|(_, n)| *n > 0).collect())
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let key = p.need_table(args.str("table").unwrap_or_default())?;
    let (column, text) = (args.str("column"), args.str("predicate"));
    if !p.is_model(&key) {
        let mut answer = Answer::new(format!(
            "{} is a source: the project does not build it, so no condition of the project sits upstream of it.",
            tail(&key, 2)
        ));
        answer.field("table", key.as_str());
        let why = if p.load_saved_profiles_and_equivalences {
            "the project does not define it; profile_table shows the values it holds"
        } else {
            "the project does not define it; its data values are not visible offline"
        };
        answer.unknown("which rows the source holds", why);
        answer.next(format!("impact table={key} lists the models that read it, then ask rows_filtered of one of them."));
        return Ok(answer);
    }
    let mut refs: Vec<ColumnRef> = Vec::new();
    if let Some(c) = column {
        let (name, path) = p.need_column(&key, c)?;
        refs.push(if path.is_empty() {
            ColumnRef::new(key.as_str(), name.as_str())
        } else {
            ColumnRef::with_path(key.as_str(), name.as_str(), path)
        });
    } else if text.is_none() {
        for name in p.pipeline.output_columns(&key) {
            refs.push(ColumnRef::new(key.as_str(), name));
        }
    }
    let mut compare = None;
    if let Some(t) = text {
        let (predicate, variables) = parse_predicate(p, &key, t)?;
        let mut same = BTreeMap::new();
        for (var, r) in &variables {
            for copy in same_value(p, r) {
                same.entry(copy).or_insert_with(|| var.clone());
            }
            if !refs.contains(r) {
                refs.push(r.clone());
            }
        }
        compare = Some(Compare {
            p,
            predicate,
            same,
            proofs: 0,
            skipped: 0,
        });
    }
    let label = match column {
        Some(_) => format!("{}.{}", tail(&key, 2), refs[0].dotted()),
        None => tail(&key, 2),
    };
    let gathered = gather(p, &refs);
    let (mut list, skipped) = entries(p, &gathered);
    if let Some(cmp) = compare.as_mut() {
        for entry in list.iter_mut() {
            let (result, why) = cmp.decide(entry);
            entry.result = result;
            entry.why = why;
        }
    }
    Ok(answer(
        p,
        &key,
        &label,
        column.is_some(),
        text,
        &refs,
        &gathered,
        &list,
        &skipped,
        compare.as_ref(),
        args.offset(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn answer(
    p: &Project,
    key: &str,
    label: &str,
    has_column: bool,
    text: Option<&str>,
    refs: &[ColumnRef],
    g: &Gathered,
    entries: &[Entry],
    skipped: &[(&'static str, usize)],
    compare: Option<&Compare>,
    offset: usize,
) -> Answer {
    let models: BTreeSet<&String> = entries.iter().map(|e| &e.model).collect();
    let on_column = entries.iter().filter(|e| e.on == "column").count();
    let joined = entries.iter().filter(|e| e.on == "joined").count();
    let tally = |name: &str| entries.iter().filter(|e| e.result == name).count();
    let mut shown: Vec<&Entry> = entries.iter().collect();
    if compare.is_some() {
        let rank = |r: &str| match r {
            "can_remove" => 0,
            "may_remove" => 1,
            "unknown" => 2,
            _ => 3,
        };
        shown = entries
            .iter()
            .filter(|e| matches!(e.result, "can_remove" | "may_remove"))
            .collect();
        shown.sort_by_key(|e| rank(e.result));
    }
    let n = entries.len();
    let model_text = format!("{} model{}", models.len(), plural(models.len()));
    let mut summary = match text {
        None if n == 0 => format!("{label}: no condition that removes rows was found upstream (in the models that could be analysed)."),
        None if has_column => format!(
            "{label}: {n} condition{} in {model_text} can remove rows ({on_column} on the column itself, {joined} on a joined column).",
            plural(n)
        ),
        None => format!(
            "{label}: {n} condition{} in {model_text} can remove rows ({on_column} on its output columns, {joined} on joined columns).",
            plural(n)
        ),
        Some(t) => format!(
            "For rows with {}: {} condition{} remove them, {} may, {} keep them, {} could not be checked ({n} in {model_text}).",
            clip(t, 60),
            tally("can_remove"),
            plural(tally("can_remove")),
            tally("may_remove"),
            tally("keeps"),
            tally("unknown")
        ),
    };
    let first_removed = entries.iter().find(|e| e.result == "can_remove");
    if let Some(first) = first_removed {
        summary.push_str(&format!(" First removed at {}.", tail(&first.model, 2)));
    }
    let mut answer = Answer::new(summary);
    answer.field("table", key);
    if compare.is_some() {
        answer.field(
            "first_removed_at",
            match first_removed {
                Some(e) => format!(
                    "{} ({}{})",
                    tail(&e.model, 2),
                    e.kind.replace('_', " "),
                    if e.inactive {
                        ", in an inactive model"
                    } else {
                        ""
                    }
                ),
                None => "none proven".into(),
            },
        );
    }
    answer.count("conditions", n);
    answer.count("models", models.len());
    answer.count("on_column", on_column);
    if compare.is_some() {
        for name in ["can_remove", "may_remove", "keeps", "unknown"] {
            answer.count(name, tally(name));
        }
    } else {
        answer.count("joined", joined);
    }
    if !skipped.is_empty() {
        let mut not_listed = J::map();
        for (name, count) in skipped {
            not_listed.insert(name, *count);
        }
        answer.count("not_listed", not_listed);
    }
    let inactive_entries = entries.iter().filter(|e| e.inactive).count();
    if inactive_entries > 0 {
        answer.count("in_inactive_models", inactive_entries);
    }
    let rows: Vec<J> = shown.iter().map(|e| e.row(compare.is_some())).collect();
    answer.list("filters", Listing::page(&rows, offset, PAGE).primary());

    let pairs: Vec<(String, String)> = g
        .unknown_models
        .iter()
        .map(|m| (tail(m, 2), "conditions could not be worked out".to_string()))
        .collect();
    group_unknown(&mut answer, &pairs, "model whose row filters");
    let pairs: Vec<(String, String)> = g
        .unknown_steps
        .iter()
        .map(|(c, r)| (c.to_string(), r.split(':').next().unwrap_or(r).to_string()))
        .collect();
    group_unknown(&mut answer, &pairs, "column on the path");
    if let Some(cmp) = compare {
        let pairs: Vec<(String, String)> = entries
            .iter()
            .filter(|e| e.result == "unknown")
            .map(|e| {
                (
                    format!("{}: {}", tail(&e.model, 2), clip(&e.found.condition, 40)),
                    e.why.clone(),
                )
            })
            .collect();
        group_unknown(&mut answer, &pairs, "condition");
        if cmp.skipped > 0 {
            answer.unknown(
                format!("{} condition{} compared by reading only", cmp.skipped, plural(cmp.skipped)),
                format!("the prover compares at most {MAX_PROOFS} conditions per answer; they are listed as may_remove"),
            );
        }
    } else if entries.iter().any(|e| e.on == "unknown") {
        answer.unknown(
            "how some conditions relate to the column",
            "their columns could not be worked out, so on is unknown for them",
        );
    }
    let path_models: BTreeSet<String> = g
        .primary
        .iter()
        .map(|r| r.table.clone())
        .filter(|t| p.is_model(t))
        .collect();
    let inactive: Vec<&String> = path_models
        .iter()
        .filter(|m| p.pipeline.models[*m].disabled)
        .collect();
    let incremental = path_models
        .iter()
        .filter(|m| p.pipeline.models[*m].kind == kumosql_pipeline::ModelKind::Incremental)
        .count();
    if !inactive.is_empty() {
        let mut names: Vec<String> = inactive.iter().take(3).map(|m| tail(m, 2)).collect();
        if inactive.len() > 3 {
            names.push("...".into());
        }
        answer.unknown(
            format!("{} inactive model{} on the path: {}", inactive.len(), plural(inactive.len()), names.join(", ")),
            "disabled: true, so Dataform never runs them: their tables may be missing or stale, and their conditions may not describe the rows that exist",
        );
    }
    if incremental > 0 {
        answer.unknown(
            format!("{incremental} incremental model{} on the path", plural(incremental)),
            "they keep rows from earlier runs, so a condition changed since then does not describe the rows already stored; a condition marked incremental_only applies to incremental runs only",
        );
    }
    if g.limit_hit {
        answer.unknown(
            "conditions of joined tables",
            format!(
                "more than {MAX_TRACES} joined columns; the tables beyond that were not followed"
            ),
        );
    }
    if !g.sources.is_empty() {
        let count = g
            .sources
            .iter()
            .map(|s| &s.table)
            .collect::<BTreeSet<_>>()
            .len();
        let why = if p.load_saved_profiles_and_equivalences {
            "the project does not build them, so what they hold is not visible; profile_table shows their values"
        } else {
            "the project does not build them, so what they hold is not visible offline"
        };
        answer.unknown(
            format!("rows held by {count} source table{}", plural(count)),
            why,
        );
    }
    // next steps
    let column = has_column
        .then(|| refs.first().filter(|r| r.table == key).map(|r| r.dotted()))
        .flatten();
    if compare.is_none() && !entries.is_empty() {
        if let Some(c) = &column {
            answer.next(format!(
                "rows_filtered table={} column={c} predicate=\"<the rows you expect>\" says which of them remove those rows.",
                tail(key, 2)
            ));
        } else {
            answer.next(format!(
                "rows_filtered table={} predicate=\"<the rows you expect>\" says which of them remove those rows.",
                tail(key, 2)
            ));
        }
    }
    match shown.first() {
        Some(first) => {
            let path = p.file_of(&first.model);
            if compare.is_none() || first.result == "can_remove" {
                answer.next(match path {
                    Some(f) => format!(
                        "Open {f} for the {}: {}.",
                        first.kind.replace('_', " "),
                        clip(&first.found.condition, 60)
                    ),
                    None => format!(
                        "describe_table table={} shows its filters.",
                        tail(&first.model, 2)
                    ),
                });
            } else if let Some(f) = path {
                answer.next(format!(
                    "Open {f}: nothing was proven to remove those rows, so the first condition to check is {}.",
                    clip(&first.found.condition, 50)
                ));
            }
        }
        None if !entries.is_empty() => {
            answer.next(match p.file_of(&entries[0].model) {
                Some(f) => format!("Open {f} to read the {} condition{} the predicate could not be checked against.", entries.len(), plural(entries.len())),
                None => format!("describe_table table={} shows its filters.", tail(&entries[0].model, 2)),
            });
        }
        None => {}
    }
    if entries.is_empty() {
        let next = if p.load_saved_profiles_and_equivalences {
            "If rows are still missing, the cause is in the data: profile_table shows what a table holds."
        } else {
            "If rows are still missing, the cause may be in the source data (not visible offline)."
        };
        answer.next(next);
    }
    answer
}
