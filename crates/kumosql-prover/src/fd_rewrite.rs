//! `GROUP BY`, `PARTITION BY` and `DISTINCT` simplification under functional dependencies.
//!
//! Given the dependencies a [`ProverSchema`] declares (and the ones SQL itself implies: keys, equi-joins
//! to unique keys, constant and equality filters; see [`crate::fd`]), [`simplify_query`] rewrites a
//! query into an equivalent one and lists, for every rewrite, the premises it rests on:
//!
//! | Rewrite | Condition | Result |
//! | --- | --- | --- |
//! | `GROUP BY k, dep` | `dep` is in the closure of the other grouping columns | `GROUP BY k`, every use of `dep` outside an aggregate becomes `MAX(dep)` (or `ANY_VALUE(dep)`), output names kept |
//! | `PARTITION BY k, dep` | same | `PARTITION BY k` |
//! | `SELECT DISTINCT k, dep` | same, and the select reads plain columns only | `SELECT k, MAX(dep) AS dep ... GROUP BY k` |
//! | `SELECT DISTINCT cols` | the closure of the columns of `cols` that do not group distinct values together determines **every column of every source through a unique key** | `SELECT cols`, the rows are already distinct |
//!
//! `DISTINCT`, `GROUP BY` and `PARTITION BY` compare values under the column's collation or float
//! classes, while keys and dependencies are about values (F-01). So every column a rewrite groups
//! by, and every selected column that reaches a key, is classified by
//! [`key_comparison`](crate::schema::key_comparison). A declared type that groups by value identity
//! (`INT64`, `DATE`, `STRING` with no collation other than binary declared, ...) is used, and its
//! type is a premise. A column whose type does not say (none declared, or one not classified) is
//! used under the premise that it compares by exact value
//! ([`EXACT_VALUE_PREMISE`](crate::schema::EXACT_VALUE_PREMISE)), which the rewrite lists. A
//! column that groups distinct values together (`FLOAT64`, `INTERVAL`, `STRING COLLATE 'und:ci'`)
//! is not: the rewrite is declined.
//!
//! # What is never done
//!
//! * **A functional dependency never removes `DISTINCT`.** It holds on duplicate identical rows, so
//!   `SELECT DISTINCT a, b` still collapses them. Only a declared unique key (null-safe) does, and
//!   when a dependency is all there is, [`Simplification::declined`] says so.
//! * **`GROUP BY` never loses its last column.** A constant filter makes `GROUP BY region` redundant
//!   column by column, but `GROUP BY` with no column is a global aggregate that returns a row for an
//!   empty input, while the grouped query returns none.
//! * `ROLLUP`, `CUBE` and `GROUPING SETS`, `QUALIFY`, window functions next to a `GROUP BY` and
//!   subqueries in the projection are left alone.
//! * Unexpanded projection stars and unresolved SELECT aliases in `GROUP BY`, `HAVING` or
//!   `ORDER BY` prevent rewrites, including comparison-only aggregate normalization. With
//!   [`SimplifyOptions::expand_wildcards`] a star is first expanded from the schema (see
//!   [`crate::wildcard`]): a select a rewrite changed keeps the expanded column list, one no rewrite
//!   changed keeps its text, and a star whose columns are not known is declined with a typed
//!   [`Declined::code`].
//! * A dependent of type `FLOAT64`, `INTERVAL` or a non-binary collation is left alone: values that
//!   group together (`0.0` and `-0.0`, `'A'` and `'a'`) can still be told apart. When a column's
//!   type is unknown the proof assumes they cannot, and says so. Keys and declared dependencies
//!   through such a column are not used (`fd::SourceFacts::base`).
//! * A column read without its qualifier next to a join is not rewritten: only `alias.column` is
//!   attributed to a source, so the rewrite could not wrap it.
//!
//! # Premises
//!
//! Every [`AppliedRewrite`] lists its premises (the dependencies, keys, join conditions and filters of
//! the closure path), each in words. A dependency is conditional: it holds only where the data keeps
//! the promise. Nothing here reads data.
//!
//! The dependent's replacement is sound because rows that agree on the determinant agree on the
//! dependent under `IS NOT DISTINCT FROM`: the groups of `GROUP BY k, dep` and `GROUP BY k` are the
//! same sets of rows, and `MAX`/`ANY_VALUE` of values that are all equal (or all `NULL`) is that
//! value (or `NULL`).

use std::cell::RefCell;
use std::collections::BTreeSet;

use kumosql_sql::ast::*;
use kumosql_sql::printer::query_to_sql_compact;

use crate::fd::{self, FdSet, SourceFacts};
use crate::schema::{key_comparison, KeyComparison, ProverSchema, TableSchema};
use crate::util::{contains_aggregate, contains_subquery, contains_window};
use crate::verdict_reason::UnknownReasonCode;
use crate::volatile::is_aggregate_call;
use crate::wildcard::{
    declared_table_columns, expand_select_wildcards, select_output_columns, wildcard_scope,
    SourceColumns, SourceKind, WildcardError,
};

/// Which aggregate stands for a dependent column that left the `GROUP BY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Representative {
    /// `MAX` when the column's type is known to be orderable, otherwise `ANY_VALUE`.
    #[default]
    Auto,
    /// `MAX`. A column of unknown type adds an assumption (`MAX` must be defined for it); a column
    /// whose type is known not to be orderable is left alone.
    Max,
    /// `ANY_VALUE`.
    AnyValue,
}

/// What to simplify.
#[derive(Debug, Clone)]
pub struct SimplifyOptions {
    /// The aggregate for dependents that leave a `GROUP BY`.
    pub representative: Representative,
    /// Rewrite `SELECT DISTINCT k, dep` as a `GROUP BY` and drop `DISTINCT` under a unique key.
    pub distinct: bool,
    /// Drop dependent columns from window `PARTITION BY` lists.
    pub partition_by: bool,
    /// Rewrite `ANY_VALUE(x)`, `MIN(x)` and `MAX(x)` of a column the grouping determines as `MAX(x)`,
    /// a single form for proofs to compare. Not an executable simplification: `MAX` may be undefined
    /// for the column's type.
    pub canonical_aggregates: bool,
    /// The rewritten query is only compared, never run: skip the assumption that `MAX` is defined
    /// for columns of unknown type.
    pub comparison_only: bool,
    /// Expand `SELECT *`, `t.*` and `* EXCEPT/REPLACE` into the explicit columns of their source
    /// before the analysis, so the rewrite can proceed (see [`crate::wildcard`]). A source is a
    /// table the schema declares, a CTE, or a derived table whose output columns are known. A
    /// SELECT is written out in full only when a rewrite changed it; otherwise its text is kept.
    /// Off by default, and off for [`for_comparison`](Self::for_comparison): a proof compares
    /// stars as written. A wildcard whose columns are not known declines with a typed reason.
    pub expand_wildcards: bool,
}

impl Default for SimplifyOptions {
    fn default() -> Self {
        SimplifyOptions {
            representative: Representative::Auto,
            distinct: true,
            partition_by: true,
            canonical_aggregates: false,
            comparison_only: false,
            expand_wildcards: false,
        }
    }
}

impl SimplifyOptions {
    /// The options [`crate::smt`] uses to bring both sides of a comparison to one form.
    pub fn for_comparison() -> Self {
        SimplifyOptions {
            representative: Representative::Max,
            canonical_aggregates: true,
            comparison_only: true,
            expand_wildcards: false,
            ..SimplifyOptions::default()
        }
    }
}

/// The kind of a rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewriteKind {
    /// Dependent columns left a `GROUP BY`.
    GroupByDependentsRemoved,
    /// Dependent columns left a window's `PARTITION BY`.
    PartitionByDependentsRemoved,
    /// `SELECT DISTINCT k, dep` became `SELECT k, MAX(dep) ... GROUP BY k`.
    DistinctToGroupBy,
    /// `DISTINCT` removed: a unique key makes every output row distinct.
    DistinctRemovedByKey,
    /// `ANY_VALUE`/`MIN`/`MAX` of a determined column written as `MAX`.
    AggregateOverDetermined,
}

/// One rewrite and what it rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRewrite {
    /// What was done.
    pub kind: RewriteKind,
    /// `query`, `WITH name` or `subquery name`.
    pub location: String,
    /// The columns involved, in words.
    pub detail: String,
    /// The premises (dependencies, keys, joins, filters), each in words.
    pub premises: Vec<String>,
}

/// A candidate that was **not** rewritten, with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declined {
    /// Where.
    pub location: String,
    /// Why nothing was done.
    pub reason: String,
    /// The typed reason, when the cause is one a caller can act on: `missing_schema` for a
    /// wildcard over a table or CTE whose columns are not known, `unsupported_syntax` for a
    /// wildcard that is not expanded. `None` for the other declines.
    pub code: Option<UnknownReasonCode>,
}

/// The result of [`simplify_query`].
#[derive(Debug, Clone)]
pub struct Simplification {
    // Preserve the SQLX envelope outside the SQL-only AST.
    sqlx: Option<String>,
    /// The rewritten query (equal to the input when nothing applied).
    pub query: Query,
    /// Every rewrite, in the order made.
    pub applied: Vec<AppliedRewrite>,
    /// Candidates left alone, with the reason.
    pub declined: Vec<Declined>,
    /// Further assumptions a proof using the rewritten query carries.
    pub assumptions: Vec<String>,
}

impl Simplification {
    /// Whether any rewrite was made.
    pub fn changed(&self) -> bool {
        !self.applied.is_empty()
    }

    /// The rewritten query with any SQLX blocks and interpolations restored.
    pub fn sql(&self) -> String {
        self.sqlx
            .clone()
            .unwrap_or_else(|| query_to_sql_compact(&self.query))
    }

