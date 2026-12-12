//! BigQuery-specific static checks: mistakes BigQuery rejects or silently gets wrong, found from the
//! text alone (and, where a rule needs them, the columns the caller knows for the tables it names).
//! Nothing here reaches the network.
//!
//! [`run_static_checks`] returns findings (`{check, what, fix}`) and gaps (`(what, reason)` for what
//! a rule could not decide). A rule reports a problem only when it is certain; when it is not, it says
//! nothing about that spot, or counts it as a gap.
//!
//! | rule               | what it finds |
//! |--------------------|---------------|
//! | `reserved_alias`   | a GoogleSQL reserved keyword used unquoted as a column, table, CTE or offset alias |
//! | `subquery`         | a correlated subquery BigQuery cannot de-correlate (in a JOIN condition, with `LIMIT`, or correlated only by an inequality), and an `IN (SELECT ...)` inside a JOIN condition |
//! | `not_in_null`      | `NOT IN` over a list holding NULL, or over a subquery column that may hold NULL |
//! | `limit_reread`     | `LIMIT` without `ORDER BY` in a CTE that is read more than once |
//! | `duplicate_column` | two output columns with one name (`t.*` plus an alias `t` already has) |
//! | `case_branch`      | a `CASE` branch (or `ELSE`) that can never be reached |
//! | `system_time`      | `FOR SYSTEM_TIME AS OF` on only some references to one table |
//! | `cte_shadow`       | a CTE named like a column of another table in scope, so the column reads as the CTE's STRUCT |
//! | `partition_pruning`| a filter on a partitioned table BigQuery cannot prune with (`CAST(d AS STRING) IN ...`), and, as `partition_filter_required`, a table that requires a partition filter read without one it accepts ([`crate::partition_pruning`]; silent when the partitioning is not known) |
//!
//! The optional [`StaticCheckContext::column_is_nullable`] hook answers whether a column can be NULL
//! (from a schema snapshot, say); without it, `not_in_null` reports that it could not decide. The
//! optional [`StaticCheckContext::partitioning`] hook gives a table's partitioning (schema snapshot,
//! Dataform config, saved table metadata); without it, or for a table it does not describe,
//! `partition_pruning` says nothing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};

use indexmap::IndexMap;
use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, query_to_sql};
use kumosql_sql::token::{tokenize, TokenKind};
use serde::{Deserialize, Serialize};

use crate::infer::TypeCatalog;
use crate::signatures as sig;

/// GoogleSQL reserved keywords: these cannot be used as an identifier unless enclosed in backticks.
/// Source: the "Reserved keywords" list of the GoogleSQL lexical structure reference; GRAPH_TABLE,
/// only in the ZetaSQL copy, is left out so that a word is reported only when BigQuery rejects it.
pub const RESERVED_KEYWORDS: [&str; 96] = [
    "ALL",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "ASSERT_ROWS_MODIFIED",
    "AT",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COLLATE",
    "CONTAINS",
    "CREATE",
    "CROSS",
    "CUBE",
    "CURRENT",
    "DEFAULT",
    "DEFINE",
    "DESC",
    "DISTINCT",
    "ELSE",
    "END",
    "ENUM",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXISTS",
    "EXTRACT",
    "FALSE",
    "FETCH",
    "FOLLOWING",
    "FOR",
    "FROM",
    "FULL",
    "GROUP",
    "GROUPING",
    "GROUPS",
    "HASH",
    "HAVING",
    "IF",
    "IGNORE",
    "IN",
    "INNER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "LATERAL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LOOKUP",
    "MERGE",
    "NATURAL",
    "NEW",
    "NO",
    "NOT",
    "NULL",
    "NULLS",
    "OF",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRECEDING",
    "PROTO",
    "QUALIFY",
    "RANGE",
    "RECURSIVE",
    "RESPECT",
    "RIGHT",
    "ROLLUP",
    "ROWS",
    "SELECT",
    "SET",
    "SOME",
    "STRUCT",
    "TABLESAMPLE",
    "THEN",
    "TO",
    "TREAT",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNNEST",
    "USING",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHIN",
];

/// Whether `word` is a reserved keyword (case-insensitive).
pub fn is_reserved_keyword(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    RESERVED_KEYWORDS.contains(&upper.as_str())
}

/// The rule names, in the order they run.
pub const RULES: [&str; 9] = [
    "reserved_alias",
    "subquery",
    "not_in_null",
    "limit_reread",
    "duplicate_column",
    "case_branch",
    "system_time",
    "cte_shadow",
    "partition_pruning",
];

type NullableHook<'a> = Box<dyn Fn(&str, &str) -> Option<bool> + 'a>;
type PartitionHook<'a> =
    Box<dyn Fn(&TableName) -> Option<crate::partition_pruning::Partitioning> + 'a>;

/// What the rules may read besides the SQL: the columns of the tables it names (lower-case dotted
/// table key → column names) and an optional nullability hook `(table key, column) -> Option<bool>`.
#[derive(Default)]
pub struct StaticCheckContext<'a> {
    pub tables: BTreeMap<String, Vec<String>>,
    pub column_is_nullable: Option<NullableHook<'a>>,
    /// The partitioning of a table the query reads, when it is known.
    pub partitioning: Option<PartitionHook<'a>>,
    /// Script variables (`DECLARE`) a filter may compare with: constants for partition pruning.
    pub variables: Vec<String>,
}

impl<'a> StaticCheckContext<'a> {
    pub fn new() -> Self {
        StaticCheckContext::default()
    }

    /// Declare the columns of a table.
    pub fn with_table(mut self, name: &str, columns: &[&str]) -> Self {
        self.tables.insert(
            name.replace('`', "").trim().to_lowercase(),
            columns.iter().map(|c| (*c).to_string()).collect(),
        );
        self
    }

    /// Set the nullability hook.
    pub fn with_nullability(mut self, hook: impl Fn(&str, &str) -> Option<bool> + 'a) -> Self {
        self.column_is_nullable = Some(Box::new(hook));
        self
    }

    /// Set the partitioning hook (see [`crate::partition_pruning`]).
    pub fn with_partitioning(
        mut self,
        hook: impl Fn(&TableName) -> Option<crate::partition_pruning::Partitioning> + 'a,
    ) -> Self {
        self.partitioning = Some(Box::new(hook));
        self
    }

    /// Columns and nullability from a type catalog.
    pub fn from_catalog(catalog: &'a TypeCatalog) -> Self {
        let tables = catalog
            .tables()
            .iter()
            .map(|(k, cols)| (k.clone(), cols.iter().map(|c| c.name.clone()).collect()))
            .collect();
        StaticCheckContext {
            tables,
            column_is_nullable: Some(Box::new(move |table, column| {
                catalog.column_nullable(table, column)
            })),
            partitioning: None,
            variables: Vec::new(),
        }
    }

    /// The table key a spelling finds: the exact name, else the one table whose name ends with it.
    pub fn resolve(&self, spelled: &str) -> Option<&str> {
        let key = spelled.replace('`', "").trim().to_lowercase();
        if let Some((k, _)) = self.tables.get_key_value(&key) {
            return Some(k);
        }
        let suffix = format!(".{key}");
        let mut owners = self.tables.keys().filter(|k| k.ends_with(&suffix));
        match (owners.next(), owners.next()) {
            (Some(k), None) => Some(k),
            _ => None,
        }
    }

    fn columns(&self, spelled: &str) -> Option<&Vec<String>> {
        let key = self.resolve(spelled)?;
        self.tables.get(key).filter(|c| !c.is_empty())
    }
}

/// One certain problem.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StaticFinding {
    pub check: String,
    pub what: String,
    pub fix: String,
}

/// The findings and gaps of [`run_static_checks`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticCheckResult {
    pub findings: Vec<StaticFinding>,
    pub gaps: Vec<(String, String)>,
}

impl StaticCheckResult {
    /// The findings of one rule.
    pub fn of(&self, check: &str) -> Vec<&StaticFinding> {
        self.findings.iter().filter(|f| f.check == check).collect()
    }
}

struct Ctx<'c, 'a> {
    ctx: &'c StaticCheckContext<'a>,
    findings: Vec<StaticFinding>,
    gaps: IndexMap<String, Vec<String>>,
}

impl Ctx<'_, '_> {
    fn find(&mut self, check: &str, what: String, fix: String) {
        self.findings.push(StaticFinding {
            check: check.to_string(),
            what: clip(&what, 240),
            fix: clip(&fix, 200),
        });
    }

