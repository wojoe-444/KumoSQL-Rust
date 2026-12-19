//! Semantic information parity: can a candidate table stand in for a legacy reporting table?
//!
//! [`check_parity`] asks whether a derivation `V` exists, of the kind a BI tool can express over
//! one table, such that `V(candidate) == legacy`. Both tables are given by the SQL that builds
//! them from shared base tables. `V` may
//!
//! * rename and cast candidate columns, and compute row-level expressions over them (one-hot
//!   flags from a categorical, for example);
//! * filter candidate rows on candidate columns (a broader row scope cut down to the legacy one,
//!   or one row family of a stacked `UNION ALL` candidate, chosen by its literal family column);
//! * group candidate rows to the legacy grain and re-aggregate additive parts: `SUM` and `COUNT`
//!   roll up as sums, `MIN`/`MAX` as themselves, filtered measures (`SUM(CASE WHEN dim ... THEN x
//!   END)`) as filtered sums of the candidate's parts, ratios as ratios of rolled-up parts, `AVG`
//!   from a sum and a count, and `COUNT(DISTINCT k)` only while `k` is still a candidate column;
//! * read a non-additive candidate measure as it is when the candidate is already at the legacy
//!   grain.
//!
//! Every rule is exact, so a column with a derivation is reproduced by construction. What the
//! rules cannot reproduce is reported as a break with its kind: `lost_grain`,
//! `non_additive_measure`, `row_scope_shrinkage`, `scope_mismatch`, `formula_drift` or
//! `no_source`. When nothing breaks, the derivation is also given to the prover (bounded in time)
//! with the candidate's SQL inlined; a proof makes the verdict `parity`, otherwise it is
//! `derivable` and the generated reconciliation SQL checks the derivation on live data.
//!
//! Reasons name columns and tables only, never literals or data values. The derivation and the
//! reconciliation SQL are query text and do carry the literals of the queries. Nothing runs: the
//! check is offline and deterministic.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kumosql_prover::{
    prove_equivalent, AdmissionPolicy, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::sqlutil;

// ================================================================================ results

/// The answer for the whole legacy table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Every compared column has a derivation and the prover confirms `V(candidate) == legacy`.
    Parity,
    /// Every compared column has a derivation built by exact rules; the prover did not confirm
    /// it (or was not asked), so run the reconciliation SQL.
    Derivable,
    /// At least one break: the candidate cannot show what the legacy table shows.
    Broken,
    /// A query uses a shape the check does not read; see `reason`.
    Unknown,
}

/// The answer for one legacy column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnStatus {
    /// A candidate column as it is (possibly renamed).
    Direct,
    /// An expression over candidate columns, possibly re-aggregated.
    Derived,
    Broken,
    Unknown,
}

/// Why the candidate cannot reproduce something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakKind {
    /// The candidate aggregated away a dimension the legacy table groups or filters by.
    LostGrain,
    /// A non-additive measure (distinct count, average, ratio) exists only at another grain.
    NonAdditiveMeasure,
    /// The candidate drops rows the legacy table keeps (inner join, tighter filter, HAVING).
    RowScopeShrinkage,
    /// The legacy row scope cannot be rebuilt from candidate columns (other joins or filters).
    ScopeMismatch,
    /// The inputs are in the candidate, but only inside formulas that do not reproduce this one.
    FormulaDrift,
    /// No candidate column carries the inputs.
    NoSource,
    /// An aggregate or shape the rules do not read.
    Unsupported,
}

/// One break, with the legacy column it concerns when there is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityBreak {
    pub kind: BreakKind,
    pub column: Option<String>,
    pub reason: String,
}

/// One legacy column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnParity {
    pub column: String,
    pub status: ColumnStatus,
    /// `key` (part of the legacy grain), `dimension` or `measure`.
    pub role: String,
    /// The column of `V`, as SQL over candidate columns.
    pub derivation: Option<String>,
    /// Candidate columns the derivation reads.
    pub candidate_columns: Vec<String>,
    pub kind: Option<BreakKind>,
    pub reason: String,
}

/// The stacked-candidate branch `V` reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSlice {
    /// The family column whose literal picks the branch.
    pub column: String,
    /// Zero-based branch of the `UNION ALL`.
    pub branch: usize,
    pub branches: usize,
}

/// What the prover said about `V(candidate) == legacy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityProof {
    /// `proven`, `not_equivalent` or `unknown`.
    pub status: String,
    pub method: Option<String>,
    pub assumptions: Vec<String>,
    pub timed_out: bool,
}

/// The parity report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParityReport {
    pub verdict: Verdict,
    pub reason: String,
    /// The legacy grain as base columns (`table.column`); `None` for one row per source row.
    pub legacy_grain: Option<Vec<String>>,
    pub candidate_grain: Option<Vec<String>>,
    pub candidate_slice: Option<CandidateSlice>,
    pub columns: Vec<ColumnParity>,
    /// Legacy columns left out by the column mask.
    pub ignored_columns: Vec<String>,
    pub breaks: Vec<ParityBreak>,
    /// What a derivation rests on beyond its rules (for example a join that must not fan out).
    pub assumptions: Vec<String>,
    /// `V`: one read-only SELECT over the candidate table.
    pub derivation_sql: Option<String>,
    /// One read-only BigQuery SELECT comparing `V(candidate)` with the legacy table.
    pub reconciliation_sql: Option<String>,
    pub proof: Option<ParityProof>,
}

/// Options of [`check_parity`].
#[derive(Debug, Clone)]
pub struct ParityOptions {
    /// Table -> columns, to place unqualified columns and expand `SELECT *`.
    pub schema: BTreeMap<String, Vec<String>>,
    /// Unique keys by table: a left join on one cannot fan out.
    pub unique_keys: BTreeMap<String, Vec<Vec<String>>>,
    /// Only these legacy columns matter (case-insensitive); `None` compares every column.
    pub columns: Option<Vec<String>>,
    /// The name the derivation reads the candidate by.
    pub candidate_table: String,
    /// The name the reconciliation reads the legacy table by.
    pub legacy_table: String,
    /// Absolute tolerance for measure columns in the reconciliation SQL.
    pub tolerance: Option<f64>,
    /// Ask the prover to confirm the derivation.
    pub prove: bool,
    /// Time limit for the proof.
    pub prove_timeout: Duration,
}

impl Default for ParityOptions {
    fn default() -> Self {
        ParityOptions {
            schema: BTreeMap::new(),
            unique_keys: BTreeMap::new(),
            columns: None,
            candidate_table: "candidate".into(),
            legacy_table: "legacy".into(),
            tolerance: None,
            prove: true,
            prove_timeout: Duration::from_secs(3),
        }
    }
}

// ================================================================================ API

/// Can the candidate (built by `candidate_sql`) show the information the legacy table (built by
/// `legacy_sql`) shows? Never panics on odd input: what it cannot read is `unknown`.
pub fn check_parity(
    legacy_sql: &str,
    candidate_sql: &str,
    options: &ParityOptions,
) -> ParityReport {
    let legacy = match parse_flat(legacy_sql, options, "legacy") {
        Ok(mut branches) if branches.len() == 1 => branches.remove(0),
        Ok(_) => return unknown("the legacy query must be one SELECT block, not a set operation"),
        Err(reason) => return unknown(&reason),
    };
    let branches = match parse_flat(candidate_sql, options, "candidate") {
        Ok(b) => b,
        Err(reason) => return unknown(&reason),
    };
    let slices = match slice_branches(branches) {
        Ok(s) => s,
        Err(reason) => return unknown(&reason),
    };
    let mut best: Option<(ParityReport, (usize, usize, usize))> = None;
    let count = slices.len();
    for (index, (flat, slice)) in slices.into_iter().enumerate() {
        let cand = Cand::new(flat, slice.map(|(col, lit)| (col, lit, index, count)));
        let report = compare(&legacy, &cand, options);
        let rank = (
            usize::from(report.breaks.is_empty()),
            report
                .columns
                .iter()
                .filter(|c| matches!(c.status, ColumnStatus::Direct | ColumnStatus::Derived))
                .count(),
            report
                .columns
                .iter()
                .filter(|c| c.status == ColumnStatus::Direct)
                .count(),
        );
        if best.as_ref().is_none_or(|(_, r)| rank > *r) {
            best = Some((report, rank));
        }
    }
    let Some((mut report, _)) = best else {
        return unknown("the candidate query has no SELECT block");
    };
    finish(&mut report, legacy_sql, candidate_sql, options);
    report
}