    /// Every premise of every rewrite, once.
    pub fn premises(&self) -> Vec<String> {
        crate::util::dedup(self.applied.iter().flat_map(|a| a.premises.iter().cloned()))
    }
}

/// Parse `sql` and [`simplify_query`] it.
pub fn simplify_sql(
    sql: &str,
    schema: &ProverSchema,
    opts: &SimplifyOptions,
) -> Result<Simplification, String> {
    let input = crate::sqlx::Input::new(sql)?;
    let q = kumosql_sql::parse_query(&input.sql).map_err(|e| format!("parse error: {e}"))?;
    if input.dynamic {
        return Ok(Simplification {
            query: q,
            sqlx: Some(sql.to_owned()),
            applied: vec![],
            declined: vec![Declined {
                location: "query".into(),
                reason: crate::sqlx::DYNAMIC.into(),
                code: None,
            }],
            assumptions: vec![],
        });
    }
    let bound = input.schema(schema);
    let mut result = simplify_query(&q, bound.as_ref().unwrap_or(schema), opts);
    if input.is_sqlx() {
        if input.interpolated() {
            for rewrite in &mut result.applied {
                rewrite.location = input.restore(std::mem::take(&mut rewrite.location));
                rewrite.detail = input.restore(std::mem::take(&mut rewrite.detail));
                input.restore_assumptions(&mut rewrite.premises);
            }
            for declined in &mut result.declined {
                declined.location = input.restore(std::mem::take(&mut declined.location));
                declined.reason = input.restore(std::mem::take(&mut declined.reason));
            }
            input.restore_assumptions(&mut result.assumptions);
        }
        result.sqlx = Some(if result.changed() {
            input.document(result.sql())
        } else {
            sql.to_owned()
        });
    }
    Ok(result)
}

/// Simplify `q` under the facts of `schema`. See the [module](self).
pub fn simplify_query(q: &Query, schema: &ProverSchema, opts: &SimplifyOptions) -> Simplification {
    let mut ctx = Ctx {
        schema,
        opts,
        applied: Vec::new(),
        declined: Vec::new(),
        assumptions: Vec::new(),
        ctes: Vec::new(),
    };
    let mut out = q.clone();
    let _ = ctx.query(&mut out, "query");
    Simplification {
        sqlx: None,
        query: out,
        applied: ctx.applied,
        declined: ctx.declined,
        assumptions: crate::util::dedup(ctx.assumptions),
    }
}

/// The output columns of a query and the declared tables an expansion inside it relied on.
struct Known {
    names: Vec<String>,
    tables: Vec<String>,
}

/// The output columns of a query, or why they are not known.
type Columns = Result<Known, WildcardError>;

fn not_a_wildcard_source() -> WildcardError {
    WildcardError::unsupported(
        "wildcard over a source",
        "a wildcard over UNNEST, a table function, PIVOT or another non-table source is not expanded; list the columns",
    )
}

struct Ctx<'a> {
    schema: &'a ProverSchema,
    opts: &'a SimplifyOptions,
    applied: Vec<AppliedRewrite>,
    declined: Vec<Declined>,
    assumptions: Vec<String>,
    /// Visible CTEs (names lower-case, with their output columns when known): they shadow schema
    /// tables.
    ctes: Vec<(String, Columns)>,
}

/// One select's sources and dependencies.
struct Env {
    aliases: Vec<String>,
    tables: Vec<Option<TableSchema>>,
    fds: FdSet,
}

impl Env {
    fn element(&self, e: &Expr) -> Option<String> {
        fd::column_element(e, &self.aliases)
    }

    fn type_of(&self, element: &str) -> Option<String> {
        let (alias, column) = element.split_once('.')?;
        let idx = self.aliases.iter().position(|a| a == alias)?;
        self.tables[idx].as_ref()?.base_type_of(column)
    }

    /// The type as declared, `COLLATE` included: `STRING(10) COLLATE 'und:ci'` has the base type
    /// `STRING` but does not compare by value.
    fn declared(&self, element: &str) -> Option<String> {
        let (alias, column) = element.split_once('.')?;
        let idx = self.aliases.iter().position(|a| a == alias)?;
        self.tables[idx]
            .as_ref()?
            .type_of(column)
            .map(str::to_string)
    }

    fn comparison(&self, element: &str) -> KeyComparison {
        key_comparison(element, self.declared(element).as_deref())
    }

    /// The premises under which `DISTINCT`, `GROUP BY` and `PARTITION BY` compare `elements` by
    /// value identity, or why they do not (F-01). A determinant that groups distinct values
    /// together (`'A'` and `'a'` under `und:ci`) can merge rows whose dependents differ.
    fn exact_comparison(&self, elements: &[String]) -> Result<Vec<String>, String> {
        let mut premises = Vec::new();
        for e in elements {
            match self.comparison(e) {
                KeyComparison::Exact(p) | KeyComparison::Assumed(p) => premises.push(p),
                KeyComparison::Inexact => {
                    return Err(format!(
                        "{e} groups distinct values together (FLOAT64, INTERVAL or a non-binary collation)"
                    ))
                }
            }
        }
        Ok(premises)
    }
}

/// The assumption a rewrite records when it reads a dependent column of unknown type from a group.
const UNKNOWN_DEPENDENT: &str = "dependent columns of unknown type hold values that cannot be told apart when they compare equal (no FLOAT64 0.0/-0.0, no collation)";

const ORDERABLE: &[&str] = &[
    "INT64",
    "NUMERIC",
    "BIGNUMERIC",
    "STRING",
    "BOOL",
    "DATE",
    "TIMESTAMP",
    "DATETIME",
    "TIME",
    "BYTES",
];