    fn gap(&mut self, what: &str, reason: &str) {
        self.gaps
            .entry(what.to_string())
            .or_default()
            .push(reason.to_string());
    }
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        let cut: String = text.chars().take(limit.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

/// Run every rule on the SQL: findings and gaps. A rule that fails to run is a gap, never a finding.
/// SQL that does not parse is checked only for reserved keywords used as aliases (when quoting them
/// makes it parse); otherwise it is one gap.
pub fn run_static_checks(sql: &str, ctx: &StaticCheckContext<'_>) -> StaticCheckResult {
    let mut state = Ctx {
        ctx,
        findings: Vec::new(),
        gaps: IndexMap::new(),
    };
    let input = match crate::sqlx::prepare(sql) {
        Ok(input) => input,
        Err(error) => {
            state.gap("static checks not run", &error.message());
            return finish(state);
        }
    };
    let sql = input.sql.as_ref();
    let statements = match kumosql_sql::parse_statements(sql) {
        Ok(statements) => Some(statements),
        Err(error) => match repair_reserved(sql) {
            Ok((statements, uses)) => {
                for (word, kind) in uses {
                    state.find(
                        "reserved_alias",
                        format!(
                            "{} is a reserved GoogleSQL keyword and is used unquoted as a {kind}; BigQuery rejects it",
                            word.to_ascii_uppercase()
                        ),
                        format!(
                            "Quote it with backticks (`{word}`) or rename it (for example {}_value).",
                            word.to_lowercase()
                        ),
                    );
                }
                Some(statements)
            }
            Err(()) => {
                state.gap(
                    "static checks not run",
                    &format!("the query does not parse ({})", error.message()),
                );
                None
            }
        },
    };
    for statement in statements.iter().flatten() {
        if let Some(query) = statement.query() {
            run_rules(query, &mut state);
        }
    }
    finish(state)
}

/// Run the rules on a parsed query (the reserved-alias rule needs the text: a parsed query has no
/// unquoted reserved alias).
pub fn run_static_checks_ast(query: &Query, ctx: &StaticCheckContext<'_>) -> StaticCheckResult {
    let mut state = Ctx {
        ctx,
        findings: Vec::new(),
        gaps: IndexMap::new(),
    };
    run_rules(query, &mut state);
    finish(state)
}

fn finish(state: Ctx<'_, '_>) -> StaticCheckResult {
    let gaps = state
        .gaps
        .into_iter()
        .map(|(what, reasons)| {
            let label = if reasons.len() > 1 {
                format!("{} {what}", reasons.len())
            } else {
                what
            };
            (label, reasons[0].clone())
        })
        .collect();
    StaticCheckResult {
        findings: state.findings,
        gaps,
    }
}

/// One rule: it reads the query and records findings and gaps.
type Rule = fn(&Query, &mut Ctx<'_, '_>);

fn run_rules(query: &Query, state: &mut Ctx<'_, '_>) {
    let rules: [(&str, Rule); 8] = [
        ("subquery", subqueries),
        ("not_in_null", not_in_null),
        ("limit_reread", limit_reread),
        ("duplicate_column", duplicate_columns),
        ("case_branch", case_branches),
        ("system_time", system_time),
        ("cte_shadow", cte_shadow),
        ("partition_pruning", partition_pruning),
    ];
    for (name, rule) in rules {
        let outcome = catch_unwind(AssertUnwindSafe(|| rule(query, state)));
        if outcome.is_err() {
            state.gap(&format!("static check {name}"), "could not run");
        }
    }
}

// ------------------------------------------------------------------ 9. partition pruning

fn partition_pruning(query: &Query, state: &mut Ctx<'_, '_>) {
    let Some(hook) = state.ctx.partitioning.as_ref() else {
        return; // no partitioning known: silence, never a guess
    };
    let lookup = |table: &TableName| hook(table);
    let (issues, gaps) =
        crate::partition_pruning::check_query(query, &lookup, &state.ctx.variables);
    for issue in issues {
        let finding = issue.finding();
        state.findings.push(StaticFinding {
            check: issue.check().to_string(),
            what: finding["what"].as_str().unwrap_or_default().to_string(),
            fix: finding["fix"].as_str().unwrap_or_default().to_string(),
        });
    }
    for (what, reason) in gaps {
        state.gap(&what, &reason);
    }
}

// ------------------------------------------------------------------ 1. reserved aliases

const MARKER: &str = "__kumo_reserved_";

/// `(word, kind)` of every reserved word used as an alias.
type AliasUses = Vec<(String, &'static str)>;

/// The statements of the quoted text and the reserved words used as aliases.
type Repaired = (Vec<Statement>, AliasUses);

/// Quote, one at a time, the unquoted reserved words the parser stops at, until the text parses.
/// Every quoted word must end up as an alias (a later use of the same word, such as a CTE read by
/// its name, is that alias); otherwise nothing is certain. Returns the statements of the quoted text
/// and the `(word, kind)` of every alias.
fn repair_reserved(sql: &str) -> Result<Repaired, ()> {
    if sql.contains(MARKER) {
        return Err(());
    }
    let mut text = sql.to_string();
    let mut words: Vec<(String, String)> = Vec::new(); // (marker, word)
    for _ in 0..32 {
        match kumosql_sql::parse_statements(&text) {
            Ok(statements) => {
                if words.is_empty() {
                    return Err(());
                }
                let mut aliases: Vec<(String, &'static str)> = Vec::new();
                for s in &statements {
                    if let Some(q) = s.query() {
                        alias_positions(q, &mut aliases);
                    }
                }
                aliases.retain(|(name, _)| name.starts_with(MARKER));
                if words
                    .iter()
                    .any(|(marker, _)| !aliases.iter().any(|(name, _)| name == marker))
                {
                    return Err(()); // a reserved word that is not an alias: not this rule's to judge
                }
                let uses = aliases
                    .into_iter()
                    .filter_map(|(name, kind)| {
                        words
                            .iter()
                            .find(|(marker, _)| *marker == name)
                            .map(|(_, word)| (word.clone(), kind))
                    })
                    .collect();
                let mut quoted = text.clone();
                for (marker, word) in &words {
                    quoted = quoted.replace(marker.as_str(), &format!("`{word}`"));
                }
                let statements = kumosql_sql::parse_statements(&quoted).map_err(|_| ())?;
                return Ok((statements, uses));
            }
            Err(error) => {
                let span = error.span().ok_or(())?;
                let tokens = tokenize(&text).map_err(|_| ())?;
                let token = tokens
                    .iter()
                    .find(|t| t.span.start == span.start && t.span.end > t.span.start)
                    .ok_or(())?;
                if token.kind != TokenKind::Word || !is_reserved_keyword(&token.text) {
                    return Err(());
                }
                let marker = match words
                    .iter()
                    .find(|(_, w)| w.eq_ignore_ascii_case(&token.text))
                {
                    Some((marker, _)) => marker.clone(),
                    None => {
                        let marker = format!("{MARKER}{}__", words.len());
                        words.push((marker.clone(), token.text.clone()));
                        marker
                    }
                };
                text.replace_range(token.span.start..token.span.end, &marker);
            }
        }
    }
    Err(())
}

/// Every name in an alias position of a query, with its kind.
fn alias_positions(q: &Query, out: &mut Vec<(String, &'static str)>) {
    struct Aliases<'o>(&'o mut Vec<(String, &'static str)>);
    impl Visitor for Aliases<'_> {
        fn visit_query(&mut self, q: &Query) {
            if let Some(with) = &q.with {
                for cte in &with.ctes {
                    self.0.push((cte.name.value.clone(), "CTE name"));
                }
            }
            for pipe in &q.pipes {
                match pipe {
                    PipeOperator::As(a) => self.0.push((a.value.clone(), "table alias")),
                    PipeOperator::Select { items, .. }
                    | PipeOperator::Extend(items)
                    | PipeOperator::Window(items) => items_aliases(items, self.0),
                    PipeOperator::Aggregate {
                        items, group_by, ..
                    } => {
                        for item in items.iter().chain(group_by) {
                            if let Some(a) = &item.alias {
                                self.0.push((a.value.clone(), "column alias"));
                            }
                        }
                    }
                    PipeOperator::Rename(pairs) => {
                        for (_, new) in pairs {
                            self.0.push((new.value.clone(), "column alias"));
                        }
                    }
                    PipeOperator::Call { alias: Some(a), .. } => {
                        self.0.push((a.value.clone(), "table alias"))
                    }
                    _ => {}
                }
            }
        }
        fn visit_select(&mut self, s: &Select) {
            items_aliases(&s.projection, self.0);
        }
        fn visit_table_factor(&mut self, f: &TableFactor) {
            if let Some(a) = f.alias() {
                self.0.push((a.value.clone(), "table alias"));
            }
            if let TableFactor::Unnest {
                with_offset: Some(Some(o)),
                ..
            } = f
            {
                self.0.push((o.value.clone(), "offset alias"));
            }
        }
        fn visit_expr(&mut self, e: &Expr) {
            if let Expr::Struct { fields, .. } = e {
                for f in fields {
                    if let Some(a) = &f.alias {
                        self.0.push((a.value.clone(), "field alias"));
                    }
                }
            }
        }
    }
    fn items_aliases(items: &[SelectItem], out: &mut Vec<(String, &'static str)>) {
        for item in items {
            match item {
                SelectItem::Expr { alias: Some(a), .. } => {
                    out.push((a.value.clone(), "column alias"))
                }
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    for r in &o.replace {
                        if let Some(a) = &r.alias {
                            out.push((a.value.clone(), "column alias"));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    walk_query(q, &mut Aliases(out));
}

// ------------------------------------------------------------------ shared helpers

fn folded(s: &str) -> String {
    s.to_lowercase()
}

/// The FROM and JOIN sources of a select, in order.
fn sources(from: &[TableWithJoins]) -> Vec<&TableFactor> {
    let mut out = Vec::new();
    for twj in from {
        out.push(&twj.relation);
        out.extend(twj.joins.iter().map(|j| &j.relation));
    }
    out
}

fn source_name(f: &TableFactor) -> String {
    if let Some(a) = f.alias() {
        return folded(&a.value);
    }
    match f {
        TableFactor::Table { name, .. } => folded(&name.base_name()),
        _ => String::new(),
    }
}

fn is_cte_reference(name: &ObjectName) -> bool {
    name.parts().len() == 1
}

fn spelled(name: &ObjectName) -> String {
    folded(&name.dotted())
}

/// Every CTE of the tree by lower name (the last definition of a name wins).
fn all_ctes(q: &Query) -> HashMap<String, (&Query, bool)> {
    let mut out = HashMap::new();
    collect_ctes(q, &mut out);
    out
}

fn collect_ctes<'q>(q: &'q Query, out: &mut HashMap<String, (&'q Query, bool)>) {
    for_each_query(q, &mut |query| {
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                out.insert(folded(&cte.name.value), (&*cte.query, with.recursive));
            }
        }
    });
}

/// Call `f` on every query of the tree (CTE bodies, derived tables and expression subqueries).
fn for_each_query<'q>(q: &'q Query, f: &mut dyn FnMut(&'q Query)) {
    f(q);
    if let Some(with) = &q.with {
        for cte in &with.ctes {
            for_each_query(&cte.query, f);
        }
    }
    for_each_set_expr_query(&q.body, f);
    for o in &q.order_by {
        for_each_expr_query(&o.expr, f);
    }
    for pipe in &q.pipes {
        match pipe {
            PipeOperator::Join(j) => {
                for_each_factor_query(&j.relation, f);
                if let JoinConstraint::On(e) = &j.constraint {
                    for_each_expr_query(e, f);
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for sub in queries {
                    for_each_query(sub, f);
                }
            }
            PipeOperator::Where(e) => for_each_expr_query(e, f),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    if let SelectItem::Expr { expr, .. } = item {
                        for_each_expr_query(expr, f);
                    }
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter().chain(group_by) {
                    for_each_expr_query(&item.expr, f);
                }
            }
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    for_each_expr_query(&a.value, f);
                }
            }
            _ => {}
        }
    }
}

fn for_each_set_expr_query<'q>(body: &'q SetExpr, f: &mut dyn FnMut(&'q Query)) {
    match body {
        SetExpr::Select(s) => {
            for e in select_exprs(s) {
                for_each_expr_query(e, f);
            }
            for t in sources(&s.from) {
                for_each_factor_query(t, f);
            }
        }
        SetExpr::Query(q) => for_each_query(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            for_each_set_expr_query(left, f);
            for_each_set_expr_query(right, f);
        }
        SetExpr::From(items) => {
            for t in sources(items) {
                for_each_factor_query(t, f);
            }
            for twj in items {
                for j in &twj.joins {
                    if let JoinConstraint::On(e) = &j.constraint {
                        for_each_expr_query(e, f);
                    }
                }
            }
        }
    }
}

fn for_each_factor_query<'q>(t: &'q TableFactor, f: &mut dyn FnMut(&'q Query)) {
    match t {
        TableFactor::Derived { subquery, .. } => for_each_query(subquery, f),
        TableFactor::Unnest { array, .. } => for_each_expr_query(array, f),
        TableFactor::NestedJoin { table, .. } => {
            for s in sources(std::slice::from_ref(table)) {
                for_each_factor_query(s, f);
            }
            for j in &table.joins {
                if let JoinConstraint::On(e) = &j.constraint {
                    for_each_expr_query(e, f);
                }
            }
        }
        TableFactor::Pivot { table, .. }
        | TableFactor::Unpivot { table, .. }
        | TableFactor::MatchRecognize { table, .. }
        | TableFactor::Align { table, .. } => for_each_factor_query(table, f),
        _ => {}
    }
}

fn for_each_expr_query<'q>(e: &'q Expr, f: &mut dyn FnMut(&'q Query)) {
    match e {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => for_each_query(q, f),
        Expr::InSubquery { expr, subquery, .. } => {
            for_each_expr_query(expr, f);
            for_each_query(subquery, f);
        }
        Expr::LikeQuantified {
            expr,
            patterns: LikePatterns::Subquery(q),
            ..
        } => {
            for_each_expr_query(expr, f);
            for_each_query(q, f);
        }
        other => {
            for child in expr_children(other) {
                for_each_expr_query(child, f);
            }
        }
    }
}

/// The expressions a select holds directly (its clauses and join conditions; not its subqueries'
/// own clauses).
fn select_exprs(s: &Select) -> Vec<&Expr> {
    let mut out = Vec::new();
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr, .. } => out.push(expr),
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                out.extend(o.replace.iter().map(|r| &r.expr))
            }
        }
    }
    for twj in &s.from {
        for j in &twj.joins {
            if let JoinConstraint::On(e) = &j.constraint {
                out.push(e);
            }
        }
    }
    out.extend(s.where_clause.iter());
    if let Some(GroupBy::Items(items)) = &s.group_by {
        fn group<'a>(item: &'a GroupByItem, out: &mut Vec<&'a Expr>) {
            match item {
                GroupByItem::Expr(e) => out.push(e),
                GroupByItem::Rollup(es) | GroupByItem::Cube(es) => out.extend(es.iter()),
                GroupByItem::GroupingSets(items) => {
                    for i in items {
                        group(i, out);
                    }
                }
                GroupByItem::Empty => {}
            }
        }
        for item in items {
            group(item, &mut out);
        }
    }
    out.extend(s.having.iter());
    out.extend(s.qualify.iter());
    out
}

/// The direct sub-expressions of an expression, subqueries and lambda bodies excluded.
fn expr_children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default
        | Expr::Lambda { .. }
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => vec![],
        Expr::Literal(Literal::Interval(i)) => vec![&i.value],
        Expr::Literal(_) => vec![],
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Nested(expr)
        | Expr::FieldAccess { expr, .. } => vec![expr],
        Expr::NamedArg { value, .. } => vec![value],
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            vec![left, right]
        }
        Expr::InList { expr, list, .. } => std::iter::once(&**expr).chain(list).collect(),
        Expr::InSubquery { expr, .. } => vec![expr],
        Expr::InUnnest { expr, array, .. } => vec![expr, array],
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        Expr::LikeQuantified { expr, patterns, .. } => {
            let mut out = vec![&**expr];
            match patterns {
                LikePatterns::List(list) => out.extend(list),
                LikePatterns::Unnest(a) => out.push(a),
                LikePatterns::Subquery(_) => {}
            }
            out
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            let mut out: Vec<&Expr> = operand.iter().map(|o| &**o).collect();
            for b in branches {
                out.push(&b.condition);
                out.push(&b.result);
            }
            out.extend(else_result.iter().map(|e| &**e));
            out
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            let mut out = vec![&**expr];
            out.extend(format.iter().map(|e| &**e));
            out.extend(time_zone.iter().map(|e| &**e));
            out
        }
        Expr::Extract {
            part,
            expr,
            time_zone,
        } => {
            let mut out = vec![&**part, &**expr];
            out.extend(time_zone.iter().map(|e| &**e));
            out
        }
        Expr::Struct { fields, .. } => fields.iter().map(|f| &f.expr).collect(),
        Expr::Tuple(items)
        | Expr::Array {
            elements: items, ..
        } => items.iter().collect(),
        Expr::Subscript { expr, index, .. } => vec![expr, index],
        Expr::Function(f) => {
            let mut out: Vec<&Expr> = f
                .args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(e) => Some(e),
                    _ => None,
                })
                .collect();
            if let Some(h) = &f.having {
                out.push(&h.expr);
            }
            out.extend(f.order_by.iter().map(|o| &o.expr));
            if let Some(WindowType::Spec(spec)) = &f.over {
                out.extend(spec.partition_by.iter());
                out.extend(spec.order_by.iter().map(|o| &o.expr));
            }
            out
        }
        Expr::ScalarWith { bindings, body } => {
            let mut out: Vec<&Expr> = bindings.iter().map(|(_, e)| e).collect();
            out.push(body);
            out
        }
    }
}