fn unknown(reason: &str) -> ParityReport {
    ParityReport {
        verdict: Verdict::Unknown,
        reason: reason.to_string(),
        legacy_grain: None,
        candidate_grain: None,
        candidate_slice: None,
        columns: Vec::new(),
        ignored_columns: Vec::new(),
        breaks: Vec::new(),
        assumptions: Vec::new(),
        derivation_sql: None,
        reconciliation_sql: None,
        proof: None,
    }
}

// ================================================================================ flattening

/// One SELECT block over base tables: every expression reads base columns as
/// `table_key.column` (a two-part compound identifier, lower case).
#[derive(Debug, Clone)]
struct Flat {
    sources: Vec<Src>,
    filters: Vec<Expr>,
    /// `None`: one row per source row.
    group: Option<Vec<Expr>>,
    having: Vec<Expr>,
    outputs: Vec<(String, Expr)>,
}

#[derive(Debug, Clone)]
struct Src {
    table: String,
    /// `None` for the first FROM item.
    kind: Option<JoinKind>,
    on: Vec<Expr>,
}

#[derive(Debug, Clone)]
enum Binding {
    Base {
        table: String,
        columns: Option<Vec<String>>,
    },
    Derived {
        outputs: Vec<(String, Expr)>,
    },
}

#[derive(Default)]
struct Scope {
    entries: Vec<(String, Binding)>,
}

fn base_col(table: &str, column: &str) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(table), Ident::new(column)])
}

impl Scope {
    fn knows(binding: &Binding, column: &str) -> Option<bool> {
        match binding {
            Binding::Base {
                columns: Some(c), ..
            } => Some(c.iter().any(|x| x == column)),
            Binding::Base { columns: None, .. } => None,
            Binding::Derived { outputs } => {
                Some(outputs.iter().any(|(n, _)| n.eq_ignore_ascii_case(column)))
            }
        }
    }

    fn lookup(binding: &Binding, column: &str) -> Result<Expr, String> {
        match binding {
            Binding::Base { table, .. } => Ok(base_col(table, column)),
            Binding::Derived { outputs } => outputs
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(column))
                .map(|(_, e)| e.clone())
                .ok_or_else(|| format!("column {column} is not an output of its subquery")),
        }
    }

    fn resolve(&self, parts: &[String]) -> Result<Expr, String> {
        if let [column] = parts {
            let definite: Vec<&Binding> = self
                .entries
                .iter()
                .filter(|(_, b)| Self::knows(b, column) == Some(true))
                .map(|(_, b)| b)
                .collect();
            match definite.as_slice() {
                [one] => return Self::lookup(one, column),
                [] => {}
                _ => return Err(format!("column {column} is ambiguous")),
            }
            let open: Vec<&Binding> = self
                .entries
                .iter()
                .filter(|(_, b)| Self::knows(b, column).is_none())
                .map(|(_, b)| b)
                .collect();
            return match open.as_slice() {
                [one] => Self::lookup(one, column),
                _ => Err(format!(
                    "column {column} cannot be placed in one table (give a schema)"
                )),
            };
        }
        if let Some((_, b)) = self.entries.iter().find(|(a, _)| *a == parts[0]) {
            return match parts {
                [_, column] => Self::lookup(b, column),
                _ => Err("nested field paths are not read".into()),
            };
        }
        let n = parts.len();
        if n >= 3 {
            if let Some((_, b)) = self.entries.iter().find(|(a, _)| *a == parts[n - 2]) {
                return Self::lookup(b, &parts[n - 1]);
            }
        }
        Err(format!("column {} has an unknown qualifier", parts[n - 1]))
    }
}

struct Flattener<'a> {
    schema: &'a BTreeMap<String, Vec<String>>,
    ctes: BTreeMap<String, Vec<Flat>>,
}

fn parse_flat(sql: &str, options: &ParityOptions, side: &str) -> Result<Vec<Flat>, String> {
    let text = sql.trim().trim_end_matches(';');
    let query =
        kumosql_sql::parse_query(text).map_err(|_| format!("the {side} query does not parse"))?;
    let mut f = Flattener {
        schema: &options.schema,
        ctes: BTreeMap::new(),
    };
    f.query(&query)
        .map_err(|reason| format!("the {side} query is not read: {reason}"))
}