impl Ctx<'_> {
    /// Simplify `q` and report its output columns (as far as they are known and wildcard
    /// expansion is on). A wildcard expanded inside it counts: the columns are those of the
    /// expanded select, even when its text was restored afterwards.
    fn query(&mut self, q: &mut Query, label: &str) -> Columns {
        let before = self.ctes.len();
        if let Some(with) = &mut q.with {
            for cte in &mut with.ctes {
                let name = cte.name.value.to_lowercase();
                let columns = self.query(&mut cte.query, &format!("WITH {}", cte.name.value));
                self.ctes.push((name, columns));
            }
        }
        let order = q.order_by.clone();
        let columns = self.set_expr(&mut q.body, &order, label);
        self.ctes.truncate(before);
        if q.pipes.is_empty() {
            columns
        } else {
            Err(WildcardError::unsupported(
                label,
                "pipe operators change the output columns",
            ))
        }
    }

    fn set_expr(&mut self, body: &mut SetExpr, order: &[OrderByExpr], label: &str) -> Columns {
        match body {
            SetExpr::Select(s) => self.select(s, order, label),
            SetExpr::Query(q) => self.query(q, label),
            SetExpr::SetOperation { left, right, .. } => {
                // The columns of a set operation are its left side's.
                let columns = self.set_expr(left, &[], label);
                let _ = self.set_expr(right, &[], label);
                columns
            }
            SetExpr::From(_) => Err(WildcardError::unsupported(
                label,
                "a FROM query has no known output columns",
            )),
        }
    }

    /// Simplify the subqueries of a source. The columns are those of a derived table.
    fn factor(&mut self, f: &mut TableFactor) -> Columns {
        match f {
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let label = match alias {
                    Some(a) => format!("subquery {}", a.value),
                    None => "subquery".to_string(),
                };
                self.query(subquery, &label)
            }
            TableFactor::NestedJoin { table, .. } => {
                let _ = self.factor(&mut table.relation);
                for j in &mut table.joins {
                    let _ = self.factor(&mut j.relation);
                }
                Err(not_a_wildcard_source())
            }
            _ => Err(not_a_wildcard_source()),
        }
    }

    fn decline(&mut self, location: &str, reason: impl Into<String>) {
        self.declined.push(Declined {
            location: location.to_string(),
            reason: reason.into(),
            code: None,
        });
    }

    /// The columns a wildcard over source `index` of a select stands for, and the tables whose
    /// declared columns it reads (recorded in `tables`).
    fn source_columns(
        &self,
        index: usize,
        factor: &TableFactor,
        derived: &[Columns],
        tables: &RefCell<Vec<String>>,
    ) -> Result<SourceColumns, WildcardError> {
        match factor {
            TableFactor::Table {
                name, system_time, ..
            } => {
                let parts = name.parts();
                if parts.len() == 1 {
                    let key = parts[0].to_lowercase();
                    if let Some((_, columns)) = self.ctes.iter().rev().find(|(n, _)| *n == key) {
                        let label = parts[0].to_string();
                        return match columns {
                            Ok(known) => {
                                tables.borrow_mut().extend(known.tables.iter().cloned());
                                Ok(SourceColumns {
                                    kind: SourceKind::Cte,
                                    label,
                                    columns: known.names.clone(),
                                })
                            }
                            Err(e) => Err(e.because_of(
                                &wildcard_scope(SourceKind::Cte, &label),
                                &format!("the columns of CTE '{label}' are not known"),
                            )),
                        };
                    }
                }
                let table = name.dotted();
                if system_time.is_some() {
                    return Err(WildcardError::unsupported(
                        &wildcard_scope(SourceKind::Table, &table),
                        format!("a wildcard over a FOR SYSTEM_TIME AS OF read of table '{table}' is not expanded: the table may have had other columns then"),
                    ));
                }
                let found =
                    declared_table_columns(Some(self.schema), name).or_else(|e| {
                        match self.schema.table(&table) {
                            Some(t) if !t.columns.is_empty() => Ok(SourceColumns {
                                kind: SourceKind::Table,
                                label: table.clone(),
                                columns: t.columns.clone(),
                            }),
                            _ => Err(e),
                        }
                    })?;
                tables.borrow_mut().push(found.label.clone());
                Ok(found)
            }
            TableFactor::Derived { alias, .. } => {
                let label = alias
                    .as_ref()
                    .map_or_else(|| "subquery".to_string(), |a| a.value.clone());
                match derived.get(index) {
                    Some(Ok(known)) => {
                        tables.borrow_mut().extend(known.tables.iter().cloned());
                        Ok(SourceColumns {
                            kind: SourceKind::Subquery,
                            label,
                            columns: known.names.clone(),
                        })
                    }
                    Some(Err(e)) => Err(e.because_of(
                        &wildcard_scope(SourceKind::Subquery, &label),
                        &format!("the columns of subquery '{label}' are not known"),
                    )),
                    None => Err(not_a_wildcard_source()),
                }
            }
            _ => Err(not_a_wildcard_source()),
        }
    }

    fn sources(&self, f: &TableFactor, out: &mut Vec<(SourceFacts, Option<TableSchema>)>) {
        match f {
            TableFactor::Table {
                name,
                alias,
                system_time,
                ..
            } => {
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| name.base_name().to_lowercase());
                let parts = name.parts();
                let shadowed = parts.len() == 1
                    && self.ctes.iter().any(|(n, _)| *n == parts[0].to_lowercase());
                // A snapshot need not meet the declarations about the current table.
                let table = if shadowed || system_time.is_some() {
                    None
                } else {
                    self.schema.table(&name.dotted()).cloned()
                };
                let facts = SourceFacts::base(alias, name.dotted(), table.as_ref());
                out.push((facts, table));
            }
            TableFactor::Derived { alias, .. } => out.push((
                SourceFacts {
                    alias: alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    label: "subquery".into(),
                    ..SourceFacts::default()
                },
                None,
            )),
            TableFactor::NestedJoin { table, .. } => {
                self.sources(&table.relation, out);
                for j in &table.joins {
                    self.sources(&j.relation, out);
                }
            }
            other => {
                let alias = match other {
                    TableFactor::Unnest { alias, .. }
                    | TableFactor::TableFunction { alias, .. }
                    | TableFactor::Pivot { alias, .. }
                    | TableFactor::Unpivot { alias, .. }
                    | TableFactor::MatchRecognize { alias, .. }
                    | TableFactor::Align { alias, .. } => alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                out.push((
                    SourceFacts {
                        alias,
                        opaque: true,
                        ..SourceFacts::default()
                    },
                    None,
                ));
            }
        }
    }

    fn env(&self, s: &Select) -> Env {
        let mut flat: Vec<(SourceFacts, Option<TableSchema>)> = Vec::new();
        for t in &s.from {
            self.sources(&t.relation, &mut flat);
            for j in &t.joins {
                self.sources(&j.relation, &mut flat);
            }
        }
        let layout = fd::from_layout(s);
        let usable = layout.len() == flat.len();
        let mut facts = Vec::new();
        let mut aliases = Vec::new();
        let mut tables = Vec::new();
        for (i, (mut f, t)) in flat.into_iter().enumerate() {
            if usable {
                let (kind, on, null_supplied, opaque) = layout[i].clone();
                f.join_kind = kind;
                f.on = on;
                f.null_supplied = null_supplied;
                f.opaque = f.opaque || opaque;
            } else {
                f.opaque = true;
            }
            aliases.push(f.alias.clone());
            tables.push(t);
            facts.push(f);
        }
        // a repeated alias makes every column reference ambiguous
        let distinct: BTreeSet<&String> = aliases.iter().collect();
        let fds = if distinct.len() == aliases.len() {
            fd::select_rules(s, &facts)
        } else {
            FdSet::new()
        };
        Env {
            aliases,
            tables,
            fds,
        }
    }

    fn select(&mut self, s: &mut Select, order: &[OrderByExpr], label: &str) -> Columns {
        let mut derived: Vec<Columns> = Vec::new();
        for t in &mut s.from {
            derived.push(self.factor(&mut t.relation));
            for j in &mut t.joins {
                derived.push(self.factor(&mut j.relation));
            }
        }
        // Expand the wildcards first, so the analysis sees explicit columns. A select that no
        // rewrite then changes gets its own projection back.
        let original = self.opts.expand_wildcards.then(|| s.projection.clone());
        let tables = RefCell::new(Vec::new());
        let mut expanded = false;
        let mut unexpanded: Option<WildcardError> = None;
        if original.is_some() {
            match expand_select_wildcards(s, &|i, f| self.source_columns(i, f, &derived, &tables)) {
                Ok(done) => expanded = done,
                Err(e) => unexpanded = Some(e),
            }
        }
        let tables = crate::util::dedup(tables.into_inner());
        let columns = match (&original, &unexpanded) {
            (None, _) => Err(WildcardError::unsupported(
                label,
                "wildcard expansion is off",
            )),
            (Some(_), Some(e)) => Err(e.clone()),
            (Some(_), None) => select_output_columns(s, label).map(|names| Known {
                names,
                tables: tables.clone(),
            }),
        };
        let before = self.applied.len();
        self.select_passes(s, order, label, unexpanded.as_ref());
        if let Some(original) = original {
            if expanded {
                if self.applied.len() == before {
                    s.projection = original;
                } else {
                    for table in tables {
                        self.assumptions.push(format!(
                            "SELECT * over table {table} stands for the columns the schema declares for it, in that order: the schema lists every column of {table}"
                        ));
                    }
                }
            }
        }
        columns
    }

    fn select_passes(
        &mut self,
        s: &mut Select,
        order: &[OrderByExpr],
        label: &str,
        unexpanded: Option<&WildcardError>,
    ) {
        let env = self.env(s);
        if env.fds.is_empty() {
            return;
        }
        if let Some(error) = unexpanded {
            self.declined.push(Declined {
                location: label.to_string(),
                reason: format!(
                    "the projection contains a wildcard that is not expanded: {}",
                    error.text
                ),
                code: Some(error.reason.code),
            });
            return;
        }
        if let Some(why) = Self::binding_blocker(s, order) {
            self.decline(label, why);
            return;
        }
        self.group_by(s, order, &env, label);
        if self.opts.distinct {
            self.distinct(s, order, &env, label);
        }
        if self.opts.partition_by {
            self.partition_by(s, &env, label);
        }
        if self.opts.canonical_aggregates {
            self.canonical_aggregates(s, &env, label);
        }
    }

    /// Check the original SELECT once, before any pass introduces aggregate aliases.
    /// An ordinal can resolve even when a later star still projects a dropped key.
    /// SELECT expressions themselves read inputs, but GROUP BY, HAVING and ORDER BY
    /// can read output aliases, including inside a larger expression.
    fn binding_blocker(s: &Select, order: &[OrderByExpr]) -> Option<&'static str> {
        if s.projection.iter().any(SelectItem::is_star) {
            return Some("the projection contains an unexpanded wildcard");
        }
        if order.iter().any(|o| contains_subquery(&o.expr)) {
            return Some("an ORDER BY subquery may read a grouping column");
        }
        let shadowed = |expr: &Expr| {
            let mut found = false;
            crate::util::visit_shallow(expr, &mut |e| found |= fd::shadows_input(e, s));
            found
        };
        if let Some(GroupBy::Items(items)) = &s.group_by {
            if items
                .iter()
                .any(|item| matches!(item, GroupByItem::Expr(e) if shadowed(e)))
            {
                return Some("GROUP BY may refer to a shadowing SELECT alias");
            }
        }
        if s.having.as_ref().is_some_and(shadowed) {
            return Some("HAVING may refer to a shadowing SELECT alias");
        }
        if order.iter().any(|o| shadowed(&o.expr)) {
            return Some("ORDER BY may refer to a shadowing SELECT alias");
        }
        None
    }

    /// Why a select cannot have a grouping column replaced by an aggregate, if it cannot.
    fn grouping_blocker(s: &Select) -> Option<&'static str> {
        if s.qualify.is_some() || !s.window.is_empty() {
            return Some("the select has QUALIFY or named windows");
        }
        let exprs = s
            .projection
            .iter()
            .filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
            .chain(s.having.iter());
        for e in exprs {
            if contains_window(e) {
                return Some("a window function is computed over the grouped rows");
            }
            if contains_subquery(e) {
                return Some("a subquery in the projection or HAVING may read the grouping column");
            }
        }
        None
    }

    /// The type and representative aggregate of a column that leaves the grouping.
    fn representative(&mut self, env: &Env, element: &str) -> Result<&'static str, String> {
        let ty = env.type_of(element);
        match env.comparison(element) {
            KeyComparison::Inexact => {
                return Err(format!(
                    "{element} is FLOAT64, INTERVAL or collated: values that group together (0.0 and -0.0, 'A' and 'a') can still be told apart"
                ))
            }
            KeyComparison::Assumed(_) => self.assumptions.push(UNKNOWN_DEPENDENT.to_string()),
            KeyComparison::Exact(_) => {}
        }
        let orderable = ty.as_deref().is_some_and(|t| ORDERABLE.contains(&t));
        match (self.opts.representative, ty.as_deref()) {
            (Representative::AnyValue, _) => Ok("ANY_VALUE"),
            (Representative::Auto, _) if orderable => Ok("MAX"),
            (Representative::Auto, _) => Ok("ANY_VALUE"),
            (Representative::Max, _) if orderable => Ok("MAX"),
            (Representative::Max, Some(t)) => {
                Err(format!("MAX is not defined for the type {t} of {element}"))
            }
            (Representative::Max, None) => {
                if !self.opts.comparison_only {
                    self.assumptions
                        .push(format!("MAX is defined for the type of {element}"));
                }
                Ok("MAX")
            }
        }
    }

    fn group_by(&mut self, s: &mut Select, order: &[OrderByExpr], env: &Env, label: &str) {
        let Some(GroupBy::Items(items)) = &s.group_by else {
            return;
        };
        let mut exprs: Vec<Expr> = Vec::new();
        for item in items {
            match item {
                GroupByItem::Expr(e) => {
                    let Some(resolved) = fd::grouping_expr(e, s) else {
                        self.decline(label, "GROUP BY alias or ordinal cannot be bound safely");
                        return;
                    };
                    exprs.push(resolved.clone());
                }
                _ => {
                    self.decline(label, "GROUP BY uses ROLLUP, CUBE or GROUPING SETS");
                    return;
                }
            }
        }
        if exprs.len() < 2 {
            return;
        }
        let elems: Vec<Option<String>> = exprs.iter().map(|e| env.element(e)).collect();
        let mut kept: Vec<usize> = (0..exprs.len()).collect();
        let mut dropped: Vec<(usize, Vec<String>)> = Vec::new();
        for i in (0..exprs.len()).rev() {
            let Some(el) = &elems[i] else { continue };
            if kept.len() == 1 {
                // never a GROUP BY with no column: that is a global aggregate
                break;
            }
            let rest: Vec<String> = kept
                .iter()
                .filter(|&&j| j != i)
                .filter_map(|&j| elems[j].clone())
                .collect();
            let closure = env.fds.closure(rest);
            if closure.contains(el) {
                dropped.push((i, closure.explain(std::slice::from_ref(el))));
                kept.retain(|&j| j != i);
            }
        }
        if dropped.is_empty() {
            return;
        }
        if let Some(why) = Self::grouping_blocker(s) {
            self.decline(label, format!("GROUP BY left alone: {why}"));
            return;
        }
        let determinant: Vec<String> = kept.iter().filter_map(|&j| elems[j].clone()).collect();
        let comparison = match env.exact_comparison(&determinant) {
            Ok(p) => p,
            Err(why) => {
                self.decline(label, format!("GROUP BY left alone: {why}"));
                return;
            }
        };
        // a dropped column that another kept item names too needs no stand-in
        let kept_elements: BTreeSet<&String> =
            kept.iter().filter_map(|&j| elems[j].as_ref()).collect();
        let mut targets: Vec<(String, Expr, &'static str)> = Vec::new();
        for (i, _) in &dropped {
            let el = elems[*i].clone().unwrap_or_default();
            if kept_elements.contains(&el) || targets.iter().any(|(t, _, _)| *t == el) {
                continue;
            }
            match self.representative(env, &el) {
                Ok(agg) => targets.push((el, exprs[*i].clone(), agg)),
                Err(why) => {
                    self.decline(label, format!("GROUP BY left alone: {why}"));
                    return;
                }
            }
        }
        if let Err(why) = order_by_allows(order, s, &targets, env) {
            self.decline(label, format!("GROUP BY left alone: {why}"));
            return;
        }
        // Preserve positions: emitting a projected integer here would bind it again
        // as an ordinal. A retained position must not become an aggregate either.
        for &j in &kept {
            if matches!(&items[j], GroupByItem::Expr(e) if matches!(e.unnested(), Expr::Literal(Literal::Int(_))))
            {
                let mut affected = false;
                crate::util::visit_shallow(&exprs[j], &mut |e| {
                    if let Some(el) = env.element(e) {
                        affected |= targets.iter().any(|(target, _, _)| *target == el);
                    }
                });
                if affected {
                    self.decline(label, "GROUP BY ordinal would refer to an aggregate");
                    return;
                }
            }
        }
        let retained = kept.iter().map(|&j| items[j].clone()).collect();
        apply_targets(s, &targets, env);
        s.group_by = Some(GroupBy::Items(retained));
        let names: Vec<String> = dropped
            .iter()
            .filter_map(|(i, _)| elems[*i].clone())
            .collect();
        let premises =
            crate::util::dedup(dropped.into_iter().flat_map(|(_, p)| p).chain(comparison));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::GroupByDependentsRemoved,
            location: label.to_string(),
            detail: format!(
                "GROUP BY lost {} (determined by the other grouping columns)",
                names.join(", ")
            ),
            premises,
        });
    }

    fn distinct(&mut self, s: &mut Select, order: &[OrderByExpr], env: &Env, label: &str) {
        if !s.distinct || s.group_by.is_some() || s.having.is_some() || s.qualify.is_some() {
            return;
        }
        let mut exprs: Vec<Expr> = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. }
                    if env.element(expr).is_some() && !contains_aggregate(expr) =>
                {
                    exprs.push(expr.clone());
                }
                _ => return,
            }
        }
        let elems: Vec<String> = exprs.iter().filter_map(|e| env.element(e)).collect();
        if elems.is_empty() || elems.iter().collect::<BTreeSet<_>>().len() != elems.len() {
            return;
        }
        // a key: the projected columns determine every source through a unique key. DISTINCT
        // compares them under their collation or float classes, which neither a key nor a
        // dependency bounds (F-01). A column of an exact type may reach the key; one whose type
        // does not say may too, under a recorded premise that it compares by exact value; one
        // that groups distinct values together (FLOAT64, a non-binary collation) may not. The
        // exact columns are tried alone first, so a premise is recorded only when it is needed.
        let mut exact: Vec<(String, String)> = Vec::new();
        let mut assumed: Vec<(String, String)> = Vec::new();
        for e in &elems {
            match env.comparison(e) {
                KeyComparison::Exact(p) => exact.push((e.clone(), p)),
                KeyComparison::Assumed(p) => assumed.push((e.clone(), p)),
                KeyComparison::Inexact => {}
            }
        }
        let determines = |columns: Vec<String>| {
            let closure = env.fds.closure(columns);
            let all = !env.aliases.is_empty()
                && env
                    .aliases
                    .iter()
                    .all(|a| !a.is_empty() && closure.determines_source(a));
            all.then_some(closure)
        };
        let found = determines(exact.iter().map(|(e, _)| e.clone()).collect())
            .map(|c| (c, exact.clone()))
            .or_else(|| {
                let both: Vec<(String, String)> =
                    exact.iter().chain(assumed.iter()).cloned().collect();
                determines(both.iter().map(|(e, _)| e.clone()).collect()).map(|c| (c, both))
            });
        if let Some((closure, used)) = found {
            let goals: Vec<String> = env.aliases.iter().map(|a| format!("{a}.*")).collect();
            s.distinct = false;
            let mut premises = closure.explain(&goals);
            premises.extend(used.into_iter().map(|(_, p)| p));
            self.applied.push(AppliedRewrite {
                kind: RewriteKind::DistinctRemovedByKey,
                location: label.to_string(),
                detail: "DISTINCT removed: the selected columns determine a unique key of every source, so no two rows are equal".into(),
                premises,
            });
            return;
        }
        // dependent columns: DISTINCT k, dep == GROUP BY k with a representative of dep
        let mut kept: Vec<usize> = (0..elems.len()).collect();
        let mut dropped: Vec<(usize, Vec<String>)> = Vec::new();
        for i in (0..elems.len()).rev() {
            if kept.len() == 1 {
                break;
            }
            let rest: Vec<String> = kept
                .iter()
                .filter(|&&j| j != i)
                .map(|&j| elems[j].clone())
                .collect();
            let c = env.fds.closure(rest);
            if c.contains(&elems[i]) {
                dropped.push((i, c.explain(std::slice::from_ref(&elems[i]))));
                kept.retain(|&j| j != i);
            }
        }
        if dropped.is_empty() {
            return;
        }
        if let Some(why) = Self::grouping_blocker(s) {
            self.decline(label, format!("DISTINCT left alone: {why}"));
            return;
        }
        let determinant: Vec<String> = kept.iter().map(|&j| elems[j].clone()).collect();
        let comparison = match env.exact_comparison(&determinant) {
            Ok(p) => p,
            Err(why) => {
                self.decline(label, format!("DISTINCT left alone: {why}"));
                return;
            }
        };
        let mut targets: Vec<(String, Expr, &'static str)> = Vec::new();
        for (i, _) in &dropped {
            match self.representative(env, &elems[*i]) {
                Ok(agg) => targets.push((elems[*i].clone(), exprs[*i].clone(), agg)),
                Err(why) => {
                    self.decline(label, format!("DISTINCT left alone: {why}"));
                    return;
                }
            }
        }
        if let Err(why) = order_by_allows(order, s, &targets, env) {
            self.decline(label, format!("DISTINCT left alone: {why}"));
            return;
        }
        if kept.iter().any(|&j| fd::shadows_input(&exprs[j], s)) {
            self.decline(label, "DISTINCT would group by a shadowing SELECT alias");
            return;
        }
        apply_targets(s, &targets, env);
        s.distinct = false;
        s.group_by = Some(GroupBy::Items(
            kept.iter()
                .map(|&j| GroupByItem::Expr(exprs[j].clone()))
                .collect(),
        ));
        let names: Vec<String> = dropped.iter().map(|(i, _)| elems[*i].clone()).collect();
        let premises =
            crate::util::dedup(dropped.into_iter().flat_map(|(_, p)| p).chain(comparison));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::DistinctToGroupBy,
            location: label.to_string(),
            detail: format!(
                "DISTINCT over a determinant and {} became a GROUP BY of the determinant (a dependency is not a key: duplicate rows collapse exactly as before)",
                names.join(", ")
            ),
            premises,
        });
    }

    fn partition_by(&mut self, s: &mut Select, env: &Env, label: &str) {
        // windows see the grouped rows when the select aggregates: leave those alone
        if s.group_by.is_some()
            || s.projection
                .iter()
                .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)))
            || !s.window.is_empty()
        {
            return;
        }
        let mut notes: Vec<(String, Vec<String>)> = Vec::new();
        let mut visit = |e: &mut Expr| {
            let Expr::Function(func) = e else { return };
            let Some(WindowType::Spec(spec)) = &mut func.over else {
                return;
            };
            if spec.partition_by.len() < 2
                && !spec.partition_by.iter().any(|p| env.element(p).is_some())
            {
                return;
            }
            let elems: Vec<Option<String>> =
                spec.partition_by.iter().map(|p| env.element(p)).collect();
            let mut kept: Vec<usize> = (0..elems.len()).collect();
            let mut removed: Vec<(usize, Vec<String>)> = Vec::new();
            for i in (0..elems.len()).rev() {
                let Some(el) = &elems[i] else { continue };
                let rest: Vec<String> = kept
                    .iter()
                    .filter(|&&j| j != i)
                    .filter_map(|&j| elems[j].clone())
                    .collect();
                let closure = env.fds.closure(rest);
                if closure.contains(el) {
                    removed.push((i, closure.explain(std::slice::from_ref(el))));
                    kept.retain(|&j| j != i);
                }
            }
            if removed.is_empty() {
                return;
            }
            let determinant: Vec<String> = kept.iter().filter_map(|&j| elems[j].clone()).collect();
            let Ok(comparison) = env.exact_comparison(&determinant) else {
                return;
            };
            let new: Vec<Expr> = kept.iter().map(|&j| spec.partition_by[j].clone()).collect();
            spec.partition_by = new;
            for (i, mut p) in removed {
                p.extend(comparison.iter().cloned());
                notes.push((elems[i].clone().unwrap_or_default(), p));
            }
        };
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr_mut(expr, false, &mut visit);
            }
        }
        if let Some(q) = &mut s.qualify {
            walk_expr_mut(q, false, &mut visit);
        }
        if notes.is_empty() {
            return;
        }
        let names: Vec<String> = notes.iter().map(|(n, _)| n.clone()).collect();
        let premises = crate::util::dedup(notes.into_iter().flat_map(|(_, p)| p));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::PartitionByDependentsRemoved,
            location: label.to_string(),
            detail: format!(
                "PARTITION BY lost {} (rows with equal remaining columns are in the same partition either way)",
                names.join(", ")
            ),
            premises,
        });
    }

    fn canonical_aggregates(&mut self, s: &mut Select, env: &Env, label: &str) {
        let group: Vec<String> = match &s.group_by {
            None => Vec::new(),
            Some(GroupBy::Items(items)) => {
                let mut out = Vec::new();
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => {
                            let Some(e) = fd::grouping_expr(e, s) else {
                                return;
                            };
                            if let Some(el) = env.element(e) {
                                out.push(el);
                            }
                        }
                        _ => return,
                    }
                }
                out
            }
            Some(GroupBy::All) => return,
        };
        if s.qualify.is_some() {
            return;
        }
        // The rows of a group agree on a determined column only when the grouping compares by
        // value: under und:ci ('A', 1) and ('a', 2) are one group of k although k -> x (F-01).
        let Ok(comparison) = env.exact_comparison(&group) else {
            return;
        };
        let closure = env.fds.closure(group);
        let mut notes: Vec<(String, Vec<String>)> = Vec::new();
        let mut untyped = false;
        let mut visit = |e: &mut Expr| {
            let Expr::Function(func) = e else { return };
            if !is_aggregate_call(func) {
                return;
            }
            let name = func.upper_name();
            if !matches!(name.as_str(), "ANY_VALUE" | "MIN" | "MAX")
                || func.distinct
                || func.null_treatment.is_some()
                || func.having.is_some()
                || !func.order_by.is_empty()
                || func.limit.is_some()
                || func.args.len() != 1
            {
                return;
            }
            let Some(FunctionArg::Expr(arg)) = func.args.first() else {
                return;
            };
            let Some(el) = env.element(arg) else { return };
            if !closure.contains(&el) {
                return;
            }
            // as for a dependent leaving a GROUP BY: 0.0 and -0.0 ('A' and 'a' under und:ci)
            // compare equal but differ
            let assumed = match env.comparison(&el) {
                KeyComparison::Inexact => return,
                KeyComparison::Assumed(_) => true,
                KeyComparison::Exact(_) => false,
            };
            if name != "MAX" {
                untyped |= assumed;
                notes.push((el.clone(), closure.explain(std::slice::from_ref(&el))));
                func.name = ObjectName::new(["MAX"]);
            }
        };
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr_mut(expr, false, &mut visit);
            }
        }
        if let Some(h) = &mut s.having {
            walk_expr_mut(h, false, &mut visit);
        }
        if notes.is_empty() {
            return;
        }
        if untyped {
            self.assumptions.push(UNKNOWN_DEPENDENT.to_string());
        }
        let names: Vec<String> = notes.iter().map(|(n, _)| n.clone()).collect();
        let premises = crate::util::dedup(notes.into_iter().flat_map(|(_, p)| p).chain(comparison));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::AggregateOverDetermined,
            location: label.to_string(),
            detail: format!(
                "ANY_VALUE/MIN/MAX of {} is the one value of the group, written as MAX",
                names.join(", ")
            ),
            premises,
        });
    }
}