/// Every expression of a tree, at any depth (subqueries and lambda bodies included).
fn all_exprs(q: &Query) -> Vec<&Expr> {
    let mut out = Vec::new();
    visit_exprs_ref(q, &mut |e| out.push(e));
    out
}

/// Visit every expression of a query with references that live as long as the query.
fn visit_exprs_ref<'q>(q: &'q Query, f: &mut dyn FnMut(&'q Expr)) {
    fn expr<'q>(e: &'q Expr, f: &mut dyn FnMut(&'q Expr)) {
        f(e);
        match e {
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => visit_exprs_ref(q, f),
            Expr::InSubquery {
                expr: x, subquery, ..
            } => {
                expr(x, f);
                visit_exprs_ref(subquery, f);
            }
            Expr::LikeQuantified {
                expr: x,
                patterns: LikePatterns::Subquery(sub),
                ..
            } => {
                expr(x, f);
                visit_exprs_ref(sub, f);
            }
            Expr::Lambda { body, .. } => expr(body, f),
            other => {
                for child in expr_children(other) {
                    expr(child, f);
                }
            }
        }
    }
    fn factor<'q>(t: &'q TableFactor, f: &mut dyn FnMut(&'q Expr)) {
        match t {
            TableFactor::Table { system_time, .. } => {
                if let Some(e) = system_time {
                    expr(e, f);
                }
            }
            TableFactor::Derived { subquery, .. } => visit_exprs_ref(subquery, f),
            TableFactor::Unnest { array, .. } => expr(array, f),
            TableFactor::TableFunction { function, .. } => {
                for a in &function.args {
                    if let FunctionArg::Expr(e) = a {
                        expr(e, f);
                    }
                }
            }
            TableFactor::NestedJoin { table, .. } => twj(table, f),
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                ..
            } => {
                factor(table, f);
                for a in aggregates.iter().chain(values) {
                    expr(&a.expr, f);
                }
                expr(value_column, f);
            }
            TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => factor(table, f),
        }
    }
    fn twj<'q>(t: &'q TableWithJoins, f: &mut dyn FnMut(&'q Expr)) {
        factor(&t.relation, f);
        for j in &t.joins {
            factor(&j.relation, f);
            if let JoinConstraint::On(e) = &j.constraint {
                expr(e, f);
            }
        }
    }
    if let Some(with) = &q.with {
        for cte in &with.ctes {
            visit_exprs_ref(&cte.query, f);
        }
    }
    fn body<'q>(b: &'q SetExpr, f: &mut dyn FnMut(&'q Expr)) {
        match b {
            SetExpr::Select(s) => {
                for e in select_exprs(s) {
                    expr(e, f);
                }
                for t in &s.from {
                    factor(&t.relation, f);
                    for j in &t.joins {
                        factor(&j.relation, f);
                    }
                }
            }
            SetExpr::Query(q) => visit_exprs_ref(q, f),
            SetExpr::SetOperation { left, right, .. } => {
                body(left, f);
                body(right, f);
            }
            SetExpr::From(items) => {
                for t in items {
                    twj(t, f);
                }
            }
        }
    }
    body(&q.body, f);
    for o in &q.order_by {
        expr(&o.expr, f);
    }
    for pipe in &q.pipes {
        match pipe {
            PipeOperator::Where(e) => expr(e, f),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => {
                for item in items {
                    if let SelectItem::Expr { expr: e, .. } = item {
                        expr(e, f);
                    }
                }
            }
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    expr(&a.value, f);
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter().chain(group_by) {
                    expr(&item.expr, f);
                }
            }
            PipeOperator::Join(j) => {
                factor(&j.relation, f);
                if let JoinConstraint::On(e) = &j.constraint {
                    expr(e, f);
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    expr(&o.expr, f);
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for sub in queries {
                    visit_exprs_ref(sub, f);
                }
            }
            PipeOperator::Assert { condition, .. } => expr(condition, f),
            _ => {}
        }
    }
}

/// Every table factor of a tree, at any depth.
fn all_factors(q: &Query) -> Vec<&TableFactor> {
    let mut out = Vec::new();
    for_each_factor(q, &mut |t| out.push(t));
    out
}