impl Flattener<'_> {
    fn columns_of(&self, table: &str) -> Option<Vec<String>> {
        let last = table.rsplit('.').next().unwrap_or(table);
        self.schema
            .iter()
            .find(|(t, _)| {
                t.eq_ignore_ascii_case(table)
                    || t.rsplit('.').next().unwrap_or(t).eq_ignore_ascii_case(last)
            })
            .map(|(_, cols)| cols.iter().map(|c| c.to_lowercase()).collect())
    }

    fn query(&mut self, q: &Query) -> Result<Vec<Flat>, String> {
        if q.limit.is_some() || !q.pipes.is_empty() {
            return Err("LIMIT and pipe syntax are not read".into());
        }
        if let Some(with) = &q.with {
            if with.recursive {
                return Err("recursive WITH is not read".into());
            }
            for cte in &with.ctes {
                let flat = self.query(&cte.query)?;
                self.ctes.insert(cte.name.value.to_lowercase(), flat);
            }
        }
        self.set_expr(&q.body)
    }

    fn set_expr(&mut self, body: &SetExpr) -> Result<Vec<Flat>, String> {
        match body {
            SetExpr::Select(s) => Ok(vec![self.select(s)?]),
            SetExpr::Query(q) => self.query(q),
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier: SetQuantifier::All,
                mode: None,
                corresponding: None,
                left,
                right,
            } => {
                let mut out = self.set_expr(left)?;
                out.extend(self.set_expr(right)?);
                Ok(out)
            }
            _ => Err("set operations other than UNION ALL are not read".into()),
        }
    }

    fn single(&mut self, q: &Query) -> Result<Flat, String> {
        let mut flats = self.query(q)?;
        if flats.len() != 1 {
            return Err("a UNION ALL inside a FROM item is not read".into());
        }
        Ok(flats.remove(0))
    }

    fn factor(&mut self, factor: &TableFactor) -> Result<(String, FactorKind), String> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let dotted = name.dotted().to_lowercase();
                let last = dotted.rsplit('.').next().unwrap_or(&dotted).to_string();
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or(last);
                if name.0.len() == 1 {
                    if let Some(flats) = self.ctes.get(&dotted) {
                        if flats.len() != 1 {
                            return Err("a UNION ALL inside a FROM item is not read".into());
                        }
                        return Ok((alias, FactorKind::Derived(flats[0].clone())));
                    }
                }
                Ok((alias, FactorKind::Base(dotted)))
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } => {
                let flat = self.single(subquery)?;
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| "_subquery".into());
                Ok((alias, FactorKind::Derived(flat)))
            }
            _ => Err("only tables, CTEs and subqueries are read in FROM".into()),
        }
    }

    fn select(&mut self, sel: &Select) -> Result<Flat, String> {
        if sel.select_as.is_some() || sel.qualify.is_some() || !sel.window.is_empty() {
            return Err("SELECT AS, QUALIFY and named windows are not read".into());
        }
        let mut items: Vec<(&TableFactor, Option<JoinKind>, &JoinConstraint)> = Vec::new();
        static NONE: JoinConstraint = JoinConstraint::None;
        for (i, twj) in sel.from.iter().enumerate() {
            items.push((&twj.relation, (i > 0).then_some(JoinKind::Inner), &NONE));
            for j in &twj.joins {
                if j.natural {
                    return Err("NATURAL joins are not read".into());
                }
                let kind = if j.kind == JoinKind::Cross {
                    JoinKind::Inner
                } else {
                    j.kind
                };
                items.push((&j.relation, Some(kind), &j.constraint));
            }
        }
        if items.is_empty() {
            return Err("a SELECT without FROM is not read".into());
        }
        // A single aggregated subquery under a plain projection: substitute into it.
        if let [(factor, None, _)] = items.as_slice() {
            let (alias, kind) = self.factor(factor)?;
            if let FactorKind::Derived(inner) = &kind {
                if inner.group.is_some() {
                    return self.over_aggregate(sel, alias, inner.clone());
                }
            }
        }
        let mut scope = Scope::default();
        let mut sources: Vec<Src> = Vec::new();
        let mut filters: Vec<Expr> = Vec::new();
        for (factor, join, constraint) in items {
            let (alias, kind) = self.factor(factor)?;
            if scope.entries.iter().any(|(a, _)| *a == alias) {
                return Err(format!("alias {alias} is used twice"));
            }
            let mut using_on: Vec<Expr> = Vec::new();
            if let JoinConstraint::Using(cols) = constraint {
                for c in cols {
                    let c = c.value.to_lowercase();
                    let left = scope.resolve(std::slice::from_ref(&c))?;
                    using_on.push(Expr::binary(left, BinaryOperator::Eq, Expr::ident(&c)));
                }
            }
            let (binding, mut new_sources, inner_filters) = match kind {
                FactorKind::Base(table) => {
                    let columns = self.columns_of(&table);
                    let src = Src {
                        table: table.clone(),
                        kind: join,
                        on: Vec::new(),
                    };
                    (Binding::Base { table, columns }, vec![src], Vec::new())
                }
                FactorKind::Derived(inner) => {
                    if inner.group.is_some() {
                        return Err("a join to an aggregated subquery is not read".into());
                    }
                    let mut srcs = inner.sources;
                    if let Some(first) = srcs.first_mut() {
                        first.kind = join;
                    }
                    if matches!(join, Some(k) if k != JoinKind::Inner)
                        && (srcs.len() > 1 || !inner.filters.is_empty())
                    {
                        return Err(
                            "an outer join to a filtered or joined subquery is not read".into()
                        );
                    }
                    (
                        Binding::Derived {
                            outputs: inner.outputs,
                        },
                        srcs,
                        inner.filters,
                    )
                }
            };
            for s in &new_sources {
                if sources.iter().any(|x| x.table == s.table) {
                    return Err(format!("table {} is read twice", s.table));
                }
            }
            scope.entries.push((alias.clone(), binding));
            let mut on: Vec<Expr> = Vec::new();
            for e in using_on {
                // The right side of USING is the new item's column.
                if let Expr::BinaryOp { left, right, .. } = e {
                    let c = right.implicit_name().unwrap_or_default();
                    let r = Scope::lookup(&scope.entries.last().expect("pushed").1, &c)?;
                    on.push(Expr::binary(*left, BinaryOperator::Eq, r));
                }
            }
            if let JoinConstraint::On(cond) = constraint {
                for c in sqlutil::split_and(cond) {
                    on.push(resolve(&scope, c)?);
                }
            }
            if let Some(first) = new_sources.first_mut() {
                first.on.extend(on);
            }
            sources.extend(new_sources);
            filters.extend(inner_filters);
        }
        for c in sqlutil::split_and_opt(sel.where_clause.as_ref()) {
            filters.push(resolve(&scope, c)?);
        }
        let outputs = self.projection(sel, &scope)?;
        let mut group = match &sel.group_by {
            None => None,
            Some(GroupBy::All) => Some(
                outputs
                    .iter()
                    .filter(|(_, e)| !sqlutil::has_aggregate(e))
                    .map(|(_, e)| e.clone())
                    .collect(),
            ),
            Some(GroupBy::Items(items)) => {
                let mut keys = Vec::new();
                for item in items {
                    let GroupByItem::Expr(e) = item else {
                        return Err("ROLLUP, CUBE and GROUPING SETS are not read".into());
                    };
                    keys.push(group_key(e, &scope, &outputs)?);
                }
                Some(keys)
            }
        };
        let mut having = Vec::new();
        for c in sqlutil::split_and_opt(sel.having.as_ref()) {
            having.push(resolve(&scope, c)?);
        }
        let aggregates =
            outputs.iter().any(|(_, e)| sqlutil::has_aggregate(e)) || !having.is_empty();
        if sel.distinct {
            if group.is_some() || aggregates {
                return Err("SELECT DISTINCT over aggregates is not read".into());
            }
            group = Some(outputs.iter().map(|(_, e)| e.clone()).collect());
        } else if group.is_none() && aggregates {
            group = Some(Vec::new());
        }
        Ok(Flat {
            sources,
            filters,
            group,
            having,
            outputs,
        })
    }

    fn projection(&self, sel: &Select, scope: &Scope) -> Result<Vec<(String, Expr)>, String> {
        let mut outputs: Vec<(String, Expr)> = Vec::new();
        for (i, item) in sel.projection.iter().enumerate() {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| expr.implicit_name())
                        .unwrap_or_else(|| format!("f{i}_"));
                    outputs.push((name, resolve(scope, expr)?));
                }
                SelectItem::Wildcard(options) => {
                    if !options.replace.is_empty() {
                        return Err("SELECT * REPLACE is not read".into());
                    }
                    for (_, b) in &scope.entries {
                        expand(b, options, &mut outputs)?;
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    if !options.replace.is_empty() {
                        return Err("SELECT * REPLACE is not read".into());
                    }
                    let name = qualifier.implicit_name().unwrap_or_default().to_lowercase();
                    let b = scope
                        .entries
                        .iter()
                        .find(|(a, _)| *a == name)
                        .map(|(_, b)| b)
                        .ok_or("a qualified star names an unknown alias")?;
                    expand(b, options, &mut outputs)?;
                }
            }
        }
        Ok(outputs)
    }

    /// `SELECT f(x) FROM (SELECT ... GROUP BY ...)`: the outer projection and filter read the
    /// inner groups, so substitute them in.
    fn over_aggregate(&self, sel: &Select, alias: String, inner: Flat) -> Result<Flat, String> {
        if sel.group_by.is_some() || sel.having.is_some() || sel.distinct {
            return Err("an aggregation over an aggregated subquery is not read".into());
        }
        let scope = Scope {
            entries: vec![(
                alias,
                Binding::Derived {
                    outputs: inner.outputs.clone(),
                },
            )],
        };
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                if sqlutil::has_aggregate(expr) {
                    return Err("an aggregation over an aggregated subquery is not read".into());
                }
            }
        }
        let outputs = self.projection(sel, &scope)?;
        let mut flat = inner;
        for c in sqlutil::split_and_opt(sel.where_clause.as_ref()) {
            let e = resolve(&scope, c)?;
            if sqlutil::has_aggregate(&e) {
                flat.having.push(e);
            } else {
                flat.filters.push(e);
            }
        }
        flat.outputs = outputs;
        Ok(flat)
    }
}

enum FactorKind {
    Base(String),
    Derived(Flat),
}

fn expand(
    b: &Binding,
    options: &WildcardOptions,
    outputs: &mut Vec<(String, Expr)>,
) -> Result<(), String> {
    let except: BTreeSet<String> = options
        .except
        .iter()
        .map(|i| i.value.to_lowercase())
        .collect();
    match b {
        Binding::Base {
            table,
            columns: Some(cols),
        } => {
            for c in cols.iter().filter(|c| !except.contains(*c)) {
                outputs.push((c.clone(), base_col(table, c)));
            }
        }
        Binding::Base { table, .. } => {
            return Err(format!("SELECT * over {table} needs a schema"));
        }
        Binding::Derived { outputs: inner } => {
            for (n, e) in inner {
                if !except.contains(&n.to_lowercase()) {
                    outputs.push((n.clone(), e.clone()));
                }
            }
        }
    }
    Ok(())
}

fn group_key(e: &Expr, scope: &Scope, outputs: &[(String, Expr)]) -> Result<Expr, String> {
    if let Expr::Literal(Literal::Int(n)) = e.unnested() {
        let index: usize = n.parse().map_err(|_| "bad GROUP BY position")?;
        return outputs
            .get(index.wrapping_sub(1))
            .map(|(_, e)| e.clone())
            .ok_or_else(|| "GROUP BY position out of range".to_string());
    }
    match resolve(scope, e) {
        Ok(r) => Ok(r),
        Err(err) => {
            if let Expr::Identifier(i) = e.unnested() {
                if let Some((_, x)) = outputs
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&i.value))
                {
                    return Ok(x.clone());
                }
            }
            Err(err)
        }
    }
}