/// The text of a column reference's last part, in the spelling the query used.
fn column_name(e: &Expr) -> Option<Ident> {
    match e.unnested() {
        Expr::Identifier(i) => Some(i.clone()),
        Expr::CompoundIdentifier(p) => p.last().cloned(),
        _ => None,
    }
}

/// Whether the query's `ORDER BY` still means the same once `targets` become aggregates: an item that
/// names a target is fine only as the bare output name of the projection item that is that column.
fn order_by_allows(
    order: &[OrderByExpr],
    s: &Select,
    targets: &[(String, Expr, &'static str)],
    env: &Env,
) -> Result<(), String> {
    if let Some(reference) = unresolved_target(order, s, targets, env) {
        return Err(format!(
            "{reference} may read a dependent column but does not name it as alias.column, so it cannot be rewritten"
        ));
    }
    let names: BTreeSet<&String> = targets.iter().map(|(el, _, _)| el).collect();
    for o in order {
        let mut mentioned = false;
        crate::util::visit_shallow(&o.expr, &mut |x| {
            if let Some(el) = env.element(x) {
                if names.contains(&el) {
                    mentioned = true;
                }
            }
        });
        if !mentioned {
            continue;
        }
        let Expr::Identifier(id) = o.expr.unnested() else {
            return Err(
                "ORDER BY reads a dependent column in an expression that cannot be rewritten"
                    .into(),
            );
        };
        let is_output_name = s.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, alias } => {
                env.element(expr).is_some_and(|el| names.contains(&el))
                    && alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| column_name(expr).map(|c| c.value))
                        .is_some_and(|n| n.eq_ignore_ascii_case(&id.value))
            }
            _ => false,
        });
        if !is_output_name {
            return Err("ORDER BY reads a dependent column that the projection does not expose under that name".into());
        }
    }
    Ok(())
}

