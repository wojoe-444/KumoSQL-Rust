//! Recommend materializations from model definitions and job history.
//!
//! Use [`advise_sql`] for named queries, [`advise_script`] for a SQL string, or
//! [`advise_sqlx`] and [`advise_sqlx_models`] for SQLX. Pass job records directly
//! as JSON values. No project, files or warehouse access are required.
//!
//! [`advise`] answers: which views should be stored as tables, which tables could be views again,
//! and what each change saves a day, using only what was measured plus a column-level estimate of
//! how each measured job would change.
//!
//! **Pricing a change.** BigQuery on-demand bills the bytes of the stored columns a query reads (a
//! view expands into the query that reads it). The advisor estimates, for every read template and
//! every refresh, the stored columns it reads under a set of stored models, following column lineage
//! through views, and prices them with table sizes. A measured job keeps its measured cost; a change
//! scales it by the estimated ratio, so the estimator only has to get ratios right. Every figure keeps
//! its basis (`measured` for the work as it ran, `estimate` after a change).
//!
//! **When results stay the same.** Storing a view changes when its rows are computed, so it is safe
//! only when no read can tell: `changes_results` when the view's rows can differ between runs (a clock, `RAND()`, ties, `LIMIT`);
//! `proven` for a deterministic query without stored inputs. Matching schedules and past
//! builds leave refresh order and intervening reads unverified. Such candidates remain
//! conditional and never count toward estimated savings.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use chrono::Duration;
use kumosql_pipeline::{ColumnRef, ModelKind, Pipeline, PipelineError, Target};
use kumosql_sql::ast::*;
use serde_json::{json, Map, Value};

use crate::cost_model::{error_summary, Pricing, MIN_BYTES_PER_TABLE};
use crate::costs::ObservedJob;
use crate::materialization::{select, Candidate, Evidence, Problem, Selection, Work};
use crate::sqltools::{parse_single, physical_reads, rows_vary, single_query};
use crate::workload::{runs_per_day, workload, Workload};
use kumosql_prover::admission::{Admission, AdmissionCode, AdmissionReason};

pub const STORED_KINDS: &[ModelKind] = &[ModelKind::Table, ModelKind::Incremental];

/// Logical bytes per value of fixed-width GoogleSQL types.
pub fn type_bytes(name: &str) -> Option<f64> {
    Some(match name {
        "INT64" | "INTEGER" | "INT" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => 8.0,
        "FLOAT64" | "FLOAT" | "DOUBLE" => 8.0,
        "NUMERIC" | "DECIMAL" => 16.0,
        "BIGNUMERIC" | "BIGDECIMAL" => 32.0,
        "BOOL" | "BOOLEAN" => 1.0,
        "DATE" | "DATETIME" | "TIME" | "TIMESTAMP" => 8.0,
        "INTERVAL" => 16.0,
        _ => return None,
    })
}

/// Bytes assumed per value of a column whose type and size are both unknown.
pub const UNKNOWN_WIDTH: f64 = 8.0;

/// Stored size of one table: rows, logical bytes and, when known, bytes per column.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableSize {
    pub rows: f64,
    pub bytes: Option<f64>,
    pub columns: BTreeMap<String, f64>,
    pub types: BTreeMap<String, String>,
}

impl TableSize {
    pub fn column_bytes(&self, column: &str, all_columns: &[String]) -> f64 {
        let name = column.to_lowercase();
        if let Some(bytes) = self.columns.get(&name) {
            return *bytes;
        }
        let names: Vec<String> = if all_columns.is_empty() {
            vec![name.clone()]
        } else {
            all_columns.iter().map(|c| c.to_lowercase()).collect()
        };
        let fixed: BTreeMap<&String, Option<f64>> = names
            .iter()
            .map(|c| {
                let ty = self
                    .types
                    .get(c)
                    .map(|t| t.to_uppercase())
                    .unwrap_or_default();
                (c, type_bytes(ty.split('<').next().unwrap_or("")))
            })
            .collect();
        if let Some(Some(width)) = fixed.get(&name) {
            return self.rows * width;
        }
        let variable = fixed.values().filter(|w| w.is_none()).count();
        if let (Some(bytes), true) = (self.bytes, variable > 0) {
            let rest = bytes - fixed.values().flatten().map(|w| self.rows * w).sum::<f64>();
            return rest.max(0.0) / variable as f64;
        }
        self.rows * UNKNOWN_WIDTH
    }
}

/// A count in a sizes file: a number that is not negative, or the text of one (BigQuery exports
/// write 64-bit integers as text).
fn size_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::String(text) => text.trim().parse().ok()?,
        other => other.as_f64()?,
    };
    (number.is_finite() && number >= 0.0).then_some(number)
}

/// Table sizes from JSON: `{"p.d.t": {"rows": n, "bytes": b, "columns": {...}, "types": {...}}}`.
/// `columns` has the bytes of each column. Another shape is an error, which names no table: sizes
/// that are dropped without a word would leave every cost at its default.
pub fn parse_sizes(data: &Value) -> Result<BTreeMap<String, TableSize>, String> {
    let tables = data
        .as_object()
        .ok_or("it is not a JSON object with one entry per table")?;
    let mut out = BTreeMap::new();
    for (key, row) in tables {
        let known = ["rows", "bytes", "columns", "types"];
        if !known.iter().any(|field| row.get(*field).is_some()) {
            return Err("a table has none of rows, bytes, columns and types".into());
        }
        let field = |name: &str| row.get(name).filter(|v| !v.is_null());
        let number = |name: &str| match field(name) {
            None => Ok(None),
            Some(value) => match size_number(value) {
                Some(number) => Ok(Some(number)),
                None => Err(format!("the {name} of a table is not a count")),
            },
        };
        let map = |name: &str| -> Result<Option<&Map<String, Value>>, String> {
            match field(name) {
                None => Ok(None),
                Some(Value::Object(map)) => Ok(Some(map)),
                Some(_) => Err(format!("the {name} of a table are not a JSON object")),
            }
        };
        out.insert(
            key.to_lowercase(),
            TableSize {
                rows: number("rows")?.unwrap_or(0.0),
                bytes: number("bytes")?,
                columns: map("columns")?
                    .into_iter()
                    .flatten()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, v)| match size_number(v) {
                        Some(bytes) => Ok((k.to_lowercase(), bytes)),
                        None => Err("the bytes of a column are not a count".to_string()),
                    })
                    .collect::<Result<_, _>>()?,
                types: map("types")?
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| {
                        (
                            k.to_lowercase(),
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string()),
                        )
                    })
                    .collect(),
            },
        );
    }
    Ok(out)
}