/// Resolve every column of `e` to base terms, strip parentheses, and normalize `IF` and
/// `COUNTIF` to `CASE`.
fn resolve(scope: &Scope, e: &Expr) -> Result<Expr, String> {
    match e {
        Expr::Identifier(i) => scope.resolve(&[i.value.to_lowercase()]),
        Expr::CompoundIdentifier(parts) => {
            let parts: Vec<String> = parts.iter().map(|p| p.value.to_lowercase()).collect();
            scope.resolve(&parts)
        }
        Expr::Nested(inner) => resolve(scope, inner),
        Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. } | Expr::ArraySubquery(_) => {
            Err("subquery expressions are not read".into())
        }
        Expr::Lambda { .. } | Expr::ScalarWith { .. } => {
            Err("lambdas and WITH expressions are not read".into())
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => Ok(Expr::Extract {
            part: part.clone(),
            expr: Box::new(resolve(scope, expr)?),
            time_zone: match time_zone {
                Some(t) => Some(Box::new(resolve(scope, t)?)),
                None => None,
            },
        }),
        Expr::Function(f) => {
            if f.over.is_some() {
                return Err("window functions are not read".into());
            }
            if !f.order_by.is_empty() || f.having.is_some() || f.limit.is_some() {
                return Err("aggregate ORDER BY, HAVING and LIMIT are not read".into());
            }
            let mut g = (**f).clone();
            let skip = sqlutil::date_part_position(&sqlutil::base_function_name(f));
            for (i, a) in g.args.iter_mut().enumerate() {
                if let FunctionArg::Expr(x) = a {
                    if Some(i) == skip && sqlutil::is_date_part(x) {
                        continue;
                    }
                    *x = resolve(scope, x)?;
                }
            }
            Ok(normalize_call(g))
        }
        _ => {
            let mut out = e.clone();
            for child in sqlutil::children_mut(&mut out) {
                *child = resolve(scope, child)?;
            }
            Ok(out)
        }
    }
}

fn int(n: i64) -> Expr {
    Expr::Literal(Literal::Int(n.to_string()))
}

fn case(cond: Expr, then: Expr, otherwise: Option<Expr>) -> Expr {
    Expr::Case {
        operand: None,
        branches: vec![CaseWhen {
            condition: cond,
            result: then,
        }],
        else_result: otherwise.map(Box::new),
    }
}

fn expr_args(f: &Function) -> Option<Vec<&Expr>> {
    f.args
        .iter()
        .map(|a| match a {
            FunctionArg::Expr(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn normalize_call(f: Function) -> Expr {
    let name = f.upper_name();
    if let Some(args) = expr_args(&f) {
        match (name.as_str(), args.as_slice()) {
            ("IF", [c, a, b]) => return case((*c).clone(), (*a).clone(), Some((*b).clone())),
            ("COUNTIF", [c]) if !f.distinct => {
                return Expr::function("COUNT", vec![case((*c).clone(), int(1), None)]);
            }
            _ => {}
        }
    }
    Expr::Function(Box::new(f))
}

// ================================================================================ helpers

fn key(e: &Expr) -> String {
    sqlutil::canon_sql(e)
}

fn col(name: &str) -> Expr {
    if is_plain(name) {
        Expr::Identifier(Ident::new(name))
    } else {
        Expr::Identifier(Ident::quoted(name))
    }
}

fn is_plain(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn quote_name(name: &str) -> String {
    if is_plain(name) {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', ""))
    }
}

fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::function(name, args)
}

/// Base columns (`table.column`) an expression reads.
fn base_cols(e: &Expr) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    sqlutil::walk(e, &mut |x| {
        if let Expr::CompoundIdentifier(p) = x {
            out.insert(
                p.iter()
                    .map(|i| i.value.as_str())
                    .collect::<Vec<_>>()
                    .join("."),
            );
        }
    });
    out
}

fn list(cols: &BTreeSet<String>) -> String {
    cols.iter().cloned().collect::<Vec<_>>().join(", ")
}

fn is_null(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Null))
}

fn is_zero(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Int(n)) if n == "0")
}

fn is_one(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Int(n)) if n == "1")
}

/// The aggregate call an expression is, when it is exactly one.
fn single_agg(e: &Expr) -> Option<&Function> {
    match e {
        Expr::Function(f) if sqlutil::is_aggregate_call(f) => Some(f),
        _ => None,
    }
}

fn atom_name(f: &Function) -> String {
    let name = sqlutil::base_function_name(f);
    if f.distinct && name == "COUNT" {
        "COUNT_DISTINCT".into()
    } else {
        name
    }
}

// ================================================================================ candidate

struct Cand {
    flat: Flat,
    /// (family column, literal, branch, branches)
    slice: Option<(String, Expr, usize, usize)>,
    /// key of a row-level expression -> candidate column.
    dims: BTreeMap<String, String>,
    /// key of an aggregated output -> candidate column (exact reads at the same grain).
    exact: BTreeMap<String, String>,
    /// (aggregate, key of its argument or `*`) -> candidate column.
    atoms: BTreeMap<(String, String), String>,
    count_star: Option<String>,
    /// Base columns the candidate reads anywhere.
    referenced: BTreeSet<String>,
    /// Output names of the candidate's group keys, when every key is an output.
    group_outputs: Option<BTreeSet<String>>,
}

/// Split a stacked candidate into its branches, each with its family column and literal.
fn slice_branches(branches: Vec<Flat>) -> Result<Vec<(Flat, Option<(String, Expr)>)>, String> {
    if branches.len() == 1 {
        return Ok(branches.into_iter().map(|b| (b, None)).collect());
    }
    let width = branches[0].outputs.len();
    if branches.iter().any(|b| b.outputs.len() != width) {
        return Err("the candidate's UNION ALL branches differ in width".into());
    }
    let names: Vec<String> = branches[0].outputs.iter().map(|(n, _)| n.clone()).collect();
    let family = (0..width).find(|&i| {
        let mut seen = BTreeSet::new();
        branches.iter().all(|b| match &b.outputs[i].1 {
            Expr::Literal(l) if *l != Literal::Null => seen.insert(key(&b.outputs[i].1)),
            _ => false,
        })
    });
    let Some(family) = family else {
        return Err(
            "the candidate is a UNION ALL without a literal family column to pick a branch".into(),
        );
    };
    Ok(branches
        .into_iter()
        .map(|mut b| {
            for (i, (n, _)) in b.outputs.iter_mut().enumerate() {
                *n = names[i].clone();
            }
            let lit = b.outputs[family].1.clone();
            (b, Some((names[family].clone(), lit)))
        })
        .collect())
}

impl Cand {
    fn new(flat: Flat, slice: Option<(String, Expr, usize, usize)>) -> Self {
        let mut dims = BTreeMap::new();
        let mut exact = BTreeMap::new();
        let mut atoms = BTreeMap::new();
        let mut count_star = None;
        let mut referenced = BTreeSet::new();
        for (name, e) in &flat.outputs {
            let cols = base_cols(e);
            referenced.extend(cols.iter().cloned());
            if !sqlutil::has_aggregate(e) {
                if !cols.is_empty() {
                    dims.entry(key(e)).or_insert_with(|| name.clone());
                }
                continue;
            }
            exact.entry(key(e)).or_insert_with(|| name.clone());
            let Some(f) = single_agg(e) else { continue };
            let atom = atom_name(f);
            let wildcard = matches!(f.args.as_slice(), [FunctionArg::Wildcard]);
            let arg = expr_args(f).and_then(|a| a.first().map(|x| (*x).clone()));
            let constant = arg
                .as_ref()
                .is_some_and(|a| matches!(a, Expr::Literal(l) if *l != Literal::Null));
            if (atom == "COUNT" && (wildcard || constant))
                || (atom == "SUM" && arg.as_ref().is_some_and(is_one))
            {
                count_star.get_or_insert_with(|| name.clone());
            }
            if let Some(a) = arg {
                atoms.entry((atom, key(&a))).or_insert_with(|| name.clone());
            }
        }
        for e in flat.filters.iter().chain(flat.group.iter().flatten()) {
            referenced.extend(base_cols(e));
        }
        let group_outputs = flat.group.as_ref().and_then(|keys| {
            keys.iter()
                .map(|k| {
                    let kk = key(k);
                    flat.outputs
                        .iter()
                        .find(|(_, e)| key(e) == kk)
                        .map(|(n, _)| n.to_lowercase())
                })
                .collect::<Option<BTreeSet<String>>>()
        });
        Cand {
            flat,
            slice,
            dims,
            exact,
            atoms,
            count_star,
            referenced,
            group_outputs,
        }
    }

    fn aggregated(&self) -> bool {
        self.flat.group.is_some()
    }
}

#[derive(Debug, Clone)]
struct Fail {
    kind: BreakKind,
    reason: String,
}

fn fail(kind: BreakKind, reason: impl Into<String>) -> Fail {
    Fail {
        kind,
        reason: reason.into(),
    }
}

struct Mapper<'a> {
    cand: &'a Cand,
    equal_grain: bool,
}