/// A reference outside aggregate calls that may read a target column without resolving to it: with
/// a join, a column written without its alias (`name` for `c.name`), or a path through the column
/// (`b.f`, `t.b.f`). `apply_targets` rewrites only references that resolve, so the rewritten
/// select would read such a column outside its `GROUP BY`. A bare `ORDER BY` name of an output
/// column reads the output, which keeps its name.
fn unresolved_target(
    order: &[OrderByExpr],
    s: &Select,
    targets: &[(String, Expr, &'static str)],
    env: &Env,
) -> Option<String> {
    fn scan(e: &Expr, columns: &BTreeSet<String>, env: &Env, found: &mut Option<String>) {
        match e {
            Expr::Function(f) if is_aggregate_call(f) => {}
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts: Vec<String> = match e {
                    Expr::Identifier(i) => vec![i.value.to_lowercase()],
                    Expr::CompoundIdentifier(p) => {
                        p.iter().map(|i| i.value.to_lowercase()).collect()
                    }
                    _ => Vec::new(),
                };
                if env.element(e).is_none() && parts.iter().any(|p| columns.contains(p)) {
                    found.get_or_insert_with(|| parts.join("."));
                }
            }
            other => {
                for child in crate::util::children(other) {
                    scan(child, columns, env, found);
                }
            }
        }
    }
    let columns: BTreeSet<String> = targets
        .iter()
        .filter_map(|(el, _, _)| el.split_once('.').map(|(_, c)| c.to_string()))
        .collect();
    let outputs: BTreeSet<String> = s
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { expr, alias } => alias.clone().or_else(|| column_name(expr)),
            _ => None,
        })
        .map(|n| n.value.to_lowercase())
        .collect();
    let mut found = None;
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            scan(expr, &columns, env, &mut found);
        }
    }
    if let Some(h) = &s.having {
        scan(h, &columns, env, &mut found);
    }
    for o in order {
        match o.expr.unnested() {
            Expr::Identifier(id) if outputs.contains(&id.value.to_lowercase()) => {}
            e => scan(e, &columns, env, &mut found),
        }
    }
    found
}