/// [`parse_sizes`] from a file.
pub fn load_sizes(path: &std::path::Path) -> Result<BTreeMap<String, TableSize>, String> {
    let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| e.to_string())?;
    let data: Value =
        serde_json::from_str(&text).map_err(|_| "it is not valid JSON".to_string())?;
    parse_sizes(&data)
}

// ---------------------------------------------------------------------------------- column bytes

fn col(table: &str, column: &str) -> ColumnRef {
    ColumnRef::new(table, column)
}

/// Stored columns a read or refresh scans under a set of stored models, and their bytes.
pub struct BytesModel<'p> {
    pub pipeline: &'p Pipeline,
    pub sizes: BTreeMap<String, TableSize>,
    lineage: BTreeMap<ColumnRef, BTreeSet<ColumnRef>>,
    consumed: BTreeMap<String, BTreeSet<ColumnRef>>,
    kinds: BTreeMap<String, ModelKind>,
    outputs: RefCell<BTreeMap<String, Vec<String>>>,
    scans: RefCell<
        BTreeMap<(String, Option<BTreeSet<String>>, BTreeSet<String>), BTreeSet<ColumnRef>>,
    >,
    structural: RefCell<BTreeMap<String, BTreeSet<ColumnRef>>>,
    up: RefCell<BTreeMap<String, BTreeSet<String>>>,
}

fn lowered(r: &ColumnRef) -> ColumnRef {
    col(&r.table, &r.column.to_lowercase())
}

impl<'p> BytesModel<'p> {
    pub fn new(pipeline: &'p Pipeline, sizes: &BTreeMap<String, TableSize>) -> Self {
        let lineage = pipeline
            .column_lineage()
            .iter()
            .map(|(k, v)| (lowered(k), v.iter().map(lowered).collect()))
            .collect();
        let consumed = pipeline
            .consumed_columns()
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(lowered).collect()))
            .collect();
        BytesModel {
            pipeline,
            sizes: sizes
                .iter()
                .map(|(k, v)| (k.to_lowercase(), v.clone()))
                .collect(),
            lineage,
            consumed,
            kinds: pipeline
                .models
                .iter()
                .map(|(k, m)| (k.clone(), m.kind))
                .collect(),
            outputs: RefCell::default(),
            scans: RefCell::default(),
            structural: RefCell::default(),
            up: RefCell::default(),
        }
    }

    pub fn outputs(&self, node: &str) -> Vec<String> {
        if let Some(hit) = self.outputs.borrow().get(node) {
            return hit.clone();
        }
        let mut columns = self.pipeline.output_columns(node);
        if columns.is_empty() {
            if let Some(schema) = self.pipeline.source_schema.get(node) {
                columns = schema.keys().cloned().collect();
            }
        }
        if columns.is_empty() {
            if let Some(size) = self.sizes.get(&node.to_lowercase()) {
                columns = if size.columns.is_empty() {
                    size.types.keys().cloned().collect()
                } else {
                    size.columns.keys().cloned().collect()
                };
            }
        }
        let columns: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
        self.outputs
            .borrow_mut()
            .insert(node.to_string(), columns.clone());
        columns
    }

    fn is_stored(&self, node: &str, stored: &BTreeSet<String>) -> bool {
        !self.kinds.contains_key(node) || stored.contains(node)
    }

    /// Input columns `model` reads to produce `columns` (`None`: all of them).
    pub fn needed_inputs(
        &self,
        model: &str,
        columns: Option<&BTreeSet<String>>,
    ) -> BTreeSet<ColumnRef> {
        let consumed = self.consumed.get(model).cloned().unwrap_or_default();
        let Some(columns) = columns else {
            return consumed;
        };
        let mut projected = BTreeSet::new();
        let mut wanted = BTreeSet::new();
        for name in self.outputs(model) {
            let sources = self
                .lineage
                .get(&col(model, &name))
                .cloned()
                .unwrap_or_default();
            if columns.contains(&name) {
                wanted.extend(sources.iter().cloned());
            }
            projected.extend(sources);
        }
        // columns read by filters, joins, grouping, windows or DISTINCT are needed whichever outputs are read
        let mut out: BTreeSet<ColumnRef> = consumed.difference(&projected).cloned().collect();
        out.extend(wanted);
        out.extend(self.structural_inputs(model, &consumed));
        out
    }

    fn structural_inputs(
        &self,
        model: &str,
        consumed: &BTreeSet<ColumnRef>,
    ) -> BTreeSet<ColumnRef> {
        if let Some(hit) = self.structural.borrow().get(model) {
            return hit.clone();
        }
        let names = self
            .pipeline
            .models
            .get(model)
            .and_then(|m| structural_names(&m.sql));
        let out: BTreeSet<ColumnRef> = match names {
            None => consumed.clone(),
            Some(names) => consumed
                .iter()
                .filter(|r| names.contains(&r.column.to_lowercase()))
                .cloned()
                .collect(),
        };
        self.structural
            .borrow_mut()
            .insert(model.to_string(), out.clone());
        out
    }

    /// Every view upstream of `node`, and `node`.
    pub fn upstream_views(&self, node: &str) -> BTreeSet<String> {
        if let Some(hit) = self.up.borrow().get(node) {
            return hit.clone();
        }
        let upstream = self.pipeline.upstream();
        let mut seen = BTreeSet::new();
        let mut stack = vec![node.to_string()];
        while let Some(current) = stack.pop() {
            for parent in upstream.get(&current).into_iter().flatten() {
                if self.kinds.contains_key(parent) && seen.insert(parent.clone()) {
                    stack.push(parent.clone());
                }
            }
        }
        seen.insert(node.to_string());
        self.up.borrow_mut().insert(node.to_string(), seen.clone());
        seen
    }

    /// Stored columns read when `columns` of `node` are read.
    pub fn scan(
        &self,
        node: &str,
        columns: Option<&BTreeSet<String>>,
        stored: &BTreeSet<String>,
    ) -> BTreeSet<ColumnRef> {
        if self.is_stored(node, stored) {
            let names: Vec<String> = match columns {
                Some(c) => c.iter().cloned().collect(),
                None => self.outputs(node),
            };
            return names.iter().map(|c| col(node, c)).collect();
        }
        let relevant: BTreeSet<String> = stored
            .intersection(&self.upstream_views(node))
            .cloned()
            .collect();
        let key = (node.to_string(), columns.cloned(), relevant);
        if let Some(hit) = self.scans.borrow().get(&key) {
            return hit.clone();
        }
        let mut by_table: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for r in self.needed_inputs(node, columns) {
            by_table
                .entry(r.table.clone())
                .or_default()
                .insert(r.column.to_lowercase());
        }
        let mut out = BTreeSet::new();
        for (table, names) in by_table {
            if table == node {
                continue;
            }
            out.extend(self.scan(&table, Some(&names), stored));
        }
        self.scans.borrow_mut().insert(key, out.clone());
        out
    }

    /// `(bytes processed, bytes billed, every table sized)` for a set of stored columns.
    pub fn bytes(&self, refs: &BTreeSet<ColumnRef>) -> (f64, f64, bool) {
        let mut per_table: BTreeMap<String, f64> = BTreeMap::new();
        let mut known = true;
        for r in refs {
            match self.sizes.get(&r.table.to_lowercase()) {
                None => {
                    known = false;
                    per_table.entry(r.table.clone()).or_insert(0.0);
                }
                Some(size) => {
                    let outputs = self.outputs(&r.table);
                    *per_table.entry(r.table.clone()).or_insert(0.0) +=
                        size.column_bytes(&r.column, &outputs);
                }
            }
        }
        let processed = per_table.values().sum();
        let billed = per_table.values().map(|b| b.max(MIN_BYTES_PER_TABLE)).sum();
        (processed, billed, known)
    }
}