fn for_each_factor<'q>(q: &'q Query, f: &mut dyn FnMut(&'q TableFactor)) {
    fn shallow<'q>(t: &'q TableFactor, f: &mut dyn FnMut(&'q TableFactor)) {
        f(t);
        match t {
            TableFactor::NestedJoin { table, .. } => {
                shallow(&table.relation, f);
                for j in &table.joins {
                    shallow(&j.relation, f);
                }
            }
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => shallow(table, f),
            _ => {}
        }
    }
    fn body<'q>(b: &'q SetExpr, items: &mut Vec<&'q TableWithJoins>) {
        match b {
            SetExpr::Select(s) => items.extend(s.from.iter()),
            SetExpr::From(from) => items.extend(from.iter()),
            SetExpr::SetOperation { left, right, .. } => {
                body(left, items);
                body(right, items);
            }
            SetExpr::Query(_) => {} // visited as its own query
        }
    }
    let mut queries: Vec<&'q Query> = Vec::new();
    for_each_query(q, &mut |query| queries.push(query));
    for query in queries {
        let mut items: Vec<&'q TableWithJoins> = Vec::new();
        body(&query.body, &mut items);
        // derived tables are visited as their own queries: shallow does not descend into them
        for twj in items {
            shallow(&twj.relation, f);
            for j in &twj.joins {
                shallow(&j.relation, f);
            }
        }
        for pipe in &query.pipes {
            if let PipeOperator::Join(j) = pipe {
                shallow(&j.relation, f);
            }
        }
    }
}

/// The names every source of the tree binds (aliases or table names) plus its CTE names.
fn bound_names(q: &Query) -> HashSet<String> {
    let mut names: HashSet<String> = all_factors(q).into_iter().map(source_name).collect();
    names.extend(all_ctes(q).into_keys());
    names.remove("");
    names
}

/// The qualifier of a column reference (`t` of `t.c`), lower case.
fn qualifier(e: &Expr) -> Option<String> {
    match e {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => Some(folded(&parts[0].value)),
        _ => None,
    }
}

fn is_column(e: &Expr) -> bool {
    matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
}

/// `(qualifier, name)` of a column reference, lower case.
fn column_key(e: &Expr) -> Option<(String, String)> {
    match e.unnested() {
        Expr::Identifier(i) => Some((String::new(), folded(&i.value))),
        Expr::CompoundIdentifier(parts) if !parts.is_empty() => {
            let n = parts.len();
            Some((
                parts[..n - 1]
                    .iter()
                    .map(|p| folded(&p.value))
                    .collect::<Vec<_>>()
                    .join("."),
                folded(&parts[n - 1].value),
            ))
        }
        _ => None,
    }
}

fn column_name(e: &Expr) -> Option<String> {
    match e.unnested() {
        Expr::Identifier(i) => Some(i.value.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.clone()),
        _ => None,
    }
}

// ------------------------------------------------------------------ 2. subqueries

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubKind {
    Scalar,
    In,
    Exists,
}

struct SubUse<'q> {
    kind: SubKind,
    query: &'q Query,
    in_join: bool,
    outer: HashSet<String>,
}

fn collect_subqueries(q: &Query) -> Vec<SubUse<'_>> {
    struct Walk<'q> {
        frames: Vec<HashSet<String>>,
        found: Vec<SubUse<'q>>,
    }
    impl<'q> Walk<'q> {
        fn outer(&self) -> HashSet<String> {
            let mut all: HashSet<String> = self.frames.iter().flatten().cloned().collect();
            all.remove("");
            all
        }
        fn query(&mut self, q: &'q Query) {
            if let Some(with) = &q.with {
                for cte in &with.ctes {
                    self.query(&cte.query);
                }
            }
            let pipe = matches!(q.body, SetExpr::From(_)) || !q.pipes.is_empty();
            if pipe {
                let mut names: HashSet<String> = match &q.body {
                    SetExpr::From(items) => sources(items).into_iter().map(source_name).collect(),
                    _ => HashSet::new(),
                };
                for p in &q.pipes {
                    if let PipeOperator::Join(j) = p {
                        names.insert(source_name(&j.relation));
                    }
                }
                self.frames.push(names);
            }
            self.body(&q.body);
            for o in &q.order_by {
                self.expr(&o.expr, false);
            }
            for p in &q.pipes {
                match p {
                    PipeOperator::Where(e) => self.expr(e, false),
                    PipeOperator::Join(j) => {
                        self.factor(&j.relation);
                        if let JoinConstraint::On(e) = &j.constraint {
                            self.expr(e, true);
                        }
                    }
                    PipeOperator::Select { items, .. }
                    | PipeOperator::Extend(items)
                    | PipeOperator::Window(items) => {
                        for item in items {
                            if let SelectItem::Expr { expr, .. } = item {
                                self.expr(expr, false);
                            }
                        }
                    }
                    PipeOperator::Aggregate {
                        items, group_by, ..
                    } => {
                        for item in items.iter().chain(group_by) {
                            self.expr(&item.expr, false);
                        }
                    }
                    PipeOperator::Set(a) => {
                        for x in a {
                            self.expr(&x.value, false);
                        }
                    }
                    PipeOperator::SetOperation { queries, .. } => {
                        for sub in queries {
                            self.query(sub);
                        }
                    }
                    _ => {}
                }
            }
            if pipe {
                self.frames.pop();
            }
        }
        fn body(&mut self, b: &'q SetExpr) {
            match b {
                SetExpr::Select(s) => {
                    self.frames
                        .push(sources(&s.from).into_iter().map(source_name).collect());
                    for item in &s.projection {
                        if let SelectItem::Expr { expr, .. } = item {
                            self.expr(expr, false);
                        }
                    }
                    for twj in &s.from {
                        self.factor(&twj.relation);
                        for j in &twj.joins {
                            self.factor(&j.relation);
                            if let JoinConstraint::On(e) = &j.constraint {
                                self.expr(e, true);
                            }
                        }
                    }
                    for e in s.where_clause.iter().chain(&s.having).chain(&s.qualify) {
                        self.expr(e, false);
                    }
                    self.frames.pop();
                }
                SetExpr::Query(q) => self.query(q),
                SetExpr::SetOperation { left, right, .. } => {
                    self.body(left);
                    self.body(right);
                }
                SetExpr::From(items) => {
                    for twj in items {
                        self.factor(&twj.relation);
                        for j in &twj.joins {
                            self.factor(&j.relation);
                            if let JoinConstraint::On(e) = &j.constraint {
                                self.expr(e, true);
                            }
                        }
                    }
                }
            }
        }
        fn factor(&mut self, t: &'q TableFactor) {
            match t {
                TableFactor::Derived { subquery, .. } => self.query(subquery),
                TableFactor::Unnest { array, .. } => self.expr(array, false),
                TableFactor::NestedJoin { table, .. } => {
                    self.factor(&table.relation);
                    for j in &table.joins {
                        self.factor(&j.relation);
                        if let JoinConstraint::On(e) = &j.constraint {
                            self.expr(e, true);
                        }
                    }
                }
                TableFactor::Pivot { table, .. }
                | TableFactor::Unpivot { table, .. }
                | TableFactor::MatchRecognize { table, .. }
                | TableFactor::Align { table, .. } => self.factor(table),
                _ => {}
            }
        }
        fn expr(&mut self, e: &'q Expr, in_join: bool) {
            let found = match e {
                Expr::Subquery(q) => Some((SubKind::Scalar, &**q)),
                Expr::Exists(q) => Some((SubKind::Exists, &**q)),
                Expr::InSubquery { subquery, .. } => Some((SubKind::In, &**subquery)),
                _ => None,
            };
            if let Some((kind, query)) = found {
                let outer = self.outer();
                self.found.push(SubUse {
                    kind,
                    query,
                    in_join,
                    outer,
                });
                if let Expr::InSubquery { expr, .. } = e {
                    self.expr(expr, in_join);
                }
                self.query(query);
                return;
            }
            if let Expr::ArraySubquery(q) = e {
                self.query(q);
                return;
            }
            if let Expr::LikeQuantified {
                patterns: LikePatterns::Subquery(q),
                expr,
                ..
            } = e
            {
                self.expr(expr, in_join);
                self.query(q);
                return;
            }
            for child in expr_children(e) {
                self.expr(child, in_join);
            }
        }
    }
    let mut walk = Walk {
        frames: Vec::new(),
        found: Vec::new(),
    };
    walk.query(q);
    walk.found
}

/// Column references inside `query` qualified by a name only an enclosing query binds.
fn correlation<'q>(query: &'q Query, outer: &HashSet<String>) -> Vec<&'q Expr> {
    let inner = bound_names(query);
    all_exprs(query)
        .into_iter()
        .filter(|e| qualifier(e).is_some_and(|q| !inner.contains(&q) && outer.contains(&q)))
        .collect()
}

fn reads_a_table(query: &Query) -> bool {
    all_factors(query)
        .iter()
        .any(|t| matches!(t, TableFactor::Table { .. }))
}

fn subqueries(q: &Query, state: &mut Ctx<'_, '_>) {
    let mut unclassified = 0;
    for sub in collect_subqueries(q) {
        let label = clip(&query_to_sql_one_line(sub.query), 70);
        if sub.kind == SubKind::In && sub.in_join {
            state.find(
                "subquery",
                format!("IN (SELECT ...) inside a JOIN condition is rejected by BigQuery: ({label})"),
                "Join to the subquery instead: put it in a CTE or derived table and JOIN it on equality, or move the IN test to WHERE.".into(),
            );
            continue;
        }
        let refs = correlation(sub.query, &sub.outer);
        if refs.is_empty() || !reads_a_table(sub.query) {
            continue;
        }
        let reason = if sub.in_join {
            Some("it sits in a JOIN condition")
        } else if sub.kind == SubKind::Scalar
            && matches!(sub.query.body, SetExpr::Select(_))
            && sub.query.limit.is_some()
        {
            Some("a scalar subquery with LIMIT cannot be turned into a join")
        } else if sub.kind == SubKind::Scalar && only_inequality_correlation(sub.query, &sub.outer)
        {
            Some("it is correlated only by an inequality (<, <=, >, >=, <>)")
        } else {
            None
        };
        let Some(reason) = reason else {
            unclassified += 1;
            continue;
        };
        state.find(
            "subquery",
            format!("correlated subquery reads other tables and BigQuery cannot de-correlate it: {reason} ({label})"),
            "Rewrite it as a JOIN to a pre-aggregated CTE (GROUP BY the correlation key), or use a window function such as ROW_NUMBER().".into(),
        );
    }
    if unclassified > 0 {
        for _ in 0..unclassified {
            state.gap(
                "correlated subqueries not classified",
                "BigQuery decides whether it can turn them into a join; only the shapes above are certain, so a dry run is the check for these",
            );
        }
    }
}