/// Replace the target columns outside aggregate calls by `AGG(col)` in the projection and `HAVING`,
/// keeping output names.
fn apply_targets(s: &mut Select, targets: &[(String, Expr, &'static str)], env: &Env) {
    let agg_of = |el: &str, col: &Expr| -> Option<Expr> {
        targets
            .iter()
            .find(|(t, _, _)| t == el)
            .map(|(_, _, agg)| Expr::Function(Box::new(Function::new(agg, vec![col.clone()]))))
    };
    for item in &mut s.projection {
        let SelectItem::Expr { expr, alias } = item else {
            continue;
        };
        // a bare dependent column keeps its output name
        if let Some(el) = env.element(expr) {
            if let Some(replacement) = agg_of(&el, expr) {
                if alias.is_none() {
                    *alias = column_name(expr);
                }
                *expr = replacement;
                continue;
            }
        }
        rewrite_outside_aggregates(expr, env, &agg_of);
    }
    if let Some(h) = &mut s.having {
        rewrite_outside_aggregates(h, env, &agg_of);
    }
}

fn rewrite_outside_aggregates(
    e: &mut Expr,
    env: &Env,
    agg_of: &dyn Fn(&str, &Expr) -> Option<Expr>,
) {
    // shield aggregate calls (their arguments are already aggregated), rewrite, then restore
    let mut shelf: Vec<Expr> = Vec::new();
    walk_expr_mut(e, false, &mut |x| {
        if matches!(x, Expr::Function(f) if is_aggregate_call(f)) {
            let id = format!("__kumosql_aggregate_{}", shelf.len());
            shelf.push(std::mem::replace(x, Expr::Identifier(Ident::new(id))));
        }
    });
    walk_expr_mut(e, false, &mut |x| {
        if let Some(el) = env.element(x) {
            if let Some(replacement) = agg_of(&el, x) {
                *x = replacement;
            }
        }
    });
    walk_expr_mut(e, false, &mut |x| {
        if let Expr::Identifier(i) = x {
            if let Some(n) = i
                .value
                .strip_prefix("__kumosql_aggregate_")
                .and_then(|n| n.parse::<usize>().ok())
            {
                *x = shelf[n].clone();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fd::FunctionalDependency;

    fn schema() -> ProverSchema {
        ProverSchema::new()
            .with_table(
                "t",
                TableSchema::new(["a", "b", "c"])
                    .with_types([("a", "INT64")])
                    .with_functional_dependency(FunctionalDependency::new(["a"], ["b"])),
            )
            .with_table(
                "u",
                TableSchema::new(["id", "x", "y"])
                    .with_types([("id", "INT64")])
                    .with_unique_key(["id"])
                    .with_not_null(["id"]),
            )
    }

    fn simplify(sql: &str) -> Simplification {
        simplify_sql(sql, &schema(), &SimplifyOptions::default()).unwrap()
    }

    #[test]
    fn group_by_dependent_becomes_an_aggregate_with_the_same_name() {
        let r = simplify("SELECT a, b, COUNT(*) AS n FROM t GROUP BY a, b");
        assert_eq!(
            r.sql(),
            "SELECT a, ANY_VALUE(b) AS b, COUNT(*) AS n FROM t GROUP BY a",
            "{:?}",
            r.declined
        );
        assert_eq!(r.applied[0].kind, RewriteKind::GroupByDependentsRemoved);
        assert!(r.applied[0].premises[0].contains("(a) -> (b) in t"));
    }

    #[test]
    fn typed_columns_use_max_and_float_is_refused() {
        let mut s = schema();
        s.table_mut("t")
            .unwrap()
            .types
            .insert("b".into(), "STRING".into());
        let r = simplify_sql(
            "SELECT a, b FROM t GROUP BY a, b",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert_eq!(r.sql(), "SELECT a, MAX(b) AS b FROM t GROUP BY a");
        s.table_mut("t")
            .unwrap()
            .types
            .insert("b".into(), "FLOAT64".into());
        let r = simplify_sql(
            "SELECT a, b FROM t GROUP BY a, b",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert!(!r.changed());
        assert!(r.declined[0].reason.contains("FLOAT64"));
    }

    #[test]
    fn the_dependency_must_run_from_the_remaining_columns() {
        // b -> a is not declared
        assert!(
            !simplify("SELECT b, a FROM t GROUP BY b, a")
                .applied
                .is_empty(),
            "a -> b still drops b"
        );
        let r = simplify("SELECT b, c FROM t GROUP BY b, c");
        assert!(!r.changed());
        // a partial determinant never fires
        let s = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["a", "k", "b"])
                .with_functional_dependency(FunctionalDependency::new(["a", "k"], ["b"])),
        );
        let r = simplify_sql(
            "SELECT a, b FROM t GROUP BY a, b",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert!(!r.changed());
        let r = simplify_sql(
            "SELECT a, k, b FROM t GROUP BY a, k, b",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert!(r.changed());
    }

    #[test]
    fn aggregate_arguments_and_having_are_handled() {
        let r = simplify("SELECT a, b FROM t GROUP BY a, b HAVING b > 1");
        assert_eq!(
            r.sql(),
            "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a HAVING ANY_VALUE(b) > 1"
        );
        let r = simplify("SELECT a, SUM(b) AS s, b + 1 AS b1 FROM t GROUP BY a, b");
        assert_eq!(
            r.sql(),
            "SELECT a, SUM(b) AS s, ANY_VALUE(b) + 1 AS b1 FROM t GROUP BY a"
        );
    }

    #[test]
    fn order_by_on_a_dependent_is_kept_only_under_its_output_name() {
        let r = simplify("SELECT a, b FROM t GROUP BY a, b ORDER BY b");
        assert!(r.changed(), "{:?}", r.declined);
        let r = simplify("SELECT a, b FROM t GROUP BY a, b ORDER BY t.b");
        assert!(!r.changed());
        assert!(r.declined[0].reason.contains("ORDER BY"));
    }

    #[test]
    fn group_by_never_loses_its_last_column() {
        let s = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["a", "b"]).with_types([("a", "INT64"), ("b", "INT64")]),
        );
        let r = simplify_sql(
            "SELECT a, COUNT(*) AS n FROM t WHERE a = 1 GROUP BY a",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert!(!r.changed(), "a lone grouping column stays: {}", r.sql());
        let r = simplify_sql(
            "SELECT a, b, COUNT(*) AS n FROM t WHERE a = 1 AND b = 2 GROUP BY a, b",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert_eq!(
            r.sql(),
            "SELECT a, MAX(b) AS b, COUNT(*) AS n FROM t WHERE a = 1 AND b = 2 GROUP BY a"
        );
    }

    #[test]
    fn distinct_with_a_dependency_becomes_a_group_by_but_is_never_removed() {
        let r = simplify("SELECT DISTINCT a, b FROM t");
        assert_eq!(r.sql(), "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a");
        assert_eq!(r.applied[0].kind, RewriteKind::DistinctToGroupBy);
        // a column the dependency does not determine stays a grouping column
        let r = simplify("SELECT DISTINCT a, b, c FROM t");
        assert_eq!(
            r.sql(),
            "SELECT a, ANY_VALUE(b) AS b, c FROM t GROUP BY a, c"
        );
        // nothing determined: DISTINCT stays, and no rewrite removes it
        let r = simplify("SELECT DISTINCT b, c FROM t");
        assert!(!r.changed());
        assert!(r.sql().contains("DISTINCT"), "{}", r.sql());
    }

    #[test]
    fn distinct_goes_with_a_unique_key_only() {
        let r = simplify("SELECT DISTINCT id, x FROM u");
        assert_eq!(r.sql(), "SELECT id, x FROM u");
        assert_eq!(r.applied[0].kind, RewriteKind::DistinctRemovedByKey);
        assert!(r.applied[0].premises[0].contains("(id) is unique in u"));
        // without the key columns the rows may repeat
        let r = simplify("SELECT DISTINCT x, y FROM u");
        assert!(r.sql().contains("DISTINCT"));
    }

    #[test]
    fn distinct_over_a_key_depends_on_how_the_key_compares() {
        // DISTINCT may merge 'A' and 'a' under a collation, so a key that groups distinct values
        // together does not make the rows distinct, a key whose type does not say does under a
        // listed premise, and an exact one does (F-01)
        for (ty, premise) in [
            (
                Some("INT64"),
                Some("v.k holds INT64 values (declared type)"),
            ),
            (
                Some("STRING"),
                Some("v.k holds STRING values compared by binary collation"),
            ),
            (
                None,
                Some("v.k compares by exact value: binary collation, no FLOAT64"),
            ),
            (Some("STRING COLLATE 'und:ci'"), None),
            (Some("FLOAT64"), None),
        ] {
            let mut t = TableSchema::new(["k", "x"]).with_unique_key(["k"]);
            if let Some(ty) = ty {
                t = t.with_types([("k", ty)]);
            }
            let s = ProverSchema::new().with_table("v", t);
            let r = simplify_sql(
                "SELECT DISTINCT k, x FROM v",
                &s,
                &SimplifyOptions::default(),
            )
            .unwrap();
            let removed = r
                .applied
                .iter()
                .find(|a| a.kind == RewriteKind::DistinctRemovedByKey);
            assert_eq!(removed.is_some(), premise.is_some(), "{ty:?}: {}", r.sql());
            if let (Some(a), Some(premise)) = (removed, premise) {
                assert_eq!(r.sql(), "SELECT k, x FROM v");
                assert!(
                    a.premises.iter().any(|p| p.starts_with(premise)),
                    "{ty:?}: {:?}",
                    a.premises
                );
            }
        }
    }

    #[test]
    fn distinct_to_group_by_needs_a_determinant_that_compares_exactly() {
        // DISTINCT k, d to GROUP BY k: under und:ci the rows ('A', 1) and ('a', 2) satisfy k -> d
        // and are two DISTINCT rows, but one group of k (F-01)
        for (ty, premise) in [
            (
                Some("INT64"),
                Some("v.k holds INT64 values (declared type)"),
            ),
            (None, Some("v.k compares by exact value")),
            (Some("STRING COLLATE 'und:ci'"), None),
            (Some("FLOAT64"), None),
        ] {
            let mut t = TableSchema::new(["k", "d"])
                .with_functional_dependency(FunctionalDependency::new(["k"], ["d"]))
                .with_types([("d", "INT64")]);
            if let Some(ty) = ty {
                t = t.with_types([("k", ty)]);
            }
            let s = ProverSchema::new().with_table("v", t);
            for (sql, kind) in [
                (
                    "SELECT DISTINCT k, d FROM v",
                    RewriteKind::DistinctToGroupBy,
                ),
                (
                    "SELECT k, d, COUNT(*) AS n FROM v GROUP BY k, d",
                    RewriteKind::GroupByDependentsRemoved,
                ),
            ] {
                let r = simplify_sql(sql, &s, &SimplifyOptions::default()).unwrap();
                let applied = r.applied.iter().find(|a| a.kind == kind);
                assert_eq!(applied.is_some(), premise.is_some(), "{ty:?}: {}", r.sql());
                match (applied, premise) {
                    (Some(a), Some(premise)) => assert!(
                        a.premises.iter().any(|p| p.starts_with(premise)),
                        "{ty:?}: {:?}",
                        a.premises
                    ),
                    // the dependency through k is not used (fd::SourceFacts::base)
                    _ => assert!(!r.changed(), "{ty:?}: {}", r.sql()),
                }
            }
        }
    }

    #[test]
    fn partition_by_loses_dependents() {
        let r =
            simplify("SELECT a, b, ROW_NUMBER() OVER (PARTITION BY a, b ORDER BY c) AS rn FROM t");
        assert_eq!(
            r.sql(),
            "SELECT a, b, ROW_NUMBER() OVER (PARTITION BY a ORDER BY c) AS rn FROM t"
        );
        assert_eq!(r.applied[0].kind, RewriteKind::PartitionByDependentsRemoved);
    }

    #[test]
    fn scoped_dependencies_need_the_same_filter() {
        let s = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["a", "b", "status"]).with_functional_dependency(
                FunctionalDependency::new(["a"], ["b"]).scoped("status = 'open'"),
            ),
        );
        let go = |sql: &str| simplify_sql(sql, &s, &SimplifyOptions::default()).unwrap();
        assert!(!go("SELECT a, b FROM t GROUP BY a, b").changed());
        assert!(!go("SELECT a, b FROM t WHERE status = 'closed' GROUP BY a, b").changed());
        assert!(!go("SELECT a, b FROM t WHERE status = 'open' OR a > 1 GROUP BY a, b").changed());
        assert!(go("SELECT a, b FROM t WHERE status = 'open' AND a > 1 GROUP BY a, b").changed());
    }

    #[test]
    fn an_equi_join_to_a_unique_key_makes_attributes_dependents() {
        let r = simplify("SELECT t.a, u.x FROM t JOIN u ON t.a = u.id GROUP BY t.a, u.x");
        assert!(r.changed(), "{:?}", r.declined);
        assert!(r.sql().contains("GROUP BY t.a"), "{}", r.sql());
        assert!(r.applied[0]
            .premises
            .iter()
            .any(|p| p.contains("unique key")));
    }

    #[test]
    fn rollup_and_windows_next_to_group_by_are_left_alone() {
        assert!(!simplify("SELECT a, b FROM t GROUP BY ROLLUP (a, b)").changed());
        let r = simplify("SELECT a, b, SUM(SUM(c)) OVER () AS w FROM t GROUP BY a, b");
        assert!(!r.changed());
    }

    #[test]
    fn canonical_aggregates_are_for_comparison() {
        let r = simplify_sql(
            "SELECT a, ANY_VALUE(b) AS b, MIN(b) AS lo FROM t GROUP BY a",
            &schema(),
            &SimplifyOptions::for_comparison(),
        )
        .unwrap();
        assert_eq!(
            r.sql(),
            "SELECT a, MAX(b) AS b, MAX(b) AS lo FROM t GROUP BY a"
        );
        // c is not determined: untouched
        let r = simplify_sql(
            "SELECT a, ANY_VALUE(c) AS c FROM t GROUP BY a",
            &schema(),
            &SimplifyOptions::for_comparison(),
        )
        .unwrap();
        assert!(!r.changed());
    }

    #[test]
    fn regression_comparison_domains() {
        // Distinct integer keys can both equal the same FLOAT64.
        let i = 1_i64 << 53;
        assert_eq!(i as f64, (i + 1) as f64);
        let schema = ProverSchema::new()
            .with_table(
                "t",
                TableSchema::new(["f", "i", "s", "v", "x"]).with_types([
                    ("f", "FLOAT64"),
                    ("i", "INT64"),
                    ("s", "STRING"),
                    ("v", "STRING"),
                ]),
            )
            .with_table(
                "u",
                TableSchema::new(["id", "b"])
                    .with_types([("id", "INT64")])
                    .with_unique_key(["id"]),
            );
        let changed = |sql| {
            simplify_sql(sql, &schema, &SimplifyOptions::default())
                .unwrap()
                .changed()
        };
        for sql in [
            "SELECT f,i FROM t WHERE f=i GROUP BY f,i",
            "SELECT x,i FROM t WHERE i=9007199254740992.0 GROUP BY x,i",
            "SELECT x,i FROM t WHERE x=i GROUP BY x,i",
            "SELECT s,v FROM t WHERE s=v GROUP BY s,v",
            "SELECT x,s FROM t WHERE s='private' GROUP BY x,s",
            "SELECT x,i FROM t WHERE i=@p GROUP BY x,i",
            "SELECT t.f,u.b FROM t JOIN u ON t.f=u.id GROUP BY t.f,u.b",
            "SELECT t.f,u.b FROM t LEFT JOIN u ON t.f=u.id GROUP BY t.f,u.b",
        ] {
            assert!(!changed(sql), "{sql}");
        }
        assert!(changed(
            "SELECT t.i,u.b FROM t LEFT JOIN u ON t.i=u.id GROUP BY t.i,u.b"
        ));
    }

    #[test]
    fn grouping_aliases_cannot_supply_input_dependencies() {
        assert!(!simplify("SELECT DISTINCT a AS k, b AS a FROM t").changed());
        for group in ["a", "1"] {
            let sql = format!("SELECT c AS a, MIN(b) FROM t GROUP BY {group}");
            assert!(
                !simplify_sql(&sql, &schema(), &SimplifyOptions::for_comparison())
                    .unwrap()
                    .changed()
            );
        }
    }

    #[test]
    fn unresolved_bindings_block_all_grouping_passes() {
        for sql in [
            "SELECT a, COUNT(*) AS b, b AS v FROM t GROUP BY 1,3 HAVING b > 1",
            "SELECT a AS b, b AS v, t.* FROM t GROUP BY 1,2",
            "SELECT a, b, * FROM t GROUP BY a,b,c",
            "SELECT t.*, a, b FROM t GROUP BY 1,2,3",
            "SELECT a, b, * EXCEPT(a) FROM t GROUP BY 1,2,c",
            "SELECT a, COUNT(*) AS B, t.b AS v FROM t GROUP BY t.a,t.b HAVING ABS(b) > 1",
            "SELECT a, c.b, b AS v FROM t GROUP BY 1,2,3 HAVING b > 1",
            "SELECT a, b, c AS t FROM t GROUP BY 1,2,3 HAVING t.b > 1",
            "SELECT a, b FROM t GROUP BY 1,2 ORDER BY (SELECT t.b)",
            "SELECT a, b, c AS k FROM t GROUP BY a,b,c,k+1",
            "SELECT a, b, COUNT(*) AS n FROM t GROUP BY 1,2 ORDER BY n+1",
            "SELECT DISTINCT a AS k, b FROM t ORDER BY k",
            // No key to remove: comparison mode could still normalize MIN.
            "SELECT a, MIN(b), t.* EXCEPT(b) FROM t GROUP BY 1,c",
            "SELECT a, MIN(b) AS lo FROM t GROUP BY 1 HAVING lo > 1",
            "SELECT a, MIN(b) AS lo FROM t GROUP BY 1 ORDER BY lo",
            "SELECT a, COUNT(*) AS n FROM t GROUP BY 1 HAVING MIN(b) > n",
        ] {
            for opts in [
                SimplifyOptions::default(),
                SimplifyOptions::for_comparison(),
            ] {
                let r = simplify_sql(sql, &schema(), &opts).unwrap();
                assert!(!r.changed(), "{sql} became {}", r.sql());
            }
        }
    }

    #[test]
    fn qualified_inputs_and_identity_aliases_remain_rewritable() {
        for sql in [
            "SELECT a AS a, b AS b FROM t GROUP BY 1,2 HAVING b > 1 ORDER BY b",
            "SELECT a, COUNT(*) AS b, t.b AS v FROM t GROUP BY 1,3 HAVING t.b > 1 ORDER BY 3",
        ] {
            let r = simplify(sql);
            assert!(r.changed(), "{sql}: {:?}", r.declined);
        }
    }

    #[test]
    fn retained_ordinals_keep_their_projection_binding() {
        assert!(!simplify("SELECT b+1 AS k,a,b FROM t GROUP BY 1,2,3").changed());
        assert_eq!(
            simplify("SELECT 99 AS k,a,b FROM t GROUP BY 1,2,3").sql(),
            "SELECT 99 AS k, a, ANY_VALUE(b) AS b FROM t GROUP BY 1, 2"
        );
    }

    #[test]
    fn left_match_requires_every_input() {
        for composite in [false, true] {
            let key = if composite {
                vec!["id", "y"]
            } else {
                vec!["id"]
            };
            let schema = ProverSchema::new()
                .with_table(
                    "t",
                    TableSchema::new(["a", "b", "c"]).with_types([
                        ("a", "INT64"),
                        ("b", "INT64"),
                        ("c", "INT64"),
                    ]),
                )
                .with_table(
                    "u",
                    TableSchema::new(["id", "x", "y"])
                        .with_types([("id", "INT64"), ("y", "INT64")])
                        .with_unique_key(key),
                );
            let extra = if composite { " AND t.c=u.y" } else { "" };
            let group = if composite { "t.a,t.c" } else { "t.a" };
            let changed = |join: &str, on: &str, keys: &str| {
                let sql = format!(
                    "SELECT {keys},u.x FROM t {join} JOIN u ON {on}{extra} GROUP BY {keys},u.x"
                );
                simplify_sql(&sql, &schema, &SimplifyOptions::default())
                    .unwrap()
                    .changed()
            };
            for on in [
                "u.id=t.a AND u.id=t.b",
                "t.a=u.id AND t.b=u.id",
                "u.id=t.a AND t.b=u.id",
            ] {
                assert!(!changed("LEFT", on, group), "{on}{extra}");
                assert!(changed("LEFT", on, &format!("{group},t.b")));
                assert!(changed("INNER", on, group));
            }
            assert!(changed("LEFT", "u.id=t.a AND t.a=u.id", group));
        }
    }

    #[test]
    fn regression_group_alias() {
        assert!(!simplify("SELECT c AS a,b FROM t GROUP BY a,b").changed());
    }

    #[test]
    fn regression_null_extension() {
        let mut s = schema();
        s.table_mut("t").unwrap().functional_dependencies =
            vec![FunctionalDependency::new([] as [&str; 0], ["b"])];
        let sql = "SELECT u.x,t.b FROM u LEFT JOIN t ON u.id=t.a GROUP BY u.x,t.b";
        assert!(!simplify_sql(sql, &s, &SimplifyOptions::default())
            .unwrap()
            .changed());
    }

    #[test]
    fn regression_premises() {
        let mut s = schema();
        s.table_mut("t").unwrap().functional_dependencies =
            vec![FunctionalDependency::new(["a"], ["b"])
                .sql_matching()
                .scoped("c = 'private'")];
        let r = simplify_sql(
            "SELECT a,b FROM t WHERE c = 'private' AND a IS NOT NULL GROUP BY a,b",
            &s,
            &SimplifyOptions::default(),
        )
        .unwrap();
        assert!(r.changed());
        let proof = r.premises().join(" ");
        assert!(
            !proof.contains("private")
                && proof.contains("t.a NOT NULL by filter")
                && proof.contains("table FD #1")
        );
    }

    fn expanding(sql: &str) -> Simplification {
        simplify_sql(
            sql,
            &schema(),
            &SimplifyOptions {
                expand_wildcards: true,
                ..SimplifyOptions::default()
            },
        )
        .unwrap()
    }

    const STAR_ASSUMPTION_U: &str = "SELECT * over table u stands for the columns the schema declares for it, in that order: the schema lists every column of u";

    #[test]
    fn star_over_a_declared_table_is_expanded_when_a_rewrite_needs_it() {
        let r = expanding("SELECT DISTINCT * FROM u");
        assert_eq!(r.sql(), "SELECT id, x, y FROM u");
        assert_eq!(r.applied[0].kind, RewriteKind::DistinctRemovedByKey);
        assert!(r.assumptions.contains(&STAR_ASSUMPTION_U.to_string()));

        let r = expanding("SELECT DISTINCT * FROM t");
        assert_eq!(
            r.sql(),
            "SELECT a, ANY_VALUE(b) AS b, c FROM t GROUP BY a, c"
        );
        assert_eq!(r.applied[0].kind, RewriteKind::DistinctToGroupBy);
    }

    #[test]
    fn qualified_star_and_except_expand_in_schema_order() {
        let r = expanding("SELECT DISTINCT x.* EXCEPT (c) FROM t AS x");
        assert_eq!(
            r.sql(),
            "SELECT x.a, ANY_VALUE(x.b) AS b FROM t AS x GROUP BY x.a"
        );
        let r = expanding("SELECT DISTINCT * EXCEPT (y) FROM u");
        assert_eq!(r.sql(), "SELECT id, x FROM u");
    }

    #[test]
    fn a_window_over_a_star_select_keeps_the_expanded_list() {
        let r = expanding("SELECT t.*, SUM(c) OVER (PARTITION BY a, b) AS s FROM t");
        assert_eq!(
            r.sql(),
            "SELECT t.a, t.b, t.c, SUM(c) OVER (PARTITION BY a) AS s FROM t"
        );
        assert_eq!(r.applied[0].kind, RewriteKind::PartitionByDependentsRemoved);
    }

    #[test]
    fn a_select_no_rewrite_touched_keeps_its_star() {
        // The inner select is rewritten and written out; the outer one only reads it.
        let r = expanding("SELECT * FROM (SELECT DISTINCT * FROM t) AS d");
        assert_eq!(
            r.sql(),
            "SELECT * FROM (SELECT a, ANY_VALUE(b) AS b, c FROM t GROUP BY a, c) AS d"
        );
        // Nothing to rewrite: the text is the input's.
        for sql in [
            "SELECT * FROM t",
            "SELECT t.* EXCEPT (c) FROM t",
            "SELECT DISTINCT * FROM t, u",
        ] {
            let r = expanding(sql);
            assert!(!r.changed(), "{sql}");
            assert_eq!(
                r.sql(),
                kumosql_sql::printer::query_to_sql_compact(&kumosql_sql::parse_query(sql).unwrap())
            );
            assert!(r.assumptions.is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_star_over_a_cte_or_a_subquery_uses_its_known_columns() {
        for sql in [
            "WITH w AS (SELECT id AS wid, y FROM u) SELECT DISTINCT t.a, t.b, w.* FROM t JOIN w ON t.a = w.wid",
            "WITH w AS (SELECT * FROM u) SELECT DISTINCT t.a, t.b, w.* FROM t JOIN w ON t.a = w.id",
            "SELECT DISTINCT t.a, t.b, s.* FROM t JOIN (SELECT * FROM u) AS s ON t.a = s.id",
        ] {
            let r = expanding(sql);
            assert_eq!(r.applied.len(), 1, "{sql}: {:?}", r.declined);
            assert_eq!(r.applied[0].kind, RewriteKind::DistinctToGroupBy);
            assert!(!r.sql().contains(".*"), "{}", r.sql());
        }
        // The columns come from the declared table behind the subquery, and say so.
        let r = expanding(
            "SELECT DISTINCT t.a, t.b, s.* FROM t JOIN (SELECT * FROM u) AS s ON t.a = s.id",
        );
        assert!(r.assumptions.contains(&STAR_ASSUMPTION_U.to_string()));
        assert!(
            r.sql().contains("JOIN (SELECT * FROM u) AS s"),
            "{}",
            r.sql()
        );
    }

    #[test]
    fn an_unknown_source_declines_with_a_typed_reason() {
        let r = expanding("SELECT DISTINCT t.a, t.b, n.* FROM t JOIN nope AS n ON t.a = n.k");
        assert!(!r.changed());
        assert_eq!(r.declined.len(), 1);
        assert_eq!(r.declined[0].code, Some(UnknownReasonCode::MissingSchema));
        assert!(
            r.declined[0]
                .reason
                .contains("the schema does not declare table 'nope'"),
            "{}",
            r.declined[0].reason
        );

        let r = expanding("WITH w AS (SELECT * FROM nope) SELECT DISTINCT t.a, t.b, w.* FROM t JOIN w ON t.a = w.id");
        assert_eq!(r.declined[0].code, Some(UnknownReasonCode::MissingSchema));
        assert!(
            r.declined[0].reason.contains("CTE 'w'") && r.declined[0].reason.contains("'nope'"),
            "{}",
            r.declined[0].reason
        );

        let r = expanding(
            "SELECT DISTINCT t.a, t.b, s.* FROM t JOIN (SELECT a + 1 FROM t) AS s ON t.a = s.k",
        );
        assert_eq!(
            r.declined[0].code,
            Some(UnknownReasonCode::UnsupportedSyntax)
        );
        assert!(r.declined[0].reason.contains("output column 1 has no name"));

        let r = expanding("SELECT DISTINCT * FROM t, u");
        assert_eq!(
            r.declined[0].code,
            Some(UnknownReasonCode::UnsupportedSyntax)
        );
    }

    #[test]
    fn without_the_option_a_star_keeps_the_untyped_decline() {
        let r = simplify("SELECT DISTINCT t.a, t.b, n.* FROM t JOIN nope AS n ON t.a = n.k");
        assert!(!r.changed());
        assert_eq!(r.declined[0].code, None);
        assert_eq!(
            r.declined[0].reason,
            "the projection contains an unexpanded wildcard"
        );
        // A proof compares stars as written.
        let r = simplify_sql(
            "SELECT DISTINCT * FROM u",
            &schema(),
            &SimplifyOptions::for_comparison(),
        )
        .unwrap();
        assert!(!r.changed());
    }

    #[test]
    fn queries_without_a_wildcard_are_unchanged_by_the_option() {
        for sql in [
            "SELECT a, b, COUNT(*) AS n FROM t GROUP BY a, b",
            "SELECT DISTINCT id, x FROM u",
            "WITH w AS (SELECT a, b FROM t GROUP BY a, b) SELECT a FROM w",
        ] {
            let plain = simplify(sql);
            let expanding = expanding(sql);
            assert_eq!(plain.sql(), expanding.sql(), "{sql}");
            assert_eq!(plain.applied, expanding.applied, "{sql}");
            assert_eq!(plain.assumptions, expanding.assumptions, "{sql}");
        }
    }
}