fn exprs_columns(e: &Expr, out: &mut BTreeSet<String>) {
    kumosql_analysis::sqlutil::visit_columns(e, &mut |c| {
        if let Some((_, name)) = kumosql_analysis::sqlutil::column_qualifier_and_name(c) {
            out.insert(name.to_lowercase());
        }
    });
}

/// Column names a query reads outside its projections; `None` when every column counts (DISTINCT)
/// or it does not parse.
pub fn structural_names(sql: &str) -> Option<BTreeSet<String>> {
    let query = single_query(sql)?;
    struct Scan {
        names: BTreeSet<String>,
        distinct: bool,
    }
    impl Visitor for Scan {
        fn visit_select(&mut self, select: &Select) {
            if select.distinct {
                self.distinct = true;
            }
            for clause in [&select.where_clause, &select.having, &select.qualify]
                .into_iter()
                .flatten()
            {
                exprs_columns(clause, &mut self.names);
            }
            if let Some(GroupBy::Items(items)) = &select.group_by {
                for item in items {
                    if let GroupByItem::Expr(e) = item {
                        exprs_columns(e, &mut self.names);
                    }
                }
            }
            for twj in &select.from {
                for join in &twj.joins {
                    match &join.constraint {
                        JoinConstraint::On(e) => exprs_columns(e, &mut self.names),
                        JoinConstraint::Using(ids) => self
                            .names
                            .extend(ids.iter().map(|i| i.value.to_lowercase())),
                        JoinConstraint::None => {}
                    }
                }
            }
        }
        fn visit_query(&mut self, query: &Query) {
            for o in &query.order_by {
                exprs_columns(&o.expr, &mut self.names);
            }
            fn distinct_set(body: &SetExpr) -> bool {
                match body {
                    SetExpr::SetOperation {
                        quantifier,
                        left,
                        right,
                        ..
                    } => {
                        *quantifier != SetQuantifier::All
                            || distinct_set(left)
                            || distinct_set(right)
                    }
                    _ => false,
                }
            }
            if distinct_set(&query.body) {
                self.distinct = true;
            }
        }
        fn visit_expr(&mut self, expr: &Expr) {
            if let Expr::Function(f) = expr {
                if let Some(WindowType::Spec(spec)) = &f.over {
                    for p in &spec.partition_by {
                        exprs_columns(p, &mut self.names);
                    }
                    for o in &spec.order_by {
                        exprs_columns(&o.expr, &mut self.names);
                    }
                }
            }
        }
    }
    let mut scan = Scan {
        names: BTreeSet::new(),
        distinct: false,
    };
    walk_query(&query, &mut scan);
    (!scan.distinct).then_some(scan.names)
}