impl Mapper<'_> {
    /// Rewrite `e` over candidate dimensions (row-level candidate columns, or group-key columns
    /// of an aggregated candidate). Aggregates pass through. `Err` lists unmapped base columns.
    fn dims(&self, e: &Expr) -> Result<Expr, BTreeSet<String>> {
        if let Some(c) = self.cand.dims.get(&key(e)) {
            return Ok(col(c));
        }
        if let Expr::CompoundIdentifier(_) = e {
            return Err(base_cols(e));
        }
        let mut out = e.clone();
        let mut missing = BTreeSet::new();
        for child in sqlutil::children_mut(&mut out) {
            match self.dims(child) {
                Ok(x) => *child = x,
                Err(m) => missing.extend(m),
            }
        }
        if missing.is_empty() {
            Ok(out)
        } else {
            Err(missing)
        }
    }

    fn dim_fail(&self, missing: &BTreeSet<String>) -> Fail {
        if self.cand.aggregated() {
            fail(
                BreakKind::LostGrain,
                format!(
                    "needs {} as a dimension, which the candidate aggregates away",
                    list(missing)
                ),
            )
        } else if missing.iter().any(|c| self.cand.referenced.contains(c)) {
            fail(
                BreakKind::FormulaDrift,
                format!(
                    "the candidate carries {} only inside other expressions",
                    list(missing)
                ),
            )
        } else {
            fail(
                BreakKind::NoSource,
                format!("no candidate column carries {}", list(missing)),
            )
        }
    }

    fn atom_fail(&self, atom: &str, arg: &Expr) -> Fail {
        let cols = base_cols(arg);
        let shown = atom.replace('_', " ");
        if cols.is_empty() {
            return fail(
                BreakKind::NoSource,
                format!("{shown} needs a row count, which the candidate does not expose"),
            );
        }
        if !cols.iter().any(|c| self.cand.referenced.contains(c)) {
            return fail(
                BreakKind::NoSource,
                format!("no candidate column carries {}", list(&cols)),
            );
        }
        if matches!(atom, "COUNT_DISTINCT" | "AVG") {
            return fail(
                BreakKind::NonAdditiveMeasure,
                format!(
                    "{shown} over {} does not roll up from the candidate's grain, and the candidate no longer has {} as a column",
                    list(&cols),
                    list(&cols)
                ),
            );
        }
        fail(
            BreakKind::FormulaDrift,
            format!(
                "{shown} over {}: the candidate carries these columns only inside formulas that do not reproduce it",
                list(&cols)
            ),
        )
    }

    /// An expression of an aggregated legacy query over an aggregated candidate.
    fn measure(&self, e: &Expr) -> Result<Expr, Fail> {
        if self.equal_grain {
            if let Some(c) = self.cand.exact.get(&key(e)) {
                return Ok(call("ANY_VALUE", vec![col(c)]));
            }
        }
        if !sqlutil::has_aggregate(e) {
            return self.dims(e).map_err(|m| self.dim_fail(&m));
        }
        if let Some(f) = single_agg(e) {
            return self.lift(f);
        }
        let mut out = e.clone();
        for child in sqlutil::children_mut(&mut out) {
            *child = self.measure(child)?;
        }
        Ok(out)
    }

    fn count_star(&self) -> Result<Expr, Fail> {
        self.cand.count_star.as_deref().map(col).ok_or_else(|| {
            fail(
                BreakKind::NoSource,
                "rolling up a count needs a row count, which the candidate does not expose",
            )
        })
    }

    fn lift(&self, f: &Function) -> Result<Expr, Fail> {
        let atom = atom_name(f);
        let wildcard = matches!(f.args.as_slice(), [FunctionArg::Wildcard]);
        let args = expr_args(f).unwrap_or_default();
        let arg = match (wildcard, args.as_slice()) {
            (true, _) => None,
            (false, [a]) => Some(*a),
            _ => {
                return Err(fail(
                    BreakKind::Unsupported,
                    format!("{atom} with several arguments is not rolled up"),
                ))
            }
        };
        let constant = arg.is_some_and(|a| matches!(a, Expr::Literal(l) if *l != Literal::Null));
        match atom.as_str() {
            "COUNT" if arg.is_none() || constant => Ok(call("SUM", vec![self.count_star()?])),
            "SUM" => Ok(call(
                "SUM",
                vec![self.lift_sum(arg.expect("one argument"))?],
            )),
            "COUNT" => Ok(call(
                "SUM",
                vec![self.lift_count(arg.expect("one argument"))?],
            )),
            "MIN" | "MAX" => Ok(call(
                &atom,
                vec![self.lift_ext(&atom, arg.expect("one argument"))?],
            )),
            "COUNT_DISTINCT" => {
                let a = arg.expect("one argument");
                match self.dims(a) {
                    Ok(x) => {
                        let mut g = Function::new("COUNT", vec![x]);
                        g.distinct = true;
                        Ok(Expr::Function(Box::new(g)))
                    }
                    Err(_) => Err(self.atom_fail(&atom, a)),
                }
            }
            "AVG" => {
                let a = arg.expect("one argument");
                let k = key(a);
                let sum = self.cand.atoms.get(&("SUM".to_string(), k.clone()));
                let count = self.cand.atoms.get(&("COUNT".to_string(), k));
                match (sum, count) {
                    (Some(s), Some(c)) => Ok(call(
                        "SAFE_DIVIDE",
                        vec![call("SUM", vec![col(s)]), call("SUM", vec![col(c)])],
                    )),
                    _ => Err(self.atom_fail(&atom, a)),
                }
            }
            _ => Err(fail(
                BreakKind::Unsupported,
                format!(
                    "{} does not roll up by the parity rules",
                    atom.replace('_', " ")
                ),
            )),
        }
    }

    fn atom(&self, atom: &str, e: &Expr) -> Option<Expr> {
        self.cand
            .atoms
            .get(&(atom.to_string(), key(e)))
            .map(|c| col(c.as_str()))
    }

    /// `CASE` whose conditions are candidate dimensions, with each result lifted by `lift`.
    fn lift_case(
        &self,
        e: &Expr,
        lift: &dyn Fn(&Expr) -> Result<Expr, Fail>,
        default: Expr,
    ) -> Option<Result<Expr, Fail>> {
        let Expr::Case {
            operand,
            branches,
            else_result,
        } = e
        else {
            return None;
        };
        let run = || -> Result<Expr, Fail> {
            let operand = match operand {
                Some(o) => Some(Box::new(self.dims(o).map_err(|m| self.dim_fail(&m))?)),
                None => None,
            };
            let mut out = Vec::new();
            for b in branches {
                out.push(CaseWhen {
                    condition: self.dims(&b.condition).map_err(|m| self.dim_fail(&m))?,
                    result: lift(&b.result)?,
                });
            }
            let otherwise = match else_result {
                Some(x) => lift(x)?,
                None => default.clone(),
            };
            Ok(Expr::Case {
                operand,
                branches: out,
                else_result: (!is_null(&otherwise)).then(|| Box::new(otherwise)),
            })
        };
        Some(run())
    }

    /// An expression over candidate columns whose sum is the sum of `e` over a candidate row's
    /// source rows.
    fn lift_sum(&self, e: &Expr) -> Result<Expr, Fail> {
        if let Some(c) = self.atom("SUM", e) {
            return Ok(c);
        }
        if is_null(e) || is_zero(e) {
            return Ok(e.clone());
        }
        if let Some(r) = self.lift_case(e, &|x| self.lift_sum(x), Expr::null()) {
            return r;
        }
        if base_cols(e).is_empty() && !matches!(e, Expr::Literal(_)) {
            return Err(fail(
                BreakKind::Unsupported,
                "a computed constant is not summed",
            ));
        }
        match self.dims(e) {
            Ok(d) if is_one(&d) => self.count_star(),
            Ok(d) => Ok(Expr::binary(
                d,
                BinaryOperator::Multiply,
                self.count_star()?,
            )),
            Err(_) => Err(self.atom_fail("SUM", e)),
        }
    }

    fn lift_count(&self, e: &Expr) -> Result<Expr, Fail> {
        if let Some(c) = self.atom("COUNT", e) {
            return Ok(c);
        }
        if is_null(e) {
            return Ok(int(0));
        }
        if matches!(e, Expr::Literal(_)) {
            return self.count_star();
        }
        if let Some(r) = self.lift_case(e, &|x| self.lift_count(x), int(0)) {
            return r;
        }
        match self.dims(e) {
            Ok(d) => Ok(case(
                Expr::IsNull {
                    expr: Box::new(d),
                    negated: true,
                },
                self.count_star()?,
                Some(int(0)),
            )),
            Err(_) => Err(self.atom_fail("COUNT", e)),
        }
    }

    fn lift_ext(&self, atom: &str, e: &Expr) -> Result<Expr, Fail> {
        if let Some(c) = self.atom(atom, e) {
            return Ok(c);
        }
        if matches!(e, Expr::Literal(_)) {
            return Ok(e.clone());
        }
        if let Some(r) = self.lift_case(e, &|x| self.lift_ext(atom, x), Expr::null()) {
            return r;
        }
        self.dims(e).map_err(|_| self.atom_fail(atom, e))
    }
}