fn query_to_sql_one_line(q: &Query) -> String {
    query_to_sql(q)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_comparison(op: BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    )
}

/// True when every comparison that mixes an inner and an outer column is an inequality and there
/// is at least one.
fn only_inequality_correlation(query: &Query, outer: &HashSet<String>) -> bool {
    let inner = bound_names(query);
    let mut mixed: Vec<(&Expr, BinaryOperator)> = Vec::new();
    for e in all_exprs(query) {
        if let Expr::BinaryOp { left, op, right } = e {
            if !is_comparison(*op) {
                continue;
            }
            let tables: Vec<String> = [left, right]
                .iter()
                .filter(|s| is_column(s))
                .filter_map(|s| qualifier(s))
                .collect();
            if tables
                .iter()
                .any(|t| outer.contains(t) && !inner.contains(t))
            {
                mixed.push((e, *op));
            }
        }
    }
    if mixed.is_empty() {
        return false;
    }
    let mut judged: HashSet<usize> = HashSet::new();
    for (e, _) in &mixed {
        let mut stack = vec![*e];
        while let Some(x) = stack.pop() {
            if is_column(x) {
                judged.insert(x as *const Expr as usize);
            }
            stack.extend(expr_children(x));
        }
    }
    for column in correlation(query, outer) {
        if !judged.contains(&(column as *const Expr as usize)) {
            return false;
        }
    }
    mixed.iter().all(|(_, op)| *op != BinaryOperator::Eq)
}

// ------------------------------------------------------------------ 3. NOT IN

enum NotIn<'q> {
    List(&'q Expr, &'q [Expr]),
    Subquery(&'q Expr, &'q Query),
}

fn not_in_nodes(q: &Query) -> Vec<NotIn<'_>> {
    let mut out = Vec::new();
    for e in all_exprs(q) {
        match e {
            Expr::InList {
                expr,
                list,
                negated: true,
            } => out.push(NotIn::List(expr, list)),
            Expr::InSubquery {
                expr,
                subquery,
                negated: true,
            } => out.push(NotIn::Subquery(expr, subquery)),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => match expr.unnested() {
                Expr::InList {
                    expr,
                    list,
                    negated: false,
                } => out.push(NotIn::List(expr, list)),
                Expr::InSubquery {
                    expr,
                    subquery,
                    negated: false,
                } => out.push(NotIn::Subquery(expr, subquery)),
                _ => {}
            },
            _ => {}
        }
    }
    out
}

/// Columns the subquery's top-level WHERE keeps non-NULL (`col IS NOT NULL` as an AND-ed condition).
fn where_not_null_columns(s: &Select) -> HashSet<(String, String)> {
    let mut found = HashSet::new();
    let mut stack: Vec<&Expr> = s.where_clause.iter().collect();
    while let Some(node) = stack.pop() {
        match node.unnested() {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                stack.push(left);
                stack.push(right);
            }
            Expr::IsNull {
                expr,
                negated: true,
            } => {
                if let Some(key) = column_key(expr) {
                    found.insert(key);
                }
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                if let Expr::IsNull {
                    expr,
                    negated: false,
                } = expr.unnested()
                {
                    if let Some(key) = column_key(expr) {
                        found.insert(key);
                    }
                }
            }
            _ => {}
        }
    }
    found
}

fn not_in_null(q: &Query, state: &mut Ctx<'_, '_>) {
    let mut undecided = 0;
    for node in not_in_nodes(q) {
        match node {
            NotIn::List(subject, list) => {
                if list
                    .iter()
                    .any(|i| matches!(i.unnested(), Expr::Literal(Literal::Null)))
                {
                    let subject = clip(&expr_to_sql(subject), 40);
                    state.find(
                        "not_in_null",
                        format!("{subject} NOT IN (..., NULL) never returns a row: the comparison with NULL is never true"),
                        "Remove NULL from the list, or test NULL separately (x IS NULL).".into(),
                    );
                }
            }
            NotIn::Subquery(subject, sub) => {
                let SetExpr::Select(s) = &sub.body else {
                    undecided += 1;
                    continue;
                };
                if s.projection.len() != 1 || !sub.pipes.is_empty() {
                    undecided += 1;
                    continue;
                }
                let SelectItem::Expr { expr: column, .. } = &s.projection[0] else {
                    undecided += 1;
                    continue;
                };
                let column = column.unnested();
                match column {
                    Expr::Literal(Literal::Null) => {}
                    Expr::Literal(_) => continue, // a literal is never NULL
                    Expr::Function(f) if f.upper_name() == "COUNT" && f.over.is_none() => continue,
                    _ => {}
                }
                match subquery_column_nullable(state, s, column) {
                    Some(false) => continue,
                    None => {
                        undecided += 1;
                        continue;
                    }
                    Some(true) => {}
                }
                let subject = clip(&expr_to_sql(subject), 40);
                let col = clip(&expr_to_sql(column), 40);
                state.find(
                    "not_in_null",
                    format!("{subject} NOT IN (SELECT {col} ...): the column is nullable, and one NULL makes the NOT IN return no rows"),
                    format!("Use NOT EXISTS (SELECT 1 ... WHERE ... = {subject}), or add {col} IS NOT NULL to the subquery."),
                );
            }
        }
    }
    for _ in 0..undecided {
        state.gap(
            "NOT IN subqueries not checked",
            "nullability unknown: a NOT IN returns no rows when the subquery holds a NULL, and the project has no schema snapshot saying whether the column can be NULL",
        );
    }
}

/// Whether the subquery's output column can be NULL: `Some(true)`/`Some(false)`, or `None` when not known.
fn subquery_column_nullable(state: &Ctx<'_, '_>, s: &Select, column: &Expr) -> Option<bool> {
    if matches!(column, Expr::Literal(Literal::Null)) {
        return Some(true);
    }
    let (qual, name) = column_key(column)?;
    let kept = where_not_null_columns(s);
    if kept.contains(&(qual.clone(), name.clone())) || kept.contains(&(String::new(), name.clone()))
    {
        return Some(false);
    }
    let hook = state.ctx.column_is_nullable.as_ref()?;
    let srcs = sources(&s.from);
    let chosen: Vec<&TableFactor> = if qual.is_empty() {
        srcs
    } else {
        srcs.into_iter()
            .filter(|t| source_name(t) == qual)
            .collect()
    };
    if chosen.len() != 1 {
        return None;
    }
    let TableFactor::Table { name: table, .. } = chosen[0] else {
        return None;
    };
    let key = state.ctx.resolve(&spelled(table))?;
    let column_name = column_name(column)?;
    hook(key, &column_name)
}

// ------------------------------------------------------------------ 4. LIMIT

fn limit_reread(q: &Query, state: &mut Ctx<'_, '_>) {
    let mut defined: Vec<(String, &Query, bool, String)> = Vec::new();
    for_each_query(q, &mut |query| {
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                defined.push((
                    folded(&cte.name.value),
                    &cte.query,
                    with.recursive,
                    cte.name.value.clone(),
                ));
            }
        }
    });
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for (name, ..) in &defined {
        *counts.entry(name.as_str()).or_default() += 1;
    }
    let repeated: HashSet<String> = counts
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(k, _)| (*k).to_string())
        .collect();
    if !repeated.is_empty() {
        state.gap(
            "CTEs with a repeated name not checked for LIMIT",
            "the same CTE name is defined more than once, so reads cannot be told apart",
        );
    }
    let reads_of = |tree: &Query, name: &str| {
        all_factors(tree)
            .iter()
            .filter(|t| matches!(t, TableFactor::Table { name: n, .. } if is_cte_reference(n) && folded(&n.base_name()) == name))
            .count()
    };
    for (name, body, recursive, written) in &defined {
        if repeated.contains(name) || *recursive {
            continue;
        }
        let Some(limit) = &body.limit else { continue };
        if !body.order_by.is_empty() || !body.pipes.is_empty() {
            continue;
        }
        if !matches!(body.body, SetExpr::Select(_) | SetExpr::SetOperation { .. }) {
            continue;
        }
        if matches!(&limit.count, Expr::Literal(Literal::Int(t)) if t == "0") {
            continue;
        }
        if let SetExpr::Select(s) = &body.body {
            if single_row(s) {
                continue;
            }
        }
        let reads = reads_of(q, name) - reads_of(body, name);
        if reads > 1 {
            state.find(
                "limit_reread",
                format!("CTE {written} has LIMIT without ORDER BY and is read {reads} times; each read may return different rows"),
                format!("Add an ORDER BY on a unique key inside {written}, or materialize it once (a temp table) and read that."),
            );
        }
    }
}

/// A SELECT with aggregates and no GROUP BY, or no FROM, returns at most one row.
fn single_row(s: &Select) -> bool {
    if s.from.is_empty() {
        return true;
    }
    if s.group_by.is_some() {
        return false;
    }
    let mut aggregate = false;
    let mut window = false;
    let mut stack: Vec<&Expr> = s
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        })
        .chain(s.having.iter())
        .collect();
    while let Some(e) = stack.pop() {
        if let Expr::Function(f) = e {
            if f.over.is_some() {
                window = true;
            } else if sig::is_aggregate(&f.upper_name()) {
                aggregate = true;
            }
        }
        stack.extend(expr_children(e));
    }
    aggregate && !window
}

// ------------------------------------------------------------------ 5. duplicate output columns

/// The first SELECT of a body, through set operations and parentheses.
fn first_select(q: &Query) -> Option<&Select> {
    if !q.pipes.is_empty() {
        return None;
    }
    let mut body = &q.body;
    loop {
        match body {
            SetExpr::Select(s) => return Some(s),
            SetExpr::SetOperation { left, .. } => body = left,
            SetExpr::Query(inner) => return first_select(inner),
            SetExpr::From(_) => return None,
        }
    }
}

type CteMap<'q> = HashMap<String, (&'q Query, bool)>;

fn output_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::Expr { alias: Some(a), .. } => Some(a.value.clone()),
        SelectItem::Expr { expr, .. } => column_name(expr),
        _ => None,
    }
}