/// Columns a query reads from each graph node; `None` for a node read with `*`. `None` overall when
/// the query does not parse.
pub fn columns_read(
    pipeline: &Pipeline,
    sql: &str,
    outputs: &dyn Fn(&str) -> Vec<String>,
) -> Option<BTreeMap<String, Option<BTreeSet<String>>>> {
    let statements = kumosql_sql::parse_statements(sql).ok()?;
    let mut out: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();
    for statement in &statements {
        let mut names = BTreeSet::new();
        let mut star = false;
        statement.walk_exprs(|e| {
            if let Some((_, name)) = kumosql_analysis::sqlutil::column_qualifier_and_name(e) {
                names.insert(name.to_lowercase());
            }
        });
        statement.walk_selects(|s| {
            if s.projection.iter().any(SelectItem::is_star) {
                star = true;
            }
        });
        for table in statement.referenced_tables() {
            let Some(key) = pipeline.resolve(&table.dotted()) else {
                continue;
            };
            if star {
                out.insert(key, None);
                continue;
            }
            let have: BTreeSet<String> = outputs(&key).into_iter().collect();
            let mine = (!have.is_empty())
                .then(|| names.intersection(&have).cloned().collect::<BTreeSet<_>>());
            let previous = out.get(&key).cloned().unwrap_or(Some(BTreeSet::new()));
            let merged = match (mine, previous) {
                (Some(m), Some(p)) => Some(m.union(&p).cloned().collect()),
                _ => None,
            };
            out.insert(key, merged);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------------- evidence

fn model_run_dependent(sql: &str) -> String {
    match single_query(sql) {
        Some(q) => rows_vary(&q),
        None => "the model does not parse".into(),
    }
}

/// Whether storing (or un-storing) a model keeps every read's results.
pub struct Freshness<'a> {
    pipeline: &'a Pipeline,
    usage: &'a Workload,
    schedules: BTreeMap<String, BTreeSet<String>>,
    kinds: BTreeMap<String, ModelKind>,
}

impl<'a> Freshness<'a> {
    pub fn new(
        pipeline: &'a Pipeline,
        usage: &'a Workload,
        schedules: &BTreeMap<String, Vec<String>>,
    ) -> Self {
        Freshness {
            pipeline,
            usage,
            schedules: schedules
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            kinds: pipeline
                .models
                .iter()
                .map(|(k, m)| (k.clone(), m.kind))
                .collect(),
        }
    }

    /// Stored inputs of `node` after expanding views, and every view expanded on the way.
    pub fn stored_inputs(
        &self,
        node: &str,
        stored: &BTreeSet<String>,
    ) -> (BTreeSet<String>, Vec<String>) {
        let upstream = self.pipeline.upstream();
        let mut inputs = BTreeSet::new();
        let mut views = Vec::new();
        let mut stack: Vec<String> = upstream.get(node).into_iter().flatten().cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(parent) = stack.pop() {
            if !seen.insert(parent.clone()) {
                continue;
            }
            match self.kinds.get(&parent) {
                None => {
                    inputs.insert(parent);
                }
                Some(kind) if STORED_KINDS.contains(kind) || stored.contains(&parent) => {
                    inputs.insert(parent);
                }
                Some(_) => {
                    stack.extend(upstream.get(&parent).into_iter().flatten().cloned());
                    views.push(parent);
                }
            }
        }
        (inputs, views)
    }

    /// Every input has a declared schedule (so [`Self::same_runs`] judged the schedules, not
    /// observed build times).
    fn inputs_scheduled_together(&self, nodes: &BTreeSet<String>) -> bool {
        nodes.iter().all(|n| self.schedules.contains_key(n))
    }

    fn same_runs(&self, nodes: &BTreeSet<String>) -> (bool, String) {
        if nodes.iter().all(|n| self.schedules.contains_key(n)) {
            let sets: BTreeSet<&BTreeSet<String>> =
                nodes.iter().map(|n| &self.schedules[n]).collect();
            if sets.len() == 1 {
                let only = sets.into_iter().next().expect("one set");
                if !only.is_empty() {
                    return (
                        true,
                        format!(
                            "refreshed by the same schedules ({})",
                            only.iter().cloned().collect::<Vec<_>>().join(", ")
                        ),
                    );
                }
            }
            return (
                false,
                "its inputs are refreshed by different schedules".into(),
            );
        }
        let times: BTreeMap<&String, Vec<chrono::DateTime<chrono::Utc>>> = nodes
            .iter()
            .map(|n| (n, self.usage.build_times(n)))
            .collect();
        if times.values().all(|t| t.len() >= 2) {
            let anchor = nodes
                .iter()
                .min_by(|a, b| times[a].len().cmp(&times[b].len()).then(a.cmp(b)))
                .expect("non-empty");
            let slack = Duration::hours(1);
            let aligned = nodes.iter().all(|n| {
                times[n].len() == times[anchor].len()
                    && times[anchor]
                        .iter()
                        .all(|t| times[n].iter().any(|u| (*t - *u).abs() <= slack))
            });
            if aligned {
                return (
                    true,
                    format!(
                        "its inputs were built in the same runs ({} runs observed)",
                        times[anchor].len()
                    ),
                );
            }
            return (false, "its inputs were built at different times".into());
        }
        (
            false,
            "no schedule or build history shows when its inputs are refreshed".into(),
        )
    }

    /// The evidence for storing (`store`) or un-storing `node`.
    pub fn evidence(&self, node: &str, store: bool, stored: &BTreeSet<String>) -> Evidence {
        let Some(model) = self.pipeline.models.get(node) else {
            return Evidence::of("unknown", "not a model of the project");
        };
        let mut why = model_run_dependent(&model.sql);
        let (_, views) = self.stored_inputs(node, stored);
        for view in &views {
            if !why.is_empty() {
                break;
            }
            if let Some(m) = self.pipeline.models.get(view) {
                why = model_run_dependent(&m.sql);
            }
        }
        if why == "the model does not parse" {
            return Evidence::of("unknown", why);
        }
        if !why.is_empty() {
            let site = why.split_once(": ").map(|(_, s)| s).unwrap_or(&why);
            return Evidence::of(
                "changes_results",
                format!("{site}: a view evaluates it at read time, a table at refresh time"),
            );
        }
        let (inputs, _) = self.stored_inputs(node, stored);
        let sources: Vec<&String> = inputs
            .iter()
            .filter(|n| !self.kinds.contains_key(*n))
            .collect();
        if !sources.is_empty() {
            let action = if store {
                "a stored copy is stale"
            } else {
                "the table is stale"
            };
            return Evidence::new(
                "conditional",
                format!(
                    "reads {} declared source(s); {action} between a source change and the next refresh",
                    sources.len()
                ),
                sources
                    .iter()
                    .map(|s| format!("{s} changes only before the scheduled refresh, and is never read in between"))
                    .collect(),
            )
            .expect("a known label");
        }
        if inputs.is_empty() {
            let reason = "reads no stored table, so every evaluation returns the same rows";
            return Evidence::of("proven", reason).with_admission(Admission::permit(
                AdmissionReason::new(AdmissionCode::Proven, reason),
            ));
        }
        let (same, how) = self.same_runs(&inputs);
        if same && !self.inputs_scheduled_together(&inputs) {
            // Build times observed in past runs are a sample: they show what happened, not that
            // every input is always refreshed together, so they cannot prove it.
            return Evidence::new(
                "conditional",
                format!("{how}; observed runs are a sample, not a proof"),
                vec![format!(
                    "{node} and every one of {} keep being built in the same runs",
                    inputs.iter().cloned().collect::<Vec<_>>().join(", ")
                )],
            )
            .expect("a known label");
        }
        if same {
            return Evidence::new(
                "conditional",
                format!("inputs are {how}, but schedule names do not establish refresh order"),
                vec![format!(
                    "{node} is refreshed after every input change and before any intervening read"
                )],
            )
            .expect("a known label");
        }
        Evidence::new(
            "conditional",
            how,
            vec![format!(
                "{node} is refreshed whenever any of {} is",
                inputs.iter().cloned().collect::<Vec<_>>().join(", ")
            )],
        )
        .expect("a known label")
    }
}

// ---------------------------------------------------------------------------------- advisor

/// The advisor's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Advice {
    pub unit: String,
    pub pricing: Pricing,
    pub selection: Selection,
    pub candidates: Vec<Value>,
    pub calibration: Value,
    pub workload: Value,
    pub notes: Vec<String>,
}

impl Advice {
    pub fn to_json(&self) -> Value {
        let label = |c: &Value| c["evidence"]["label"].as_str().unwrap_or("").to_string();
        let saving = |c: &Value| c["saving_per_day"].as_f64().unwrap_or(0.0);
        let pick = |f: &dyn Fn(&Value) -> bool| -> Vec<Value> {
            self.candidates.iter().filter(|c| f(c)).cloned().collect()
        };
        json!({
            "unit": self.unit, "pricing": self.pricing.to_json(), "selection": self.selection.to_json(),
            "recommendations": pick(&|c| label(c) == "proven" && saving(c) > 0.0),
            "needs_proof": pick(&|c| matches!(label(c).as_str(), "conditional" | "unknown")),
            "changes_results": pick(&|c| label(c) == "changes_results"),
            "not_worth_it": pick(&|c| label(c) == "proven" && saving(c) <= 0.0),
            "calibration": self.calibration, "workload": self.workload, "notes": self.notes,
        })
    }
}

type Reads = BTreeMap<String, Option<BTreeSet<String>>>;

struct JobTemplate {
    id: String,
    runs_per_day: f64,
    measured_bytes: f64,
    measured_billed: f64,
    measured_slot: f64,
    reads: Reads,
}

fn estimate(model: &BytesModel<'_>, reads: &Reads, stored: &BTreeSet<String>) -> (f64, f64, bool) {
    let mut refs = BTreeSet::new();
    for (node, columns) in reads {
        refs.extend(model.scan(node, columns.as_ref(), stored));
    }
    model.bytes(&refs)
}

struct FnTemplate<'m, 'p> {
    template: JobTemplate,
    model: &'m BytesModel<'p>,
    baseline: BTreeSet<String>,
    pricing: Pricing,
    relevant: BTreeSet<String>,
    memo: RefCell<BTreeMap<BTreeSet<String>, f64>>,
}

impl Work for FnTemplate<'_, '_> {
    fn id(&self) -> &str {
        &self.template.id
    }

    fn daily(&self, stored: &BTreeSet<String>) -> f64 {
        let key: BTreeSet<String> = stored.intersection(&self.relevant).cloned().collect();
        if let Some(hit) = self.memo.borrow().get(&key) {
            return *hit;
        }
        let now = estimate(self.model, &self.template.reads, &self.baseline);
        let then = estimate(self.model, &self.template.reads, stored);
        let ratio = if now.0 > 0.0 { then.0 / now.0 } else { 1.0 };
        let billed_ratio = if now.1 > 0.0 { then.1 / now.1 } else { 1.0 };
        let cost = self.pricing.compute_cost(
            self.template.measured_billed * billed_ratio,
            self.template.measured_slot * ratio,
        );
        let value = self.template.runs_per_day * cost;
        self.memo.borrow_mut().insert(key, value);
        value
    }
}

/// Options of [`advise`].
#[derive(Debug, Clone, Default)]
pub struct AdviseOptions {
    pub sizes: BTreeMap<String, TableSize>,
    pub pricing: Pricing,
    /// Schedules (names) that refresh each model.
    pub schedules: BTreeMap<String, Vec<String>>,
    pub refresh_per_day: Option<f64>,
    pub days: Option<f64>,
    pub budget_bytes: Option<f64>,
    pub exact_limit: Option<usize>,
}

/// Advise on `(name, sql)` queries as views, using job-history rows or API job resources.
/// Jobs must name the models they read and include billed bytes to contribute to the estimate.
/// Use [`advise_sql_with_options`] to supply sizes, pricing, schedules or a schema.
///
/// ```
/// use kumosql_refactor::advisor::advise_sql;
/// use serde_json::json;
/// let jobs = [json!({"referenced_tables": ["daily"], "total_bytes_billed": 15000000})];
/// let report = advise_sql([("daily", "SELECT id FROM events")], &jobs).unwrap();
/// assert_eq!(report.candidates[0]["id"], "store:daily");
/// assert_eq!(report.candidates[0]["evidence"]["label"], "conditional");
/// ```
pub fn advise_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    records: &[Value],
) -> kumosql_pipeline::Result<Advice> {
    advise_sql_with_options(models, records, None, &AdviseOptions::default())
}