// ================================================================================ comparison

fn grain_names(flat: &Flat) -> Option<Vec<String>> {
    flat.group.as_ref().map(|keys| {
        let mut out: Vec<String> = keys
            .iter()
            .map(|k| {
                let cols = base_cols(k);
                if cols.is_empty() {
                    "<expression>".to_string()
                } else {
                    list(&cols)
                }
            })
            .collect();
        out.sort();
        out.dedup();
        out
    })
}

fn add_break(breaks: &mut Vec<ParityBreak>, kind: BreakKind, column: Option<&str>, reason: String) {
    let b = ParityBreak {
        kind,
        column: column.map(str::to_string),
        reason,
    };
    if !breaks.contains(&b) {
        breaks.push(b);
    }
}

/// Columns of the candidate an expression over candidate columns reads.
fn candidate_cols(e: &Expr) -> Vec<String> {
    let mut out = BTreeSet::new();
    sqlutil::walk(e, &mut |x| {
        if let Expr::Identifier(i) = x {
            let date_word =
                i.value.chars().all(|c| c.is_ascii_uppercase()) && sqlutil::is_date_part(x);
            if !date_word || i.quoted {
                out.insert(i.value.clone());
            }
        }
    });
    out.into_iter().collect()
}

fn is_direct(e: &Expr) -> bool {
    match e {
        Expr::Identifier(_) => true,
        Expr::Function(f) if f.upper_name() == "ANY_VALUE" => {
            matches!(expr_args(f).as_deref(), Some([Expr::Identifier(_)]))
        }
        _ => false,
    }
}

struct Scoped {
    filters: Vec<Expr>,
    having: Vec<Expr>,
}

/// Compare row scopes: what `V` must filter, and what cannot be rebuilt.
fn scope(
    legacy: &Flat,
    cand: &Cand,
    mapper: &Mapper,
    options: &ParityOptions,
    breaks: &mut Vec<ParityBreak>,
    assumptions: &mut Vec<String>,
) -> Scoped {
    let mut filters = Vec::new();
    if let Some((c, lit, _, _)) = &cand.slice {
        filters.push(Expr::binary(col(c), BinaryOperator::Eq, lit.clone()));
    }
    let on_keys = |s: &Src| -> BTreeSet<String> { s.on.iter().map(key).collect() };
    for n in &cand.flat.sources {
        let l = legacy.sources.iter().find(|l| l.table == n.table);
        match (l, n.kind) {
            (Some(l), _) if l.kind == n.kind && on_keys(l) == on_keys(n) => {}
            (Some(l), Some(nk)) if l.kind.is_some() && on_keys(l) == on_keys(n) => {
                match (l.kind.expect("checked"), nk) {
                    (JoinKind::Left, JoinKind::Inner) => add_break(
                        breaks,
                        BreakKind::RowScopeShrinkage,
                        None,
                        format!(
                            "the candidate inner-joins {} where the legacy query keeps unmatched rows (left join)",
                            n.table
                        ),
                    ),
                    (JoinKind::Inner, JoinKind::Left) => {
                        match match_marker(n, mapper) {
                            Some(marker) => filters.push(Expr::IsNull {
                                expr: Box::new(marker),
                                negated: true,
                            }),
                            None => add_break(
                                breaks,
                                BreakKind::ScopeMismatch,
                                None,
                                format!(
                                    "the legacy query drops rows without a match in {}, and the candidate exposes no join column of it to filter on",
                                    n.table
                                ),
                            ),
                        }
                    }
                    _ => add_break(
                        breaks,
                        BreakKind::ScopeMismatch,
                        None,
                        format!("the two queries join {} differently", n.table),
                    ),
                }
            }
            (Some(_), _) => add_break(
                breaks,
                BreakKind::ScopeMismatch,
                None,
                format!("the two queries join {} on different conditions or in another role", n.table),
            ),
            (None, None) => add_break(
                breaks,
                BreakKind::ScopeMismatch,
                None,
                format!("the candidate is built from {}, which the legacy query does not read", n.table),
            ),
            (None, Some(JoinKind::Left)) => {
                if !left_join_is_lookup(n, options) {
                    assumptions.push(format!(
                        "the candidate left-joins {}, which the legacy query does not read: this holds only if {} has at most one row per join key",
                        n.table, n.table
                    ));
                }
            }
            (None, Some(_)) => add_break(
                breaks,
                BreakKind::RowScopeShrinkage,
                None,
                format!(
                    "the candidate joins {}, which the legacy query does not read: unmatched rows are dropped and repeated keys multiply rows",
                    n.table
                ),
            ),
        }
    }
    for l in &legacy.sources {
        if cand.flat.sources.iter().any(|n| n.table == l.table) {
            continue;
        }
        match l.kind {
            Some(JoinKind::Left) => {}
            _ => add_break(
                breaks,
                BreakKind::ScopeMismatch,
                None,
                format!(
                    "the legacy query {} {}, which the candidate does not read",
                    if l.kind.is_none() {
                        "is built from"
                    } else {
                        "joins"
                    },
                    l.table
                ),
            ),
        }
    }
    let legacy_keys: BTreeSet<String> = legacy.filters.iter().map(key).collect();
    let cand_keys: BTreeSet<String> = cand.flat.filters.iter().map(key).collect();
    for f in &cand.flat.filters {
        if !legacy_keys.contains(&key(f)) {
            add_break(
                breaks,
                BreakKind::RowScopeShrinkage,
                None,
                format!(
                    "the candidate keeps only rows passing a filter on {} that the legacy query does not apply",
                    list(&base_cols(f))
                ),
            );
        }
    }
    for f in &legacy.filters {
        if cand_keys.contains(&key(f)) {
            continue;
        }
        match mapper.dims(f) {
            Ok(x) => filters.push(x),
            Err(missing) => {
                let failure = mapper.dim_fail(&missing);
                let kind = if failure.kind == BreakKind::LostGrain {
                    BreakKind::LostGrain
                } else {
                    BreakKind::ScopeMismatch
                };
                add_break(
                    breaks,
                    kind,
                    None,
                    format!(
                        "the legacy filter on {} cannot be applied: {}",
                        list(&missing),
                        failure.reason
                    ),
                );
            }
        }
    }
    let legacy_having: BTreeSet<String> = legacy.having.iter().map(key).collect();
    for h in &cand.flat.having {
        if !(mapper.equal_grain && legacy_having.contains(&key(h))) {
            add_break(
                breaks,
                BreakKind::RowScopeShrinkage,
                None,
                format!(
                    "the candidate drops groups by a HAVING condition on {} that the legacy query does not apply at its grain",
                    list(&base_cols(h))
                ),
            );
        }
    }
    let cand_having: BTreeSet<String> = cand.flat.having.iter().map(key).collect();
    let mut having = Vec::new();
    for h in &legacy.having {
        if mapper.equal_grain && cand_having.contains(&key(h)) {
            continue;
        }
        let lifted = if cand.aggregated() {
            mapper.measure(h)
        } else {
            mapper.dims(h).map_err(|m| mapper.dim_fail(&m))
        };
        match lifted {
            Ok(x) => having.push(x),
            Err(failure) => add_break(
                breaks,
                failure.kind,
                None,
                format!(
                    "the legacy HAVING condition cannot be rebuilt: {}",
                    failure.reason
                ),
            ),
        }
    }
    Scoped { filters, having }
}

/// A candidate column that is non-null exactly when the left join to `src` matched.
fn match_marker(src: &Src, mapper: &Mapper) -> Option<Expr> {
    let prefix = format!("{}.", src.table);
    for c in &src.on {
        if let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = c
        {
            for side in [left, right] {
                let cols = base_cols(side);
                if matches!(**side, Expr::CompoundIdentifier(_))
                    && cols.iter().all(|c| c.starts_with(&prefix))
                {
                    if let Ok(x) = mapper.dims(side) {
                        return Some(x);
                    }
                }
            }
        }
    }
    None
}