/// The output names of a query (`None` entries for unnamed expressions); `None` when a star cannot
/// be expanded.
fn query_columns(
    state: &Ctx<'_, '_>,
    q: &Query,
    ctes: &CteMap<'_>,
    depth: usize,
) -> Option<Vec<Option<String>>> {
    if depth > 6 {
        return None;
    }
    let s = first_select(q)?;
    let mut names = Vec::new();
    for item in &s.projection {
        if item.is_star() {
            names.extend(
                expand_star(state, s, item, ctes, depth)?
                    .into_iter()
                    .map(Some),
            );
        } else {
            names.push(output_name(item));
        }
    }
    Some(names)
}

fn source_columns(
    state: &Ctx<'_, '_>,
    source: &TableFactor,
    ctes: &CteMap<'_>,
    depth: usize,
) -> Option<Vec<String>> {
    match source {
        TableFactor::Table { name, .. } => {
            if is_cte_reference(name) {
                if let Some((body, _)) = ctes.get(&folded(&name.base_name())) {
                    let names = query_columns(state, body, ctes, depth + 1)?;
                    return Some(names.into_iter().flatten().collect());
                }
            }
            state.ctx.columns(&spelled(name)).cloned()
        }
        TableFactor::Derived { subquery, .. } => {
            let names = query_columns(state, subquery, ctes, depth + 1)?;
            Some(names.into_iter().flatten().collect())
        }
        _ => None,
    }
}

fn expand_star(
    state: &Ctx<'_, '_>,
    s: &Select,
    item: &SelectItem,
    ctes: &CteMap<'_>,
    depth: usize,
) -> Option<Vec<String>> {
    let srcs = sources(&s.from);
    let (chosen, options): (Vec<&TableFactor>, &WildcardOptions) = match item {
        SelectItem::QualifiedWildcard { qualifier, options } => {
            let Expr::Identifier(q) = qualifier else {
                return None;
            };
            let wanted = folded(&q.value);
            let chosen: Vec<&TableFactor> = srcs
                .into_iter()
                .filter(|t| source_name(t) == wanted)
                .collect();
            if chosen.len() != 1 {
                return None;
            }
            (chosen, options)
        }
        SelectItem::Wildcard(options) => {
            let using = s
                .from
                .iter()
                .flat_map(|t| &t.joins)
                .any(|j| matches!(j.constraint, JoinConstraint::Using(_)));
            if using {
                return None; // USING merges the joined columns in SELECT *; not modelled
            }
            (srcs, options)
        }
        SelectItem::Expr { .. } => return None,
    };
    let mut columns = Vec::new();
    for source in chosen {
        columns.extend(source_columns(state, source, ctes, depth)?);
    }
    let removed: HashSet<String> = options.except.iter().map(|e| folded(&e.value)).collect();
    Some(
        columns
            .into_iter()
            .filter(|c| !removed.contains(&folded(c)))
            .collect(),
    )
}

fn duplicate_columns(q: &Query, state: &mut Ctx<'_, '_>) {
    let ctes = all_ctes(q);
    let mut roots: Vec<&Query> = vec![q];
    roots.extend(ctes.values().map(|(body, _)| *body));
    for t in all_factors(q) {
        if let TableFactor::Derived { subquery, .. } = t {
            roots.push(subquery);
        }
    }
    let mut unknown = 0;
    let mut seen: HashSet<usize> = HashSet::new();
    for root in roots {
        let Some(s) = first_select(root) else {
            continue;
        };
        if !seen.insert(s as *const Select as usize) {
            continue;
        }
        let has_star = s.projection.iter().any(SelectItem::is_star);
        if !has_star || s.projection.len() < 2 {
            continue;
        }
        let mut starred: IndexMap<String, String> = IndexMap::new();
        let mut explicit: Vec<String> = Vec::new();
        let mut ok = true;
        for item in &s.projection {
            if !item.is_star() {
                if let Some(name) = output_name(item) {
                    explicit.push(name);
                }
                continue;
            }
            let Some(columns) = expand_star(state, s, item, &ctes, 0) else {
                ok = false;
                continue;
            };
            let label = match item {
                SelectItem::QualifiedWildcard { qualifier, .. } => {
                    format!("{}.*", expr_to_sql(qualifier))
                }
                _ => "*".to_string(),
            };
            for column in columns {
                starred
                    .entry(folded(&column))
                    .or_insert_with(|| label.clone());
            }
        }
        let clash = explicit
            .iter()
            .find(|n| starred.contains_key(&folded(n)))
            .map(|n| (n.clone(), starred[&folded(n)].clone()));
        if let Some((name, label)) = clash {
            state.find(
                "duplicate_column",
                format!("{label} already outputs a column named {name}, and another output is also named {name}; BigQuery renames one to {name}_1"),
                format!("Give the explicit column another alias, or remove {name} from the star with {label} EXCEPT ({name})."),
            );
        } else if !ok {
            unknown += 1;
        }
    }
    for _ in 0..unknown {
        state.gap(
            "star expansions with unknown columns",
            "the columns of the starred table are not declared by the project, so a clash with an explicit alias cannot be ruled out",
        );
    }
}

// ------------------------------------------------------------------ 6. CASE

/// An exact decimal: `0.d1d2... × 10^exp`, digits without leading or trailing zeros (zero: none).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Num {
    neg: bool,
    digits: Vec<u8>,
    exp: i64,
}

impl Num {
    fn parse(text: &str) -> Option<Num> {
        if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            let value = u128::from_str_radix(hex, 16).ok()?;
            return Num::parse(&value.to_string());
        }
        let (mantissa, exponent) = match text.find(['e', 'E']) {
            Some(i) => (&text[..i], text[i + 1..].parse::<i64>().ok()?),
            None => (text, 0),
        };
        let (int_part, frac_part) = match mantissa.find('.') {
            Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part
            .chars()
            .chain(frac_part.chars())
            .all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let mut digits: Vec<u8> = int_part
            .bytes()
            .chain(frac_part.bytes())
            .map(|b| b - b'0')
            .collect();
        let mut exp = int_part.len() as i64 + exponent;
        while digits.first() == Some(&0) {
            digits.remove(0);
            exp -= 1;
        }
        while digits.last() == Some(&0) {
            digits.pop();
        }
        if digits.is_empty() {
            return Some(Num {
                neg: false,
                digits,
                exp: 0,
            });
        }
        Some(Num {
            neg: false,
            digits,
            exp,
        })
    }

    fn negated(mut self) -> Num {
        if !self.digits.is_empty() {
            self.neg = !self.neg;
        }
        self
    }

    fn magnitude_cmp(&self, other: &Num) -> Ordering {
        match (self.digits.is_empty(), other.digits.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        self.exp
            .cmp(&other.exp)
            .then_with(|| self.digits.cmp(&other.digits))
    }
}

impl Ord for Num {
    fn cmp(&self, other: &Self) -> Ordering {
        let sign = |n: &Num| {
            if n.digits.is_empty() {
                0
            } else if n.neg {
                -1
            } else {
                1
            }
        };
        match sign(self).cmp(&sign(other)) {
            Ordering::Equal => {}
            other => return other,
        }
        let m = self.magnitude_cmp(other);
        if self.neg {
            m.reverse()
        } else {
            m
        }
    }
}

impl PartialOrd for Num {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Value {
    Num(Num),
    Str(String),
    Bool(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Interval {
    low: Option<Num>,
    low_closed: bool,
    high: Option<Num>,
    high_closed: bool,
}

/// The values of one column for which a condition is TRUE (a NULL comparison is never TRUE).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Domain {
    nulls: bool,
    nonnull: bool,
    intervals: Vec<Interval>,
    points: BTreeSet<Value>,
}

impl Domain {
    fn empty(&self) -> bool {
        !(self.nulls || self.nonnull || !self.intervals.is_empty() || !self.points.is_empty())
    }
}

fn interval_empty(i: &Interval) -> bool {
    match (&i.low, &i.high) {
        (Some(low), Some(high)) => low > high || (low == high && !(i.low_closed && i.high_closed)),
        _ => false,
    }
}

fn merge(intervals: Vec<Interval>) -> Vec<Interval> {
    let mut items: Vec<Interval> = intervals
        .into_iter()
        .filter(|i| !interval_empty(i))
        .collect();
    items.sort_by(|a, b| {
        let key = |i: &Interval| (i.low.is_some(), i.low.clone(), !i.low_closed);
        let (ka, kb) = (key(a), key(b));
        ka.0.cmp(&kb.0)
            .then_with(|| match (&ka.1, &kb.1) {
                (Some(x), Some(y)) => x.cmp(y),
                _ => Ordering::Equal,
            })
            .then_with(|| ka.2.cmp(&kb.2))
    });
    let mut merged: Vec<Interval> = Vec::new();
    for i in items {
        if let Some(last) = merged.last_mut() {
            let touches = match (&last.high, &i.low) {
                (None, _) | (_, None) => true,
                (Some(ph), Some(low)) => {
                    low < ph || (low == ph && (last.high_closed || i.low_closed))
                }
            };
            if touches {
                let extend = match (&last.high, &i.high) {
                    (None, _) => false,
                    (Some(_), None) => true,
                    (Some(ph), Some(h)) => {
                        h > ph || (h == ph && i.high_closed && !last.high_closed)
                    }
                };
                if extend {
                    last.high = i.high.clone();
                    last.high_closed = i.high_closed;
                }
                continue;
            }
        }
        merged.push(i);
    }
    merged
}

fn intersect_interval(a: &Interval, b: &Interval) -> Interval {
    let (low, low_closed) = match (&a.low, &b.low) {
        (None, _) => (b.low.clone(), b.low_closed),
        (Some(_), None) => (a.low.clone(), a.low_closed),
        (Some(x), Some(y)) if y > x => (b.low.clone(), b.low_closed),
        (Some(x), Some(y)) if x > y => (a.low.clone(), a.low_closed),
        _ => (a.low.clone(), a.low_closed && b.low_closed),
    };
    let (high, high_closed) = match (&a.high, &b.high) {
        (None, _) => (b.high.clone(), b.high_closed),
        (Some(_), None) => (a.high.clone(), a.high_closed),
        (Some(x), Some(y)) if y < x => (b.high.clone(), b.high_closed),
        (Some(x), Some(y)) if x < y => (a.high.clone(), a.high_closed),
        _ => (a.high.clone(), a.high_closed && b.high_closed),
    };
    Interval {
        low,
        low_closed,
        high,
        high_closed,
    }
}

fn interval_inside(a: &Interval, b: &Interval) -> bool {
    let low_ok = match (&b.low, &a.low) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(bl), Some(al)) => al > bl || (al == bl && (b.low_closed || !a.low_closed)),
    };
    let high_ok = match (&b.high, &a.high) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(bh), Some(ah)) => ah < bh || (ah == bh && (b.high_closed || !a.high_closed)),
    };
    low_ok && high_ok
}