/// [`advise_sql`] with source columns and advisor options.
pub fn advise_sql_with_options(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    records: &[Value],
    source_schema: Option<kumosql_pipeline::SourceSchema>,
    options: &AdviseOptions,
) -> kumosql_pipeline::Result<Advice> {
    advise_inline(
        Pipeline::from_queries(models, source_schema),
        records,
        options,
    )
}

/// Advise on one query (a view named `query`) or a script. Use `CREATE VIEW`
/// and `CREATE TABLE ... AS SELECT` to give models explicit names and kinds.
pub fn advise_script(sql: &str, records: &[Value]) -> kumosql_pipeline::Result<Advice> {
    advise_inline(Pipeline::from_sql(sql), records, &AdviseOptions::default())
}

/// Advise on one SQLX action, named `query` unless its config sets a name.
pub fn advise_sqlx(sqlx: &str, records: &[Value]) -> kumosql_pipeline::Result<Advice> {
    advise_sqlx_models([("query", sqlx)], records)
}

/// Advise on inline `(name, sqlx)` actions, resolving references between them.
pub fn advise_sqlx_models(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    records: &[Value],
) -> kumosql_pipeline::Result<Advice> {
    advise_sqlx_with_options(models, records, &AdviseOptions::default())
}

/// [`advise_sqlx_models`] with sizes, pricing and other advisor options.
pub fn advise_sqlx_with_options(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
    records: &[Value],
    options: &AdviseOptions,
) -> kumosql_pipeline::Result<Advice> {
    advise_inline(
        crate::advisor_inputs::sqlx_models(models)?,
        records,
        options,
    )
}