fn left_join_is_lookup(src: &Src, options: &ParityOptions) -> bool {
    let prefix = format!("{}.", src.table);
    let mut joined: BTreeSet<String> = BTreeSet::new();
    for c in &src.on {
        if let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = c
        {
            for side in [left, right] {
                if let Expr::CompoundIdentifier(_) = **side {
                    for c in base_cols(side) {
                        if let Some(name) = c.strip_prefix(&prefix) {
                            joined.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }
    let last = src.table.rsplit('.').next().unwrap_or(&src.table);
    options
        .unique_keys
        .iter()
        .filter(|(t, _)| {
            t.eq_ignore_ascii_case(&src.table)
                || t.rsplit('.').next().unwrap_or(t).eq_ignore_ascii_case(last)
        })
        .flat_map(|(_, keys)| keys)
        .any(|k| !k.is_empty() && k.iter().all(|c| joined.contains(&c.to_lowercase())))
}

fn compare(legacy: &Flat, cand: &Cand, options: &ParityOptions) -> ParityReport {
    let mut breaks: Vec<ParityBreak> = Vec::new();
    let mut assumptions: Vec<String> = Vec::new();
    let mask: Option<BTreeSet<String>> = options
        .columns
        .as_ref()
        .map(|c| c.iter().map(|x| x.to_lowercase()).collect());
    let mut mapper = Mapper {
        cand,
        equal_grain: false,
    };

    // ---- grain
    let legacy_key_exprs: Vec<Expr> = legacy.group.clone().unwrap_or_default();
    let key_names: BTreeMap<String, String> = legacy
        .outputs
        .iter()
        .filter(|(_, e)| {
            legacy
                .group
                .as_ref()
                .is_some_and(|g| g.iter().any(|k| key(k) == key(e)))
        })
        .map(|(n, e)| (key(e), n.clone()))
        .collect();
    let mut v_keys: Vec<Expr> = Vec::new();
    let mut grain_ok = true;
    let mut grain_kind = BreakKind::LostGrain;
    if legacy.group.is_none() && cand.aggregated() {
        grain_ok = false;
        add_break(
            &mut breaks,
            BreakKind::LostGrain,
            None,
            "the legacy table has one row per source row, but the candidate aggregates".into(),
        );
    }
    for k in &legacy_key_exprs {
        match mapper.dims(k) {
            Ok(x) => v_keys.push(x),
            Err(missing) => {
                let failure = mapper.dim_fail(&missing);
                let kind = if cand.aggregated() {
                    BreakKind::LostGrain
                } else {
                    failure.kind
                };
                if grain_ok {
                    grain_kind = kind;
                }
                grain_ok = false;
                add_break(
                    &mut breaks,
                    kind,
                    key_names.get(&key(k)).map(String::as_str),
                    format!("the legacy grain {}", failure.reason),
                );
            }
        }
    }
    if grain_ok && legacy.group.is_some() && cand.aggregated() {
        let mapped: Option<BTreeSet<String>> = v_keys
            .iter()
            .map(|k| match k {
                Expr::Identifier(i) => Some(i.value.to_lowercase()),
                _ => None,
            })
            .collect();
        mapper.equal_grain = matches!((&mapped, &cand.group_outputs), (Some(a), Some(b)) if a == b);
    }

    // ---- row scope
    let scoped = scope(
        legacy,
        cand,
        &mapper,
        options,
        &mut breaks,
        &mut assumptions,
    );

    // ---- columns
    let mut columns = Vec::new();
    let mut ignored = Vec::new();
    let mut select_items: Vec<(String, Expr, bool)> = Vec::new();
    for (name, e) in &legacy.outputs {
        let is_key = key_names.contains_key(&key(e)) && legacy.group.is_some();
        let measure = sqlutil::has_aggregate(e);
        let role = if is_key {
            "key"
        } else if measure {
            "measure"
        } else {
            "dimension"
        };
        if !is_key
            && mask
                .as_ref()
                .is_some_and(|m| !m.contains(&name.to_lowercase()))
        {
            ignored.push(name.clone());
            continue;
        }
        let result = if !grain_ok && legacy.group.is_some() && !is_key {
            Err(fail(
                grain_kind,
                "the legacy grain cannot be rebuilt from the candidate",
            ))
        } else if cand.aggregated() && legacy.group.is_some() {
            mapper.measure(e).map_err(|f| {
                if !mapper.equal_grain && cand.exact.contains_key(&key(e)) {
                    fail(
                        BreakKind::NonAdditiveMeasure,
                        "the candidate carries this measure only at another grain, where it does not roll up, and does not expose its additive parts",
                    )
                } else {
                    f
                }
            })
        } else if cand.aggregated() {
            Err(fail(
                BreakKind::LostGrain,
                "the legacy table has one row per source row, but the candidate aggregates",
            ))
        } else {
            mapper.dims(e).map_err(|m| mapper.dim_fail(&m))
        };
        match result {
            Ok(x) => {
                let status = if is_direct(&x) {
                    ColumnStatus::Direct
                } else {
                    ColumnStatus::Derived
                };
                let reason = match status {
                    ColumnStatus::Direct => "read from one candidate column",
                    _ if measure && cand.aggregated() => {
                        "re-aggregated from additive candidate columns"
                    }
                    _ => "computed from candidate columns",
                };
                columns.push(ColumnParity {
                    column: name.clone(),
                    status,
                    role: role.into(),
                    derivation: Some(expr_to_sql(&x)),
                    candidate_columns: candidate_cols(&x),
                    kind: None,
                    reason: reason.into(),
                });
                select_items.push((name.clone(), x, measure));
            }
            Err(f) => {
                let status = if f.kind == BreakKind::Unsupported {
                    ColumnStatus::Unknown
                } else {
                    ColumnStatus::Broken
                };
                if status == ColumnStatus::Broken && grain_ok {
                    add_break(&mut breaks, f.kind, Some(name), f.reason.clone());
                }
                columns.push(ColumnParity {
                    column: name.clone(),
                    status,
                    role: role.into(),
                    derivation: None,
                    candidate_columns: Vec::new(),
                    kind: Some(f.kind),
                    reason: f.reason,
                });
            }
        }
    }
    if let Some(mask) = &mask {
        for m in mask {
            if !legacy
                .outputs
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(m))
            {
                columns.push(ColumnParity {
                    column: m.clone(),
                    status: ColumnStatus::Unknown,
                    role: "dimension".into(),
                    derivation: None,
                    candidate_columns: Vec::new(),
                    kind: None,
                    reason: "not an output column of the legacy query".into(),
                });
            }
        }
    }

    let derivation_sql = (grain_ok && !select_items.is_empty()).then(|| {
        build_v(
            &select_items,
            legacy.group.as_ref().map(|_| v_keys.as_slice()),
            &scoped,
            &quote_table(&options.candidate_table),
        )
    });
    let reconciliation_sql = derivation_sql
        .as_ref()
        .and_then(|v| reconcile_sql(legacy, &key_names, &select_items, v, options));
    breaks.sort_by(|a, b| (a.kind, &a.column, &a.reason).cmp(&(b.kind, &b.column, &b.reason)));
    ParityReport {
        verdict: Verdict::Derivable,
        reason: String::new(),
        legacy_grain: grain_names(legacy),
        candidate_grain: grain_names(&cand.flat),
        candidate_slice: cand.slice.as_ref().map(|(c, _, b, n)| CandidateSlice {
            column: c.clone(),
            branch: *b,
            branches: *n,
        }),
        columns,
        ignored_columns: ignored,
        breaks,
        assumptions,
        derivation_sql,
        reconciliation_sql,
        proof: None,
    }
}

// ================================================================================ SQL

fn quote_table(name: &str) -> String {
    format!("`{}`", name.replace('`', ""))
}

fn build_v(
    items: &[(String, Expr, bool)],
    keys: Option<&[Expr]>,
    scoped: &Scoped,
    from: &str,
) -> String {
    let select: Vec<String> = items
        .iter()
        .map(|(n, e, _)| {
            let sql = expr_to_sql(e);
            if matches!(e, Expr::Identifier(i) if i.value == *n) {
                sql
            } else {
                format!("{sql} AS {}", quote_name(n))
            }
        })
        .collect();
    let mut sql = format!("SELECT {} FROM {from}", select.join(", "));
    if !scoped.filters.is_empty() {
        let w: Vec<String> = scoped.filters.iter().map(expr_to_sql).collect();
        sql.push_str(&format!(" WHERE {}", w.join(" AND ")));
    }
    if let Some(keys) = keys {
        if !keys.is_empty() {
            let g: Vec<String> = keys.iter().map(expr_to_sql).collect();
            sql.push_str(&format!(" GROUP BY {}", g.join(", ")));
        }
    }
    if !scoped.having.is_empty() {
        let h: Vec<String> = scoped.having.iter().map(expr_to_sql).collect();
        sql.push_str(&format!(" HAVING {}", h.join(" AND ")));
    }
    sql
}

fn reconcile_sql(
    legacy: &Flat,
    key_names: &BTreeMap<String, String>,
    items: &[(String, Expr, bool)],
    v: &str,
    options: &ParityOptions,
) -> Option<String> {
    let legacy_table = quote_table(&options.legacy_table);
    let group = legacy.group.as_ref();
    let keyed =
        group.is_some_and(|g| !g.is_empty() && g.iter().all(|k| key_names.contains_key(&key(k))));
    let key_cols: Vec<String> = group
        .map(|g| {
            let mut seen = BTreeSet::new();
            g.iter()
                .filter_map(|k| key_names.get(&key(k)).cloned())
                .filter(|n| seen.insert(n.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let compared: Vec<&(String, Expr, bool)> = items
        .iter()
        .filter(|(n, _, _)| !key_cols.iter().any(|k| k.eq_ignore_ascii_case(n)))
        .collect();
    let sql = if keyed {
        let keys = key_cols
            .iter()
            .map(|k| quote_name(k))
            .collect::<Vec<_>>()
            .join(", ");
        let cols: Vec<String> = compared.iter().map(|(n, _, _)| quote_name(n)).collect();
        let side = |from: &str| {
            let mut s = format!("SELECT TO_JSON_STRING(STRUCT({keys})) AS kumo_key");
            for c in &cols {
                s.push_str(&format!(", {c}"));
            }
            format!("{s} FROM {from}")
        };
        let mut checks = vec![
            "COUNTIF(c.kumo_key IS NULL) AS rows_only_in_legacy".to_string(),
            "COUNTIF(l.kumo_key IS NULL) AS rows_only_in_candidate".to_string(),
            "COUNTIF(l.kumo_key IS NOT NULL AND c.kumo_key IS NOT NULL) AS rows_matched"
                .to_string(),
        ];
        for (n, _, measure) in &compared {
            let q = quote_name(n);
            let differs = match options.tolerance {
                Some(t) if *measure && t.is_finite() && t >= 0.0 => format!(
                    "(l.{q} IS DISTINCT FROM c.{q} AND NOT COALESCE(ABS(l.{q} - c.{q}) <= {t}, FALSE))"
                ),
                _ => format!("l.{q} IS DISTINCT FROM c.{q}"),
            };
            let alias = quote_name(&format!("{}_mismatches", n.to_lowercase()));
            checks.push(format!(
                "COUNTIF(l.kumo_key IS NOT NULL AND c.kumo_key IS NOT NULL AND {differs}) AS {alias}"
            ));
        }
        format!(
            "WITH legacy_rows AS ({}), candidate_rows AS ({}) SELECT {} FROM legacy_rows AS l FULL OUTER JOIN candidate_rows AS c ON l.kumo_key = c.kumo_key",
            side(&legacy_table),
            side(&format!("({v})")),
            checks.join(", ")
        )
    } else {
        let cols: Vec<String> = items.iter().map(|(n, _, _)| quote_name(n)).collect();
        let side = |from: &str| {
            format!(
                "SELECT TO_JSON_STRING(STRUCT({})) AS kumo_row, COUNT(*) AS kumo_n FROM {from} GROUP BY kumo_row",
                cols.join(", ")
            )
        };
        format!(
            "WITH legacy_rows AS ({}), candidate_rows AS ({}) SELECT COUNTIF(COALESCE(l.kumo_n, 0) != COALESCE(c.kumo_n, 0)) AS differing_rows, SUM(COALESCE(l.kumo_n, 0)) AS legacy_row_count, SUM(COALESCE(c.kumo_n, 0)) AS candidate_row_count FROM legacy_rows AS l FULL OUTER JOIN candidate_rows AS c ON l.kumo_row = c.kumo_row",
            side(&legacy_table),
            side(&format!("({v})"))
        )
    };
    kumosql_sql::validate_readonly_query(&sql).ok().map(|_| sql)
}

// ================================================================================ verdict

fn finish(
    report: &mut ParityReport,
    legacy_sql: &str,
    candidate_sql: &str,
    options: &ParityOptions,
) {
    let evaluated: Vec<&ColumnParity> = report
        .columns
        .iter()
        .filter(|c| matches!(c.status, ColumnStatus::Direct | ColumnStatus::Derived))
        .collect();
    let unknown_cols = report
        .columns
        .iter()
        .any(|c| c.status == ColumnStatus::Unknown);
    if !report.breaks.is_empty() {
        report.verdict = Verdict::Broken;
        let kinds: BTreeSet<&str> = report
            .breaks
            .iter()
            .map(|b| match b.kind {
                BreakKind::LostGrain => "lost grain",
                BreakKind::NonAdditiveMeasure => "non-additive measure at another grain",
                BreakKind::RowScopeShrinkage => "row scope shrinkage",
                BreakKind::ScopeMismatch => "row scope mismatch",
                BreakKind::FormulaDrift => "formula drift",
                BreakKind::NoSource => "no source",
                BreakKind::Unsupported => "unsupported",
            })
            .collect();
        report.reason = format!(
            "the candidate cannot show what the legacy table shows: {}",
            kinds.into_iter().collect::<Vec<_>>().join(", ")
        );
        return;
    }
    if unknown_cols || evaluated.is_empty() {
        report.verdict = Verdict::Unknown;
        report.reason = if evaluated.is_empty() {
            "no legacy column was compared".into()
        } else {
            "some legacy columns use shapes the parity rules do not read".into()
        };
        return;
    }
    report.verdict = Verdict::Derivable;
    report.reason = "every compared legacy column has a derivation from the candidate; run the reconciliation SQL to check it on live data".into();
    if !options.prove {
        return;
    }
    let Some(v) = &report.derivation_sql else {
        return;
    };
    let names: Vec<String> = evaluated.iter().map(|c| quote_name(&c.column)).collect();
    let left = format!(
        "SELECT {} FROM ({}) AS kumo_legacy",
        names.join(", "),
        legacy_sql.trim().trim_end_matches(';')
    );
    let inline = format!(
        "({}) AS kumo_candidate",
        candidate_sql.trim().trim_end_matches(';')
    );
    let right = v.replacen(&quote_table(&options.candidate_table), &inline, 1);
    let schema = (!options.schema.is_empty()).then(|| {
        let mut s = ProverSchema::new();
        for (table, cols) in &options.schema {
            let mut t = TableSchema::new(cols.iter().map(|c| c.to_lowercase()));
            for k in options.unique_keys.get(table).into_iter().flatten() {
                t = t.with_unique_key(k.iter().map(|c| c.to_lowercase()));
            }
            s.add_table(table, t);
        }
        s
    });
    let opts = ProveOptions {
        schema,
        counterexamples: false,
        conditional: false,
        timeout: Some(options.prove_timeout),
        ..ProveOptions::default()
    };
    let result = prove_equivalent(&left, &right, &opts);
    // The label mirrors the prover's own serialization; the verdict below reads only the
    // admission decision.
    let status = serde_json::to_value(result.status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into());
    report.proof = Some(ParityProof {
        status,
        method: result.proof_method.clone(),
        assumptions: result.assumptions.clone(),
        timed_out: result.timed_out,
    });
    // `parity` is claimed only when the admission policy trusts the proof: an unconditional
    // proof whose premises are discharged. Declared keys and columns authorize nothing here.
    let admission = result.admission(&left, &right, &opts, &AdmissionPolicy::default());
    if admission.permitted && report.assumptions.is_empty() {
        report.verdict = Verdict::Parity;
        report.reason =
            "the prover confirms that the derivation over the candidate returns the legacy table"
                .into();
    } else if result.status == EquivalenceStatus::NotEquivalent {
        report.verdict = Verdict::Unknown;
        report.reason = "the derivation was built by the parity rules, but the prover reports a difference; run the reconciliation SQL".into();
    }
}