fn union(a: &Domain, b: &Domain) -> Domain {
    Domain {
        nulls: a.nulls || b.nulls,
        nonnull: a.nonnull || b.nonnull,
        intervals: merge(a.intervals.iter().chain(&b.intervals).cloned().collect()),
        points: a.points.union(&b.points).cloned().collect(),
    }
}

fn intersection(a: &Domain, b: &Domain) -> Domain {
    if a.nonnull && !(!b.intervals.is_empty() || !b.points.is_empty() || b.nonnull || b.nulls) {
        return Domain::default();
    }
    let nulls = a.nulls && b.nulls;
    if a.nonnull {
        return Domain {
            nulls,
            nonnull: b.nonnull,
            intervals: b.intervals.clone(),
            points: b.points.clone(),
        };
    }
    if b.nonnull {
        return Domain {
            nulls,
            nonnull: false,
            intervals: a.intervals.clone(),
            points: a.points.clone(),
        };
    }
    let mut intervals = Vec::new();
    for x in &a.intervals {
        for y in &b.intervals {
            intervals.push(intersect_interval(x, y));
        }
    }
    Domain {
        nulls,
        nonnull: false,
        intervals: merge(intervals),
        points: a.points.intersection(&b.points).cloned().collect(),
    }
}

/// Whether every value that makes `a` TRUE also makes `b` TRUE.
fn subset(a: &Domain, b: &Domain) -> bool {
    if a.nulls && !b.nulls {
        return false;
    }
    if b.nonnull {
        return true;
    }
    if a.nonnull {
        return false;
    }
    if !a.points.is_subset(&b.points) {
        return false;
    }
    a.intervals
        .iter()
        .all(|i| b.intervals.iter().any(|j| interval_inside(i, j)))
}

fn number(e: &Expr) -> Option<Num> {
    let mut negative = false;
    let mut node = e;
    loop {
        match node {
            Expr::Nested(inner) => node = inner,
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => {
                negative = !negative;
                node = expr;
            }
            _ => break,
        }
    }
    let n = match node {
        Expr::Literal(Literal::Int(t) | Literal::Float(t)) => Num::parse(t)?,
        _ => return None,
    };
    Some(if negative { n.negated() } else { n })
}

/// A literal as a comparable value.
fn value(e: &Expr) -> Option<Value> {
    if let Some(n) = number(e) {
        return Some(Value::Num(n));
    }
    match e.unnested() {
        Expr::Literal(Literal::String(s)) => Some(Value::Str(s.value.clone())),
        Expr::Literal(Literal::Bool(b)) => Some(Value::Bool(*b)),
        _ => None,
    }
}

fn point(v: Value) -> Domain {
    match v {
        Value::Num(n) => Domain {
            intervals: vec![Interval {
                low: Some(n.clone()),
                low_closed: true,
                high: Some(n),
                high_closed: true,
            }],
            ..Default::default()
        },
        other => Domain {
            points: BTreeSet::from([other]),
            ..Default::default()
        },
    }
}

fn flip(op: BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        other => other,
    }
}

fn compare_constants(op: BinaryOperator, left: &Value, right: &Value) -> Option<bool> {
    let numeric = matches!((left, right), (Value::Num(_), Value::Num(_)));
    if std::mem::discriminant(left) != std::mem::discriminant(right) {
        return None;
    }
    if !numeric && !matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq) {
        return None;
    }
    Some(match op {
        BinaryOperator::Eq => left == right,
        BinaryOperator::NotEq => left != right,
        BinaryOperator::Lt => left < right,
        BinaryOperator::LtEq => left <= right,
        BinaryOperator::Gt => left > right,
        BinaryOperator::GtEq => left >= right,
        _ => return None,
    })
}

/// What is known about a condition: a constant, or the values of one column that make it TRUE.
/// `exact` is false when the true set is only known to lie inside `domain`.
#[derive(Debug, Clone)]
enum Cond {
    Const(Option<bool>),
    Column {
        key: (String, String),
        domain: Domain,
        exact: bool,
    },
}

fn flatten_logic(e: &Expr, wanted: BinaryOperator) -> Vec<&Expr> {
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(item) = stack.pop() {
        match item.unnested() {
            Expr::BinaryOp { left, op, right } if *op == wanted => {
                stack.push(right);
                stack.push(left);
            }
            other => out.push(other),
        }
    }
    out
}

fn classify(e: &Expr) -> Option<Cond> {
    let node = e.unnested();
    match node {
        Expr::Literal(Literal::Bool(b)) => Some(Cond::Const(Some(*b))),
        Expr::Literal(Literal::Null) => Some(Cond::Const(None)),
        Expr::BinaryOp { left, op, right } if is_comparison(*op) => {
            let (lv, rv) = (value(left), value(right));
            if let (Some(l), Some(r)) = (&lv, &rv) {
                return compare_constants(*op, l, r).map(|b| Cond::Const(Some(b)));
            }
            let (column, constant, op) = if column_key(right).is_some() && lv.is_some() {
                (&**right, lv, flip(*op))
            } else {
                (&**left, rv, *op)
            };
            let key = column_key(column)?;
            let constant = constant?;
            if op == BinaryOperator::NotEq {
                return None;
            }
            if op == BinaryOperator::Eq {
                return Some(Cond::Column {
                    key,
                    domain: point(constant),
                    exact: true,
                });
            }
            let Value::Num(n) = constant else {
                return None;
            };
            let interval = match op {
                BinaryOperator::Lt => Interval {
                    low: None,
                    low_closed: false,
                    high: Some(n),
                    high_closed: false,
                },
                BinaryOperator::LtEq => Interval {
                    low: None,
                    low_closed: false,
                    high: Some(n),
                    high_closed: true,
                },
                BinaryOperator::Gt => Interval {
                    low: Some(n),
                    low_closed: false,
                    high: None,
                    high_closed: false,
                },
                _ => Interval {
                    low: Some(n),
                    low_closed: true,
                    high: None,
                    high_closed: false,
                },
            };
            Some(Cond::Column {
                key,
                domain: Domain {
                    intervals: vec![interval],
                    ..Default::default()
                },
                exact: true,
            })
        }
        Expr::Between {
            expr,
            negated: false,
            low,
            high,
        } => {
            let key = column_key(expr)?;
            let (low, high) = (number(low)?, number(high)?);
            Some(Cond::Column {
                key,
                domain: Domain {
                    intervals: merge(vec![Interval {
                        low: Some(low),
                        low_closed: true,
                        high: Some(high),
                        high_closed: true,
                    }]),
                    ..Default::default()
                },
                exact: true,
            })
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } if !list.is_empty() => {
            let key = column_key(expr)?;
            let mut domain = Domain::default();
            for v in list {
                domain = union(&domain, &point(value(v)?));
            }
            Some(Cond::Column {
                key,
                domain,
                exact: true,
            })
        }
        Expr::IsNull { expr, negated } => {
            let key = column_key(expr)?;
            let domain = if *negated {
                Domain {
                    nonnull: true,
                    ..Default::default()
                }
            } else {
                Domain {
                    nulls: true,
                    ..Default::default()
                }
            };
            Some(Cond::Column {
                key,
                domain,
                exact: true,
            })
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => match expr.unnested() {
            Expr::IsNull {
                expr,
                negated: false,
            } => Some(Cond::Column {
                key: column_key(expr)?,
                domain: Domain {
                    nonnull: true,
                    ..Default::default()
                },
                exact: true,
            }),
            _ => None,
        },
        Expr::BinaryOp {
            op: BinaryOperator::Or,
            ..
        } => {
            let parts: Option<Vec<Cond>> = flatten_logic(node, BinaryOperator::Or)
                .into_iter()
                .map(classify)
                .collect();
            let parts = parts?;
            if parts
                .iter()
                .any(|p| matches!(p, Cond::Column { exact: false, .. }))
            {
                return None;
            }
            if parts.iter().all(|p| matches!(p, Cond::Const(_))) {
                let values: Vec<Option<bool>> = parts
                    .iter()
                    .map(|p| match p {
                        Cond::Const(v) => *v,
                        _ => None,
                    })
                    .collect();
                return Some(Cond::Const(if values.contains(&Some(true)) {
                    Some(true)
                } else if values.contains(&None) {
                    None
                } else {
                    Some(false)
                }));
            }
            let keys: HashSet<&(String, String)> = parts
                .iter()
                .filter_map(|p| match p {
                    Cond::Column { key, .. } => Some(key),
                    _ => None,
                })
                .collect();
            if keys.len() != 1 || parts.iter().any(|p| matches!(p, Cond::Const(Some(true)))) {
                return None;
            }
            let key = (*keys.iter().next()?).clone();
            let mut domain = Domain::default();
            for p in &parts {
                if let Cond::Column { domain: d, .. } = p {
                    domain = union(&domain, d);
                }
            }
            Some(Cond::Column {
                key,
                domain,
                exact: true,
            })
        }
        Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        } => {
            let pieces = flatten_logic(node, BinaryOperator::And);
            let parts: Vec<Option<Cond>> = pieces.iter().map(|p| classify(p)).collect();
            let known: Vec<&Cond> = parts.iter().flatten().collect();
            if known
                .iter()
                .any(|p| matches!(p, Cond::Const(v) if *v != Some(true)))
            {
                return Some(Cond::Const(Some(false))); // a constant FALSE or NULL conjunct: never TRUE
            }
            let mut by_column: IndexMap<(String, String), Domain> = IndexMap::new();
            for p in &known {
                if let Cond::Column { key, domain, .. } = p {
                    let merged = match by_column.get(key) {
                        Some(previous) => intersection(previous, domain),
                        None => domain.clone(),
                    };
                    by_column.insert(key.clone(), merged);
                }
            }
            if by_column.values().any(Domain::empty) {
                return Some(Cond::Const(Some(false)));
            }
            let exact = known.len() == parts.len()
                && known
                    .iter()
                    .all(|p| !matches!(p, Cond::Column { exact: false, .. }));
            if by_column.len() == 1 {
                let (key, domain) = by_column.into_iter().next()?;
                return Some(Cond::Column { key, domain, exact });
            }
            if by_column.is_empty() && exact {
                return Some(Cond::Const(Some(true)));
            }
            None
        }
        _ => None,
    }
}