fn advise_inline(
    mut pipeline: Pipeline,
    records: &[Value],
    options: &AdviseOptions,
) -> kumosql_pipeline::Result<Advice> {
    // Freshness and column pricing both inspect the query body. Preserve the
    // script's target and kind while removing the DDL surrounding the query.
    let mut reads = Vec::new();
    for (key, model) in &mut pipeline.models {
        if !model.masked_tokens.is_empty() {
            return Err(PipelineError::Invalid("unresolved SQLX expression".into()));
        }
        if model.kind == ModelKind::Sql {
            model.kind = ModelKind::View;
        }
        let query = match parse_single(&model.sql) {
            Ok(Statement::Query(q)) => q,
            Ok(Statement::CreateTable(ct)) if model.kind == ModelKind::Table => {
                let Some(q) = ct.query else { continue };
                model.sql = kumosql_sql::query_to_sql(&q);
                q
            }
            Ok(Statement::CreateView(cv)) if model.kind == ModelKind::View => {
                model.sql = kumosql_sql::query_to_sql(&cv.query);
                cv.query
            }
            _ => continue,
        };
        reads.push((key.clone(), physical_reads(&query)));
    }
    // Missing declarations are common for snippets. Keep these reads as
    // external sources so freshness never treats them as input-free views.
    let mut sources = BTreeMap::new();
    for (key, tables) in reads {
        for name in tables {
            // A qualified external read (raw.events) must not resolve to a
            // less qualified local model (events) just by matching its suffix.
            if let Some(target) = pipeline
                .resolve(&name)
                .filter(|t| t.split('.').count() >= name.split('.').count())
            {
                if target == key && pipeline.models[&key].kind != ModelKind::Incremental {
                    return Err(PipelineError::Invalid(
                        "self-referencing advisor input".into(),
                    ));
                }
            } else if pipeline.is_ambiguous(&name) {
                return Err(PipelineError::Invalid("ambiguous input table".into()));
            } else {
                sources.insert(name.clone(), Target::from_key(&name));
            }
        }
    }
    pipeline.sources.extend(sources);
    pipeline.invalidate();
    // Adding external inputs can make a previously unique short name ambiguous.
    if let Some(d) = pipeline.all_diagnostics().iter().find(|d| {
        matches!(
            d.code.as_str(),
            "cycle" | "ambiguous_reference" | "unresolved_template"
        )
    }) {
        return Err(PipelineError::Invalid(format!("advisor input: {}", d.code)));
    }
    let jobs: Vec<_> = records.iter().map(ObservedJob::from_record).collect();
    Ok(advise(&pipeline, &jobs, options))
}

fn stored_size(
    model: &BytesModel<'_>,
    view: &str,
    inputs: &BTreeSet<String>,
) -> Option<(f64, BTreeMap<String, f64>)> {
    let rows: Vec<f64> = inputs
        .iter()
        .filter_map(|i| model.sizes.get(&i.to_lowercase()).map(|s| s.rows))
        .collect();
    let most = rows
        .into_iter()
        .fold(None, |m: Option<f64>, r| Some(m.map_or(r, |m| m.max(r))))?;
    let mut columns = BTreeMap::new();
    for column in model.outputs(view) {
        let mut widths = Vec::new();
        for r in model.lineage.get(&col(view, &column)).into_iter().flatten() {
            if let Some(size) = model.sizes.get(&r.table.to_lowercase()) {
                if size.rows > 0.0 {
                    widths.push(size.column_bytes(&r.column, &model.outputs(&r.table)) / size.rows);
                }
            }
        }
        let width = widths
            .into_iter()
            .fold(None, |m: Option<f64>, w| Some(m.map_or(w, |m| m.max(w))));
        columns.insert(column, most * width.unwrap_or(UNKNOWN_WIDTH));
    }
    Some((most, columns))
}

/// Price every store/un-store change for the project's models and pick the best proven set.
pub fn advise(pipeline: &Pipeline, jobs: &[ObservedJob], options: &AdviseOptions) -> Advice {
    let pricing = options.pricing;
    let sizes: BTreeMap<String, TableSize> = options
        .sizes
        .iter()
        .map(|(k, v)| (k.to_lowercase(), v.clone()))
        .collect();
    let usage = workload(pipeline, jobs, options.days);
    let fresh = Freshness::new(pipeline, &usage, &options.schedules);
    let baseline: BTreeSet<String> = pipeline
        .models
        .iter()
        .filter(|(_, m)| STORED_KINDS.contains(&m.kind))
        .map(|(k, _)| k.clone())
        .collect();
    let mut notes = Vec::new();
    let mut model = BytesModel::new(pipeline, &sizes);

    // a view that is not stored has no measured size: bound it by its widest input
    let mut size_basis: BTreeMap<String, &str> = BTreeMap::new();
    for (key, m) in &pipeline.models {
        if m.kind != ModelKind::View {
            continue;
        }
        if sizes.contains_key(&key.to_lowercase()) {
            size_basis.insert(key.clone(), "measured");
            continue;
        }
        let (inputs, _) = fresh.stored_inputs(key, &BTreeSet::new());
        if let Some((rows, per_column)) = stored_size(&model, key, &inputs) {
            model.sizes.insert(
                key.to_lowercase(),
                TableSize {
                    rows,
                    bytes: Some(per_column.values().sum()),
                    columns: per_column,
                    types: BTreeMap::new(),
                },
            );
            size_basis.insert(key.clone(), "upper_bound");
        }
    }
    let model = model;

    let mut templates: Vec<JobTemplate> = Vec::new();
    for t in usage.templates.values() {
        let mut reads: Reads = t.nodes.iter().map(|n| (n.clone(), None)).collect();
        if let Some(sql) = &t.sql {
            if let Some(parsed) = columns_read(pipeline, sql, &|n| model.outputs(n)) {
                if !parsed.is_empty() {
                    reads = t
                        .nodes
                        .iter()
                        .map(|n| (n.clone(), parsed.get(n).cloned().flatten()))
                        .collect();
                }
            }
        }
        let (bytes, billed, slot) = t.runs.per_run();
        templates.push(JobTemplate {
            id: t.id.clone(),
            runs_per_day: t.runs.jobs as f64 / usage.days,
            measured_bytes: bytes,
            measured_billed: billed,
            measured_slot: slot,
            reads,
        });
    }
    for key in &baseline {
        let Some(node) = usage.nodes.get(key).filter(|n| n.builds.jobs > 0) else {
            continue;
        };
        let mut needed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for r in model.needed_inputs(key, None) {
            needed
                .entry(r.table.clone())
                .or_default()
                .insert(r.column.to_lowercase());
        }
        let (bytes, billed, slot) = node.builds.per_run();
        templates.push(JobTemplate {
            id: format!("build:{key}"),
            runs_per_day: runs_per_day(&node.builds.times)
                .unwrap_or(node.builds.jobs as f64 / usage.days),
            measured_bytes: bytes,
            measured_billed: billed,
            measured_slot: slot,
            reads: needed.into_iter().map(|(k, v)| (k, Some(v))).collect(),
        });
    }

    // calibration: how far the column estimate is from what each measured job processed
    let (mut estimated, mut measured, mut slot_ratio) = (Vec::new(), Vec::new(), Vec::new());
    for jt in &templates {
        let (processed, _, known) = estimate(&model, &jt.reads, &baseline);
        if known && processed > 0.0 && jt.measured_bytes > 0.0 {
            estimated.push(processed);
            measured.push(jt.measured_bytes);
        }
        if jt.measured_bytes > 0.0 && jt.measured_slot > 0.0 {
            slot_ratio.push(jt.measured_slot / jt.measured_bytes);
        }
    }
    let mut ratios: Vec<f64> = estimated
        .iter()
        .zip(&measured)
        .map(|(e, m)| m / e)
        .collect();
    ratios.sort_by(|a, b| a.total_cmp(b));
    let scale = ratios.get(ratios.len() / 2).copied().unwrap_or(1.0);
    slot_ratio.sort_by(|a, b| a.total_cmp(b));
    let slot_per_byte = slot_ratio.get(slot_ratio.len() / 2).copied();
    let calibration = json!({
        "bytes_estimate_vs_measured": error_summary(&estimated.iter().map(|e| e * scale).collect::<Vec<_>>(), &measured),
        "bytes_scale": scale,
        "slot_ms_per_byte": slot_per_byte,
    });
    if pricing.editions {
        notes.push("Slot time after a change is the measured slot time scaled by the estimated bytes ratio; a new refresh's slot time is its estimated bytes times the median measured slot time per byte.".to_string());
    }

    let mut read_views: BTreeSet<String> = BTreeSet::new();
    for jt in &templates {
        for node in jt.reads.keys() {
            if pipeline
                .models
                .get(node)
                .is_some_and(|m| m.kind == ModelKind::View)
            {
                read_views.insert(node.clone());
            }
            read_views.extend(fresh.stored_inputs(node, &baseline).1);
        }
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for view in &read_views {
        let (inputs, _) = fresh.stored_inputs(view, &baseline);
        let rates: Vec<f64> = inputs
            .iter()
            .filter_map(|i| usage.nodes.get(i))
            .filter_map(|u| runs_per_day(&u.builds.times))
            .collect();
        let rate = options.refresh_per_day.unwrap_or_else(|| {
            rates
                .iter()
                .copied()
                .fold(None, |m: Option<f64>, r| Some(m.map_or(r, |m| m.max(r))))
                .unwrap_or(1.0)
        });
        let (processed, billed, known) = model.bytes(&model.scan(view, None, &baseline));
        let slot = slot_per_byte.map(|s| processed * scale * s);
        let (refresh, refresh_basis) = if pricing.editions && slot.is_none() {
            (0.0, "unknown: no measured slot time")
        } else {
            (
                pricing.compute_cost(billed * scale, slot.unwrap_or(0.0)),
                if known {
                    "estimate"
                } else {
                    "estimate with unsized tables"
                },
            )
        };
        let mut detail = Map::new();
        detail.insert("refresh_basis".into(), json!(refresh_basis));
        detail.insert(
            "storage_basis".into(),
            json!(size_basis.get(view).copied().unwrap_or("unknown")),
        );
        detail.insert("refresh_bytes_estimate".into(), json!(processed * scale));
        candidates.push(Candidate {
            id: format!("store:{view}"),
            title: format!("Store {view} as a table"),
            kind: "store_view".into(),
            node: view.clone(),
            refresh_per_day: rate,
            refresh_cost: refresh,
            storage_bytes: model.sizes.get(&view.to_lowercase()).and_then(|s| s.bytes),
            evidence: fresh.evidence(view, true, &baseline),
            detail,
            store: true,
        });
    }
    for table in &baseline {
        let Some(node) = usage.nodes.get(table).filter(|n| n.builds.jobs > 0) else {
            continue;
        };
        let (_, billed, slot) = node.builds.per_run();
        let size = sizes.get(&table.to_lowercase());
        let mut detail = Map::new();
        detail.insert("refresh_basis".into(), json!("measured"));
        detail.insert(
            "storage_basis".into(),
            json!(if size.is_some() {
                "measured"
            } else {
                "unknown"
            }),
        );
        candidates.push(Candidate {
            id: format!("unstore:{table}"),
            title: format!("Make {table} a view"),
            kind: "unstore_table".into(),
            node: table.clone(),
            refresh_per_day: runs_per_day(&node.builds.times)
                .unwrap_or(node.builds.jobs as f64 / usage.days),
            refresh_cost: pricing.compute_cost(billed, slot),
            storage_bytes: size.and_then(|s| s.bytes),
            evidence: fresh.evidence(table, false, &baseline),
            detail,
            store: false,
        });
    }

    let unstorable: BTreeSet<String> = candidates
        .iter()
        .filter(|c| !c.store)
        .map(|c| format!("build:{}", c.node))
        .collect();
    let mut works: Vec<Box<dyn Work + '_>> = Vec::new();
    for jt in templates {
        if unstorable.contains(&jt.id) {
            continue; // a table's own refresh is priced by its un-store candidate
        }
        let relevant: BTreeSet<String> = jt
            .reads
            .keys()
            .flat_map(|n| model.upstream_views(n))
            .collect();
        works.push(Box::new(FnTemplate {
            template: jt,
            model: &model,
            baseline: baseline.clone(),
            pricing,
            relevant,
            memo: RefCell::default(),
        }));
    }
    let problem = Problem::new(
        works,
        candidates,
        pricing.unit(),
        pricing.storage_per_byte_day(),
        baseline.clone(),
    )
    .expect("candidate ids are unique by construction");
    let selection = select(
        &problem,
        options.budget_bytes,
        options.exact_limit.unwrap_or(12),
        None,
    );
    let mut rows: Vec<Value> = problem
        .candidates
        .iter()
        .map(|c| {
            let mut row = json!({
                "id": c.id, "kind": c.kind, "title": c.title, "node": c.node,
                "saving_per_day": problem.saving(std::slice::from_ref(&c.id)), "saving_basis": "estimate",
                "refresh_per_day": c.refresh_per_day, "refresh_cost": c.refresh_cost,
                "storage_bytes": c.storage_bytes, "evidence": c.evidence.to_json(),
                "chosen": selection.chosen.contains(&c.id),
            });
            if let Some(map) = row.as_object_mut() {
                for (k, v) in &c.detail {
                    map.insert(k.clone(), v.clone());
                }
            }
            row
        })
        .collect();
    rows.sort_by(|a, b| {
        let sa = a["saving_per_day"].as_f64().unwrap_or(0.0);
        let sb = b["saving_per_day"].as_f64().unwrap_or(0.0);
        sb.total_cmp(&sa)
            .then(a["id"].as_str().cmp(&b["id"].as_str()))
    });
    if pricing.storage_per_byte_day().is_none() {
        notes.push("Storage is not priced: give a storage rate (and a compute rate for on-demand) to weigh it.".to_string());
    }
    Advice {
        unit: pricing.unit().into(),
        pricing,
        selection,
        candidates: rows,
        calibration,
        workload: usage.to_json(),
        notes,
    }
}