/// A CASE branch already read: its position, the column its condition is about, and the values
/// that make it TRUE.
struct Branch {
    position: usize,
    key: (String, String),
    domain: Domain,
    exact: bool,
    text: String,
}

/// `(what, fix)` for the first branch of a CASE that can never be reached.
fn case_finding(
    operand: Option<&Expr>,
    branches: &[CaseWhen],
    else_result: Option<&Expr>,
) -> Option<(String, String)> {
    let subject_key = operand.and_then(column_key);
    let mut classified: Vec<(Option<Cond>, String)> = Vec::new();
    for b in branches {
        let mut text = clip(&expr_to_sql(&b.condition), 50);
        let cond = if operand.is_some() {
            text = format!("WHEN {text}");
            if matches!(b.condition.unnested(), Expr::Literal(Literal::Null)) {
                Some(Cond::Const(None))
            } else {
                match (&subject_key, value(&b.condition)) {
                    (Some(key), Some(v)) => Some(Cond::Column {
                        key: key.clone(),
                        domain: point(v),
                        exact: true,
                    }),
                    _ => None,
                }
            }
        } else {
            classify(&b.condition)
        };
        classified.push((cond, text));
    }
    let fix = "Remove the branch, or fix its condition; check the order of the branches (the first true one wins).";
    let mut earlier: Vec<Branch> = Vec::new();
    let mut always_true: Option<(usize, String)> = None;
    for (index, (cond, text)) in classified.iter().enumerate() {
        let position = index + 1;
        match cond {
            Some(cond) => {
                let mut reason = None;
                if let Some((i, t)) = &always_true {
                    reason = Some(format!("branch {i} ({t}) is always true"));
                } else {
                    match cond {
                        Cond::Const(v) if *v != Some(true) => {
                            reason = Some(format!(
                                "its condition is {}",
                                if v.is_none() {
                                    "NULL, which is never true"
                                } else {
                                    "always false"
                                }
                            ));
                        }
                        Cond::Column { domain, .. } if domain.empty() => {
                            reason = Some("its condition can never be true".into());
                        }
                        Cond::Column { key, domain, .. } => {
                            if let Some(other) = earlier
                                .iter()
                                .find(|b| b.key == *key && b.exact && subset(domain, &b.domain))
                            {
                                reason = Some(format!(
                                    "every row it matches is already taken by branch {} ({})",
                                    other.position, other.text
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(reason) = reason {
                    return Some((
                        format!("CASE branch {position} ({text}) can never be reached: {reason}"),
                        fix.into(),
                    ));
                }
                match cond {
                    Cond::Const(Some(true)) => always_true = Some((position, text.clone())),
                    Cond::Column { key, domain, exact } => earlier.push(Branch {
                        position,
                        key: key.clone(),
                        domain: domain.clone(),
                        exact: *exact,
                        text: text.clone(),
                    }),
                    _ => {}
                }
            }
            None => {
                if let Some((i, t)) = &always_true {
                    return Some((
                        format!("CASE branch {position} ({text}) can never be reached: branch {i} ({t}) is always true"),
                        fix.into(),
                    ));
                }
            }
        }
    }
    else_result?;
    if let Some((i, t)) = &always_true {
        return Some((
            format!("CASE ELSE can never be reached: branch {i} ({t}) is always true"),
            "Remove the ELSE, or fix the branch before it.".into(),
        ));
    }
    let only = |d: &Domain, nulls: bool| {
        if nulls {
            d.nulls && !(d.nonnull || !d.intervals.is_empty() || !d.points.is_empty())
        } else {
            d.nonnull && !(d.nulls || !d.intervals.is_empty() || !d.points.is_empty())
        }
    };
    for a in &earlier {
        if !(a.exact && only(&a.domain, true)) {
            continue;
        }
        if earlier
            .iter()
            .any(|b| b.exact && b.key == a.key && only(&b.domain, false))
        {
            return Some((
                "CASE ELSE can never be reached: the branches IS NULL and IS NOT NULL on the same column cover every row".into(),
                "Remove the ELSE, or drop one of the two branches.".into(),
            ));
        }
    }
    None
}

fn case_branches(q: &Query, state: &mut Ctx<'_, '_>) {
    for e in all_exprs(q) {
        if let Expr::Case {
            operand,
            branches,
            else_result,
        } = e
        {
            if let Some((what, fix)) =
                case_finding(operand.as_deref(), branches, else_result.as_deref())
            {
                state.find("case_branch", what, fix);
            }
        }
    }
}

// ------------------------------------------------------------------ 7. FOR SYSTEM_TIME AS OF

fn system_time(q: &Query, state: &mut Ctx<'_, '_>) {
    let ctes = all_ctes(q);
    let mut groups: IndexMap<String, Vec<(&ObjectName, bool)>> = IndexMap::new();
    for t in all_factors(q) {
        let TableFactor::Table {
            name, system_time, ..
        } = t
        else {
            continue;
        };
        if is_cte_reference(name) && ctes.contains_key(&folded(&name.base_name())) {
            continue;
        }
        let spelling = spelled(name);
        let key = state
            .ctx
            .resolve(&spelling)
            .map_or(spelling.clone(), str::to_string);
        groups
            .entry(key)
            .or_default()
            .push((name, system_time.is_some()));
    }
    for tables in groups.values() {
        let timed = tables.iter().filter(|(_, t)| *t).count();
        if timed > 0 && timed < tables.len() {
            let name = tables[0].0.base_name();
            state.find(
                "system_time",
                format!(
                    "{name} is read {} times but FOR SYSTEM_TIME AS OF is on only {timed} of them; the others read the current data",
                    tables.len()
                ),
                format!("Put the same FOR SYSTEM_TIME AS OF on every reference to {name}, or read it once in a CTE with the clause and use the CTE."),
            );
        }
    }
}

// ------------------------------------------------------------------ 8. CTE shadows column

fn cte_shadow(q: &Query, state: &mut Ctx<'_, '_>) {
    let ctes = all_ctes(q);
    if ctes.is_empty() {
        return;
    }
    let mut unknown = 0;
    let mut reported: HashSet<(String, String)> = HashSet::new();
    let selects = collect_selects(q);
    for s in selects {
        let srcs = sources(&s.from);
        let unaliased: Vec<&TableFactor> = srcs
            .iter()
            .copied()
            .filter(|t| {
                matches!(t, TableFactor::Table { name, alias: None, .. }
                    if is_cte_reference(name) && ctes.contains_key(&folded(&name.base_name())))
            })
            .collect();
        if unaliased.is_empty() {
            continue;
        }
        let mut bare: IndexMap<String, String> = IndexMap::new();
        let mut stack: Vec<&Expr> = select_exprs(s);
        while let Some(e) = stack.pop() {
            if let Expr::Identifier(i) = e {
                bare.entry(folded(&i.value))
                    .or_insert_with(|| i.value.clone());
            }
            stack.extend(expr_children(e));
        }
        for cte_table in unaliased {
            let TableFactor::Table { name: cte_name, .. } = cte_table else {
                continue;
            };
            let name = folded(&cte_name.base_name());
            let Some(written) = bare.get(&name) else {
                continue;
            };
            let mut owners: Vec<&TableFactor> = Vec::new();
            let mut undecided = false;
            for source in &srcs {
                if std::ptr::eq(*source, cte_table) {
                    continue;
                }
                match source_columns(state, source, &ctes, 0) {
                    None => undecided = true,
                    Some(columns) if columns.iter().any(|c| folded(c) == name) => {
                        owners.push(source)
                    }
                    Some(_) => {}
                }
            }
            if let Some(owner) = owners.first() {
                let owner_name = source_name(owner);
                if reported.insert((name.clone(), owner_name.clone())) {
                    state.find(
                        "cte_shadow",
                        format!(
                            "{} is both a CTE read in FROM and a column of {owner_name}; the unqualified {written} reads the CTE's row (a STRUCT), not the column",
                            cte_name.base_name()
                        ),
                        format!("Qualify the column ({owner_name}.{written}), alias the CTE in FROM, or rename the CTE."),
                    );
                }
            } else if undecided {
                unknown += 1;
            }
        }
    }
    for _ in 0..unknown {
        state.gap(
            "CTE names that may shadow a column",
            "a table read next to the CTE has columns the project does not declare, so a column of the same name cannot be ruled out",
        );
    }
}

fn collect_selects(q: &Query) -> Vec<&Select> {
    let mut queries: Vec<&Query> = Vec::new();
    for_each_query(q, &mut |query| queries.push(query));
    let mut out = Vec::new();
    for query in queries {
        fn body<'q>(b: &'q SetExpr, out: &mut Vec<&'q Select>) {
            match b {
                SetExpr::Select(s) => out.push(s),
                SetExpr::SetOperation { left, right, .. } => {
                    body(left, out);
                    body(right, out);
                }
                _ => {}
            }
        }
        body(&query.body, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_keywords_match_the_lexer() {
        let mut ours: Vec<&str> = RESERVED_KEYWORDS.to_vec();
        ours.sort_unstable();
        assert_eq!(ours, kumosql_sql::token::RESERVED_KEYWORDS.to_vec());
    }

    #[test]
    fn exact_numbers_compare() {
        let n = |t: &str| Num::parse(t).unwrap();
        assert_eq!(n("1.50"), n("1.5"));
        assert_eq!(n("1e2"), n("100"));
        assert!(n("0.5") < n("1"));
        assert!(n("10") > n("9.99"));
        assert!(n("2").negated() < n("1").negated());
        assert!(n("0") > n("1").negated());
        assert_eq!(n("0x10"), n("16"));
        assert_eq!(n("0.0"), n("0"));
    }
}
