//! Partition pruning: a filter on a partitioned table that BigQuery cannot use to skip partitions.
//!
//! Mirrors `kumosql.partition_pruning`. BigQuery reads only the partitions a filter selects, but
//! only when the filter has a shape it recognizes. A filter such as `CAST(event_date AS STRING) IN
//! ('2024-01-01')` returns the right rows and still reads every partition of the table, and on a
//! table created with `require_partition_filter` BigQuery refuses to run it. This module finds
//! those filters from the query text and the table's partitioning, and suggests the rewrite when
//! it is mechanical (`event_date IN (DATE '2024-01-01')`).
//!
//! The rules come from Google's page "Query partitioned tables" ([`DOC_URL`], read 2026-11-28)
//! and were checked with free dry runs on two public partitioned tables the same day (see
//! KumoSQL's `docs/partition-pruning.md`). A shape that neither the page nor a dry run settles is
//! never reported: it is a gap (unknown), and a partitioning that is not known is silence.
//!
//! | rule | what it finds |
//! |------|---------------|
//! | `function` | the column inside a function or cast BigQuery does not prune through (`CAST(d AS STRING)`, `FORMAT_DATE`, `EXTRACT(MONTH ...)`, `DATETIME(ts)`, `IFNULL`) |
//! | `arithmetic` | arithmetic on the partition column (`ts + INTERVAL 1 DAY > ...`) |
//! | `dynamic_value` | the column compared with a value not known at planning: a subquery that reads a table, `IN (SELECT ...)`, another column |
//! | `or_other_column` | an `OR` with a branch that does not filter the partition column |
//! | `or_mixed` | (required filter) an `OR` whose branches also read other columns: it prunes, but is not accepted as the required filter |
//! | `outer_join_on` | the only filter on the column is in the `ON` of an outer join |
//! | `other_column` | the table is filtered, but never on its partition column |
//! | `no_filter` | (required filter) no filter at all |
//!
//! Measured beyond the page: `CAST(d AS TIMESTAMP)`, `TIMESTAMP(d)` and `DATE(ts, 'zone')` prune;
//! a scalar subquery with no `FROM` prunes; `SAFE_CAST`, `FORMAT_DATE`, `DATETIME(ts)`,
//! `UNIX_DATE`, `UNIX_SECONDS`, `IFNULL` do not; `IN (SELECT ...)` never prunes; `ON` of an inner
//! join counts and `ON` of an outer join does not; a filter outside a CTE or subquery is pushed
//! into it (through a rename, a `GROUP BY` or `HAVING`, not through a window partitioned by
//! another column). `FORMAT_TIMESTAMP` with a listed format and a time zone is undecided: a gap.
//!
//! The arithmetic rewrite moves only a literal amount of a fixed-length unit (never `MONTH`,
//! `QUARTER` or `YEAR`, whose lengths differ).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use kumosql_sql::ast::{
    BinaryOperator, DataType, Expr, FunctionArg, JoinConstraint, JoinKind, Literal, ObjectName,
    Query, Select, SelectItem, SetExpr, TableFactor, TableName, UnaryOperator, WindowType,
};
use kumosql_sql::{expr_to_sql, parse_expr, parse_query};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ratio_check::{walk_tree, Node};

/// Google's page the rules quote.
pub const DOC_URL: &str = "https://cloud.google.com/bigquery/docs/querying-partitioned-tables";

/// BigQuery's refusal for a table that requires a partition filter.
pub const REFUSAL: &str =
    "Cannot query over table ... without a filter that can be used for partition elimination";

const PSEUDO: [&str; 2] = ["_partitiontime", "_partitiondate"];
const FORMATS: [&str; 3] = ["%F", "%Y-%m-%d", "%Y%m%d"];
/// Interval units of a fixed length: the only ones an arithmetic rewrite moves.
const FIXED_UNITS: [&str; 6] = [
    "MICROSECOND",
    "MILLISECOND",
    "SECOND",
    "MINUTE",
    "HOUR",
    "DAY",
];
/// Functions the page lists as keeping pruning (their other arguments must be constant).
const SUPPORTED: [&str; 10] = [
    "DATE_ADD",
    "DATE_SUB",
    "DATE_DIFF",
    "DATE_TRUNC",
    "TIMESTAMP_ADD",
    "TIMESTAMP_SUB",
    "TIMESTAMP_DIFF",
    "TIMESTAMP_TRUNC",
    "DATETIME_DIFF",
    "DATE",
];
/// Functions measured not to prune, besides casts and `FORMAT_*`.
const UNSUPPORTED: [&str; 6] = [
    "STRING",
    "DATETIME",
    "COALESCE",
    "IFNULL",
    "UNIX_DATE",
    "UNIX_SECONDS",
];
const DATE_PARTS: [&str; 21] = [
    "MICROSECOND",
    "MILLISECOND",
    "NANOSECOND",
    "SECOND",
    "MINUTE",
    "HOUR",
    "DAY",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "WEEK",
    "ISOWEEK",
    "MONTH",
    "QUARTER",
    "YEAR",
    "ISOYEAR",
    "DATE",
    "TIME",
    "DATETIME",
    "DECADE",
    "CENTURY",
    "MILLENNIUM",
];

/// Why each rule does not prune, as the finding says it.
pub fn why(rule: &str) -> &'static str {
    match rule {
        "function" => "is not one of the functions BigQuery prunes through",
        "arithmetic" => "arithmetic on the column stops pruning: isolate the column on one side",
        "subquery" => {
            "the value comes from a subquery that reads a table, unknown when BigQuery plans the query"
        }
        "in_subquery" => "IN (SELECT ...) is never pruned",
        "column" => "it is compared with another column, not a constant",
        "or_other_column" => "a branch of the OR does not filter the column",
        "or_mixed" => "its OR branches also read other columns",
        "outer_join_on" => "a condition in the ON of an outer join does not prune",
        _ => "no filter on the partition column",
    }
}

fn template_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^__sqlx_token_\d+__$").expect("valid"))
}

/// How a table is partitioned, as KumoSQL knows it; never guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partitioning {
    /// The partitioning column as BigQuery names it, `_PARTITIONTIME` for ingestion time.
    pub column: String,
    /// `DATE`, `TIMESTAMP`, `DATETIME` or `INT64`; `None` when not known.
    pub column_type: Option<String>,
    /// Whether queries must carry a partition filter; `None` when not known.
    pub require_filter: Option<bool>,
    /// Where it was read: `schema snapshot`, `Dataform config`, `BigQuery table metadata`.
    pub source: String,
}

impl Partitioning {
    pub fn new(column: impl Into<String>, column_type: Option<&str>) -> Self {
        Partitioning {
            column: column.into(),
            column_type: column_type.map(str::to_string),
            require_filter: None,
            source: String::new(),
        }
    }

    /// The names a filter on the partitioning may use (both pseudo-columns for ingestion time).
    pub fn names(&self) -> HashSet<String> {
        let name = self.column.to_lowercase();
        if PSEUDO.contains(&name.as_str()) {
            PSEUDO.iter().map(|s| s.to_string()).collect()
        } else {
            HashSet::from([name])
        }
    }

    pub fn integer_range(&self) -> bool {
        matches!(
            self.column_type
                .as_deref()
                .map(str::to_ascii_uppercase)
                .as_deref(),
            Some("INT64" | "INTEGER")
        )
    }

    fn kind(&self) -> String {
        self.column_type
            .clone()
            .unwrap_or_default()
            .to_ascii_uppercase()
    }
}

/// One filter (or missing filter) that does not let BigQuery prune a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub table: String,
    pub partitioning: Partitioning,
    pub rule: String,
    /// `error` when BigQuery refuses the query (a required partition filter), else `warning`.
    pub level: String,
    /// The offending predicate as written (`None` for `no_filter`).
    pub filter: Option<String>,
    pub detail: String,
    pub rewrite: Option<String>,
}

impl Issue {
    /// `partition_filter_required` (an error) or `partition_pruning`.
    pub fn check(&self) -> &'static str {
        if self.level == "error" {
            "partition_filter_required"
        } else {
            "partition_pruning"
        }
    }

    pub fn what(&self) -> String {
        let spec = &self.partitioning;
        let mut head = format!("{} is partitioned on {}", self.table, spec.column);
        if !spec.source.is_empty() {
            head.push_str(&format!(" ({})", spec.source));
        }
        if self.level == "error" {
            head.push_str(", requires a partition filter");
        }
        let outcome = if self.level == "error" {
            "BigQuery refuses the query"
        } else {
            "BigQuery reads every partition"
        };
        let shown = clip(self.filter.as_deref().unwrap_or(""), 80);
        match self.rule.as_str() {
            "no_filter" => format!(
                "{head}: the query has no filter on {}; {outcome}",
                spec.column
            ),
            "other_column" => format!(
                "{head}: the query filters it ({shown}) but never on {}; {outcome}",
                spec.column
            ),
            "or_mixed" => format!(
                "{head}: {shown} is not accepted as the partition filter ({}); {outcome}",
                self.detail
            ),
            _ => format!(
                "{head}: {shown} does not prune ({}); {outcome}",
                self.detail
            ),
        }
    }

    pub fn fix(&self) -> String {
        let column = &self.partitioning.column;
        if let Some(rewrite) = &self.rewrite {
            if self.rule == "dynamic_value" {
                return format!(
                    "Also filter {column} itself: add {rewrite} (the join alone does not prune)."
                );
            }
            return format!("Write {rewrite} instead (same rows; BigQuery prunes on it).");
        }
        match self.rule.as_str() {
            "dynamic_value" => format!("Compare {column} with constants (the values themselves, or CURRENT_DATE() arithmetic); look a value up before the query, not in it."),
            "or_other_column" => format!("Add a condition on {column} that every branch meets outside the OR (... AND {column} BETWEEN ...), or split the OR into UNION ALL branches."),
            "outer_join_on" => format!("If the condition is meant to limit this table's rows, filter it before the join: (SELECT * FROM table WHERE <the {column} condition>) AS alias."),
            "other_column" | "no_filter" => format!(
                "Add a filter on {column} with constant bounds ({column} >= ..., BETWEEN ... AND ...){}",
                if self.level == "error" { "; BigQuery refuses the query without one." } else { "." }
            ),
            _ => format!("Compare {column} itself (or through DATE, DATE_TRUNC, TIMESTAMP_TRUNC) with constants."),
        }
    }

    /// The `check_query` finding.
    pub fn finding(&self) -> Value {
        json!({"check": self.check(), "level": self.level, "rule": self.rule,
               "what": clip(&self.what(), 300), "fix": clip(&self.fix(), 240)})
    }
}

fn clip(text: &str, limit: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        joined
    } else {
        let cut: String = joined.chars().take(limit.saturating_sub(3)).collect();
        format!("{}...", cut.trim_end())
    }
}

/// The partitioning of a table reference, or `None` when it is not known.
pub type Lookup<'a> = &'a dyn Fn(&TableName) -> Option<Partitioning>;

// ------------------------------------------------------------------------------ entry points

/// What a check finds: issues, and gaps as `(what, reason)`.
pub type Checked = (Vec<Issue>, Vec<(String, String)>);

/// [`check_query`] on SQL text; `lookup` takes the table name as spelled (lower case, dotted).
pub fn check_sql(
    sql: &str,
    lookup: &dyn Fn(&str) -> Option<Partitioning>,
) -> Result<Checked, String> {
    let input = crate::sqlx::prepare(sql).map_err(|e| e.to_string())?;
    let tree = parse_query(&input.sql).map_err(|e| e.to_string())?;
    let by_name = |t: &TableName| lookup(&t.dotted().to_lowercase());
    Ok(check_query(&tree, &by_name, &[]))
}

/// `(issues, gaps)` for every read of a partitioned table in `tree`.
///
/// `lookup` gives the partitioning of a table reference, or `None` when it is not known (then
/// nothing is said about it). `variables` are script variables (`DECLARE`) a filter may compare
/// with: they are constants.
pub fn check_query(
    tree: &Query,
    lookup: Lookup<'_>,
    variables: &[String],
) -> (Vec<Issue>, Vec<(String, String)>) {
    let tree_info = TreeInfo::new(tree);
    let names: HashSet<String> = variables.iter().map(|v| v.to_lowercase()).collect();
    let mut issues: Vec<Issue> = Vec::new();
    let mut gaps: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<(String, String, Option<String>)> = HashSet::new();
    for select in &tree_info.selects {
        let found = sources(select);
        for source in &found {
            let Source::Table { name, alias } = source else {
                continue;
            };
            let table = name.table_name();
            if table.name.is_empty() || name.0.iter().any(|id| crate::sqlx::dynamic(&id.value)) {
                continue;
            }
            if table.dataset.is_none() && tree_info.ctes.contains(&table.name.to_lowercase()) {
                continue;
            }
            let Some(spec) = lookup(&table) else {
                continue;
            };
            let scan = Scan::new(
                name,
                *alias,
                select,
                &spec,
                found.len() == 1,
                &names,
                None,
                None,
            );
            match judge(&scan, &tree_info) {
                Judged::Issue(issue) => {
                    let key = (
                        issue.table.clone(),
                        issue.rule.clone(),
                        issue.filter.clone(),
                    );
                    if seen.insert(key) {
                        issues.push(issue);
                    }
                }
                Judged::Gap(what, reason) => gaps.push((what, reason)),
                Judged::Nothing => {}
            }
        }
    }
    issues.sort_by_key(|i| i.level != "error");
    (issues, gaps)
}

// ------------------------------------------------------------------------------ the tree

/// The `SELECT`s of a tree, its CTE names and who reads each `SELECT` as a derived table.
struct TreeInfo<'q> {
    selects: Vec<&'q Select>,
    ctes: HashSet<String>,
    /// `SELECT` address -> `(reader, alias)` for each `SELECT` that reads its rows.
    readers: HashMap<usize, Vec<(&'q Select, String)>>,
}

fn address<T>(value: &T) -> usize {
    value as *const T as usize
}

/// The `SELECT`s at the top of a query: through set operations and parenthesised queries.
fn top_selects(query: &Query) -> Vec<&Select> {
    fn set<'q>(s: &'q SetExpr, out: &mut Vec<&'q Select>) {
        match s {
            SetExpr::Select(select) => out.push(select),
            SetExpr::Query(q) => set(&q.body, out),
            SetExpr::SetOperation { left, right, .. } => {
                set(left, out);
                set(right, out);
            }
            SetExpr::From(_) => {}
        }
    }
    let mut out = Vec::new();
    set(&query.body, &mut out);
    out
}

impl<'q> TreeInfo<'q> {
    fn new(tree: &'q Query) -> Self {
        let mut selects: Vec<&'q Select> = Vec::new();
        let mut queries: Vec<&'q Query> = Vec::new();
        walk_tree(tree, &mut |node| match node {
            Node::Select(s) => selects.push(s),
            Node::Query(q) => queries.push(q),
        });
        let mut ctes = HashSet::new();
        let mut readers: HashMap<usize, Vec<(&'q Select, String)>> = HashMap::new();
        for select in &selects {
            for source in sources(select) {
                if let Source::Derived { query, alias } = source {
                    for inner in top_selects(query) {
                        readers
                            .entry(address(inner))
                            .or_default()
                            .push((select, alias.unwrap_or("").to_lowercase()));
                    }
                }
            }
        }
        for query in &queries {
            let Some(with) = &query.with else {
                continue;
            };
            // the SELECTs in the scope of this WITH
            let mut scoped: Vec<&'q Select> = Vec::new();
            walk_tree(query, &mut |node| {
                if let Node::Select(s) = node {
                    scoped.push(s);
                }
            });
            for cte in &with.ctes {
                let name = cte.name.value.to_lowercase();
                ctes.insert(name.clone());
                let mut found: Vec<(&'q Select, String)> = Vec::new();
                for reader in &scoped {
                    for source in sources(reader) {
                        if let Source::Table { name: table, alias } = source {
                            let spelled = table.table_name();
                            if spelled.dataset.is_none() && spelled.name.to_lowercase() == name {
                                found.push((
                                    reader,
                                    alias.unwrap_or(spelled.name.as_str()).to_lowercase(),
                                ));
                            }
                        }
                    }
                }
                for inner in top_selects(&cte.query) {
                    readers
                        .entry(address(inner))
                        .or_default()
                        .extend(found.iter().cloned());
                }
            }
        }
        TreeInfo {
            selects,
            ctes,
            readers,
        }
    }
}

#[derive(Clone, Copy)]
enum Source<'q> {
    Table {
        name: &'q ObjectName,
        alias: Option<&'q str>,
    },
    Derived {
        query: &'q Query,
        alias: Option<&'q str>,
    },
    Other {
        alias: Option<&'q str>,
    },
}

impl Source<'_> {
    fn name(&self) -> String {
        match self {
            Source::Table { name, alias } => alias
                .map(str::to_string)
                .unwrap_or_else(|| name.table_name().name)
                .to_lowercase(),
            Source::Derived { alias, .. } | Source::Other { alias } => {
                alias.unwrap_or("").to_lowercase()
            }
        }
    }
}

fn sources(select: &Select) -> Vec<Source<'_>> {
    let mut found = Vec::new();
    let mut factors: Vec<&TableFactor> = Vec::new();
    for item in &select.from {
        factors.push(&item.relation);
        factors.extend(item.joins.iter().map(|j| &j.relation));
    }
    for factor in factors {
        found.push(match factor {
            TableFactor::Table { name, alias, .. } => Source::Table {
                name,
                alias: alias.as_ref().map(|a| a.value.as_str()),
            },
            TableFactor::Derived {
                subquery, alias, ..
            } => Source::Derived {
                query: subquery,
                alias: alias.as_ref().map(|a| a.value.as_str()),
            },
            other => Source::Other {
                alias: other.alias().map(|a| a.value.as_str()),
            },
        });
    }
    found
}

/// A subquery with no `FROM` (one row of constants), which BigQuery folds into the query.
fn constant_row(source: &Source<'_>) -> bool {
    let Source::Derived { query, .. } = source else {
        return false;
    };
    let SetExpr::Select(select) = &query.body else {
        return false;
    };
    query.pipes.is_empty()
        && select.from.is_empty()
        && constness(
            &select
                .projection
                .iter()
                .filter_map(|p| match p {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            &HashSet::new(),
            &HashSet::new(),
        ) == Const::Constant
        && select
            .projection
            .iter()
            .all(|p| matches!(p, SelectItem::Expr { .. }))
}

// ------------------------------------------------------------------------------ the scan

/// One read of a partitioned table in one `SELECT`.
struct Scan<'q, 's> {
    table: &'q ObjectName,
    select: &'q Select,
    spec: &'s Partitioning,
    sole: bool,
    variables: &'s HashSet<String>,
    alias: String,
    names: HashSet<String>,
    /// Aliases of FROM-less subqueries in the same FROM: their columns are constants.
    constants: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owns {
    Yes,
    Maybe,
    No,
}

impl<'q, 's> Scan<'q, 's> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        table: &'q ObjectName,
        table_alias: Option<&str>,
        select: &'q Select,
        spec: &'s Partitioning,
        sole: bool,
        variables: &'s HashSet<String>,
        alias: Option<String>,
        names: Option<HashSet<String>>,
    ) -> Self {
        let alias = alias.unwrap_or_else(|| {
            table_alias
                .map(str::to_string)
                .unwrap_or_else(|| table.table_name().name)
                .to_lowercase()
        });
        let constants = sources(select)
            .iter()
            .filter(|s| constant_row(s))
            .map(Source::name)
            .collect();
        Scan {
            table,
            select,
            spec,
            sole,
            variables,
            alias,
            names: names.unwrap_or_else(|| spec.names()),
            constants,
        }
    }

    fn with_select(&self, select: &'q Select, sole: bool, alias: &str) -> Scan<'q, 's> {
        Scan::new(
            self.table,
            None,
            select,
            self.spec,
            sole,
            self.variables,
            Some(alias.to_string()),
            Some(self.spec.names()),
        )
    }

    fn owns(&self, column: &Col<'_>) -> Owns {
        if template_re().is_match(column.name) || crate::sqlx::dynamic(column.name) {
            return Owns::Maybe; // a masked Dataform expression may stand for the column itself
        }
        if column.path || !self.names.contains(&column.name.to_lowercase()) {
            return Owns::No;
        }
        match column.table {
            Some(t) => {
                if t.to_lowercase() == self.alias {
                    Owns::Yes
                } else {
                    Owns::No
                }
            }
            None => {
                if self.sole {
                    Owns::Yes
                } else {
                    Owns::Maybe
                }
            }
        }
    }

    fn label(&self) -> String {
        let table = self.table.table_name();
        match &table.dataset {
            Some(d) => format!("{d}.{}", table.name),
            None => table.name,
        }
    }
}

/// A column a predicate reads.
#[derive(Clone, Copy)]
struct Col<'q> {
    node: &'q Expr,
    table: Option<&'q str>,
    name: &'q str,
    /// A path into a STRUCT column (`t.s.f`): never the partition column.
    path: bool,
}

fn as_col(e: &Expr) -> Option<Col<'_>> {
    match e {
        Expr::Identifier(i) => Some(Col {
            node: e,
            table: None,
            name: &i.value,
            path: false,
        }),
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => Some(Col {
            node: e,
            table: Some(&parts[0].value),
            name: &parts[1].value,
            path: false,
        }),
        Expr::CompoundIdentifier(parts) if parts.len() > 2 => Some(Col {
            node: e,
            table: Some(&parts[0].value),
            name: &parts[1].value,
            path: true,
        }),
        _ => None,
    }
}

fn date_part_position(name: &str) -> Option<usize> {
    Some(match name {
        "DATE_TRUNC" | "DATETIME_TRUNC" | "TIMESTAMP_TRUNC" | "TIME_TRUNC" | "LAST_DAY" => 1,
        "DATE_DIFF" | "DATETIME_DIFF" | "TIMESTAMP_DIFF" | "TIME_DIFF" => 2,
        _ => return None,
    })
}

fn is_date_part(e: &Expr) -> bool {
    match e {
        Expr::Identifier(i) => DATE_PARTS.contains(&i.value.to_ascii_uppercase().as_str()),
        Expr::Function(f) => matches!(f.upper_name().as_str(), "WEEK" | "ISOWEEK"),
        _ => false,
    }
}

/// The direct sub-expressions that are values (date parts left out).
fn value_children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::Extract {
            expr, time_zone, ..
        } => {
            let mut out: Vec<&Expr> = vec![expr];
            out.extend(time_zone.iter().map(|b| &**b));
            out
        }
        Expr::Function(f) => {
            let position = date_part_position(&f.upper_name());
            let mut out = Vec::new();
            for (i, arg) in f.args.iter().enumerate() {
                if let FunctionArg::Expr(a) = arg {
                    if Some(i) == position && is_date_part(a) {
                        continue;
                    }
                    out.push(a);
                }
            }
            if let Some(h) = &f.having {
                out.push(&*h.expr);
            }
            out.extend(f.order_by.iter().map(|o| &o.expr));
            if let Some(WindowType::Spec(spec)) = &f.over {
                out.extend(spec.partition_by.iter());
                out.extend(spec.order_by.iter().map(|o| &o.expr));
            }
            out
        }
        other => other.children(),
    }
}

/// The columns a predicate reads in its own scope (not inside a subquery).
fn columns(node: &Expr) -> Vec<Col<'_>> {
    fn walk<'q>(e: &'q Expr, out: &mut Vec<Col<'q>>) {
        if let Some(c) = as_col(e) {
            out.push(c);
            return;
        }
        for child in value_children(e) {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(node, &mut out);
    out
}

fn has_subquery(node: &Expr) -> bool {
    let mut found = false;
    node.walk_shallow(&mut |e| {
        if matches!(
            e,
            Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) | Expr::InSubquery { .. }
        ) {
            found = true;
        }
        !found
    });
    found
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Prunes,
    No,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SideKind {
    Direct,
    Supported,
    Function,
    Arithmetic,
    Unknown,
}

#[derive(Clone)]
struct Side<'q> {
    kind: SideKind,
    label: String,
    layers: Vec<&'q Expr>,
    column: Option<Col<'q>>,
}

impl Side<'_> {
    fn unknown() -> Self {
        Side {
            kind: SideKind::Unknown,
            label: String::new(),
            layers: Vec::new(),
            column: None,
        }
    }
}

#[derive(Clone)]
struct Verdict<'q> {
    kind: Kind,
    rule: Option<&'static str>,
    node: Option<&'q Expr>,
    detail: String,
    touches: bool,
    pure_: bool,
    side: Option<Side<'q>>,
}

impl<'q> Verdict<'q> {
    fn no_touch() -> Self {
        Verdict {
            kind: Kind::No,
            rule: None,
            node: None,
            detail: String::new(),
            touches: false,
            pure_: false,
            side: None,
        }
    }
}

enum Judged {
    Issue(Issue),
    Gap(String, String),
    Nothing,
}

fn judge(scan: &Scan<'_, '_>, tree: &TreeInfo<'_>) -> Judged {
    let (counted, outer_on) = conditions(scan.select);
    let strict = scan.spec.require_filter == Some(true);
    let verdicts: Vec<Verdict<'_>> = counted.iter().map(|c| predicate(c, scan, strict)).collect();
    let combined = and(&verdicts);
    if combined.kind == Kind::Prunes {
        return Judged::Nothing;
    }
    if pushed_down(scan, tree, 0) {
        return Judged::Nothing; // a filter outside the CTE or subquery may reach the table
    }
    let level = if strict { "error" } else { "warning" };
    let issue = |rule: &str, filter: Option<String>, detail: String, rewrite: Option<String>| {
        Judged::Issue(Issue {
            table: scan.label(),
            partitioning: scan.spec.clone(),
            rule: rule.to_string(),
            level: level.to_string(),
            filter,
            detail,
            rewrite,
        })
    };
    if combined.kind == Kind::Unknown {
        let node = verdicts
            .iter()
            .find(|v| v.kind == Kind::Unknown && v.node.is_some())
            .and_then(|v| v.node);
        let text = match node {
            Some(n) => clip(&text(n), 60),
            None => scan.spec.column.clone(),
        };
        return Judged::Gap(
            format!("whether {} is pruned on {}", scan.label(), scan.spec.column),
            format!("the filter {text} has a shape neither BigQuery's documentation nor a dry run here settles; check_query dry_run=true shows the bytes"),
        );
    }
    if let Some(first) = verdicts.iter().find(|v| v.kind == Kind::No && v.touches) {
        return issue(
            first.rule.unwrap_or("function"),
            first.node.map(text),
            first.detail.clone(),
            rewrite(first, scan),
        );
    }
    for item in &outer_on {
        if predicate(item, scan, strict).kind == Kind::Prunes {
            return issue(
                "outer_join_on",
                Some(text(item)),
                why("outer_join_on").into(),
                None,
            );
        }
    }
    if let Some(own) = counted.iter().find(|c| filters_scan(c, scan)) {
        return issue(
            "other_column",
            Some(text(own)),
            why("other_column").into(),
            None,
        );
    }
    if strict {
        return issue("no_filter", None, why("no_filter").into(), None);
    }
    Judged::Nothing
}

/// `(conjuncts that can prune the scan, conjuncts of outer-join ON clauses)`.
fn conditions(select: &Select) -> (Vec<&Expr>, Vec<&Expr>) {
    let mut counted: Vec<&Expr> = Vec::new();
    let mut outer: Vec<&Expr> = Vec::new();
    if let Some(w) = &select.where_clause {
        counted.extend(flatten(w, BinaryOperator::And));
    }
    for item in &select.from {
        for join in &item.joins {
            let JoinConstraint::On(on) = &join.constraint else {
                continue;
            };
            if matches!(join.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full) {
                outer.extend(flatten(on, BinaryOperator::And)); // an outer join's ON does not prune
            } else {
                counted.extend(flatten(on, BinaryOperator::And));
            }
        }
    }
    if let Some(h) = &select.having {
        counted.extend(flatten(h, BinaryOperator::And)); // HAVING on the grouped column is pushed down
    }
    (counted, outer)
}

fn is_compare(op: BinaryOperator) -> bool {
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

fn is_predicate_shape(node: &Expr) -> bool {
    match node {
        Expr::BinaryOp { op, .. } => is_compare(*op),
        Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::IsNull { .. }
        | Expr::IsBool { .. } => true,
        _ => false,
    }
}

/// Whether a conjunct compares a column of this table with a constant (a filter, not a join).
fn filters_scan(node: &Expr, scan: &Scan<'_, '_>) -> bool {
    if !(is_predicate_shape(node) || matches!(node, Expr::Like { .. })) {
        return false;
    }
    if has_subquery(node) {
        return false;
    }
    let found = columns(node);
    let mine = |c: &Col<'_>| match c.table {
        Some(t) => t.to_lowercase() == scan.alias,
        None => scan.sole,
    };
    !found.is_empty() && found.iter().all(mine)
}

// ------------------------------------------------------------------------------ predicates

fn and<'q>(verdicts: &[Verdict<'q>]) -> Verdict<'q> {
    if let Some(v) = verdicts.iter().find(|v| v.kind == Kind::Prunes) {
        return v.clone();
    }
    if let Some(v) = verdicts.iter().find(|v| v.kind == Kind::Unknown) {
        return v.clone();
    }
    verdicts
        .iter()
        .find(|v| v.touches)
        .cloned()
        .unwrap_or_else(Verdict::no_touch)
}

fn unparen(node: &Expr) -> &Expr {
    node.unnested()
}

fn flatten(node: &Expr, kind: BinaryOperator) -> Vec<&Expr> {
    let mut node = node;
    while let Expr::Nested(inner) = node {
        if matches!(&**inner, Expr::BinaryOp { op, .. } if *op == kind) {
            node = inner;
        } else {
            break;
        }
    }
    match node {
        Expr::BinaryOp { left, op, right } if *op == kind => {
            let mut out = flatten(left, kind);
            out.extend(flatten(right, kind));
            out
        }
        _ => vec![node],
    }
}

/// Whether one predicate lets BigQuery prune the scan (`strict`: and counts as the required
/// partition filter).
fn predicate<'q>(node: &'q Expr, scan: &Scan<'_, '_>, strict: bool) -> Verdict<'q> {
    let node = unparen(node);
    match node {
        Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        } => {
            let kids: Vec<Verdict<'q>> = flatten(node, BinaryOperator::And)
                .into_iter()
                .map(|k| predicate(k, scan, strict))
                .collect();
            let verdict = and(&kids);
            Verdict {
                kind: verdict.kind,
                rule: verdict.rule,
                node: if verdict.kind != Kind::Prunes {
                    verdict.node
                } else {
                    Some(node)
                },
                detail: verdict.detail,
                touches: kids.iter().any(|k| k.touches),
                pure_: kids.iter().all(|k| k.pure_),
                side: verdict.side,
            }
        }
        Expr::BinaryOp {
            op: BinaryOperator::Or,
            ..
        } => {
            let kids: Vec<Verdict<'q>> = flatten(node, BinaryOperator::Or)
                .into_iter()
                .map(|b| predicate(b, scan, strict))
                .collect();
            let touches = kids.iter().any(|k| k.touches);
            let pure_ = kids.iter().all(|k| k.pure_);
            if !touches {
                return Verdict::no_touch();
            }
            let mk = |kind, rule: Option<&'static str>, detail: String, pure_, side| Verdict {
                kind,
                rule,
                node: Some(node),
                detail,
                touches: true,
                pure_,
                side,
            };
            if let Some(failing) = kids.iter().find(|k| k.kind == Kind::No) {
                if !failing.touches {
                    return mk(
                        Kind::No,
                        Some("or_other_column"),
                        why("or_other_column").into(),
                        pure_,
                        None,
                    );
                }
                return mk(
                    Kind::No,
                    failing.rule,
                    failing.detail.clone(),
                    pure_,
                    failing.side.clone(),
                );
            }
            if kids.iter().any(|k| k.kind == Kind::Unknown) {
                return mk(Kind::Unknown, None, String::new(), pure_, None);
            }
            if strict && !pure_ {
                return mk(
                    Kind::No,
                    Some("or_mixed"),
                    why("or_mixed").into(),
                    false,
                    None,
                );
            }
            mk(Kind::Prunes, None, String::new(), pure_, None)
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => {
            let inner = unparen(expr);
            if is_predicate_shape(inner) {
                let v = predicate(inner, scan, strict);
                return Verdict {
                    node: Some(node),
                    ..v
                }; // measured: NOT (ts < c) prunes
            }
            unknown_if_touched(node, scan)
        }
        _ => atom(node, scan),
    }
}

fn unknown_if_touched<'q>(node: &'q Expr, scan: &Scan<'_, '_>) -> Verdict<'q> {
    let owned: Vec<Owns> = columns(node).iter().map(|c| scan.owns(c)).collect();
    if !owned.iter().any(|o| *o != Owns::No) {
        return Verdict::no_touch();
    }
    Verdict {
        kind: Kind::Unknown,
        rule: None,
        node: Some(node),
        detail: String::new(),
        touches: true,
        pure_: owned.iter().all(|o| *o != Owns::No),
        side: None,
    }
}

fn touches(node: Option<&Expr>, scan: &Scan<'_, '_>) -> bool {
    node.is_some_and(|n| columns(n).iter().any(|c| scan.owns(c) != Owns::No))
}

fn touching_argument<'q>(node: &'q Expr, scan: &Scan<'_, '_>) -> &'q Expr {
    value_children(node)
        .into_iter()
        .find(|c| touches(Some(c), scan))
        .unwrap_or(node)
}

fn atom<'q>(node: &'q Expr, scan: &Scan<'_, '_>) -> Verdict<'q> {
    let found = columns(node);
    let owned: Vec<Owns> = found.iter().map(|c| scan.owns(c)).collect();
    if !owned.iter().any(|o| *o != Owns::No) {
        return Verdict::no_touch();
    }
    let pure_ = owned.iter().all(|o| *o != Owns::No);
    let maybe = owned.contains(&Owns::Maybe);
    let result =
        |kind: Kind, rule: Option<&'static str>, detail: String, side: Option<Side<'q>>| {
            // the column may belong to another table of the FROM: never report what is not certain
            let kind = if maybe && kind == Kind::No {
                Kind::Unknown
            } else {
                kind
            };
            Verdict {
                kind,
                rule,
                node: Some(node),
                detail,
                touches: true,
                pure_,
                side,
            }
        };
    let side_result = |side: Side<'q>| {
        let kind = side.kind;
        let detail = side_detail(&side);
        let rule = if kind == SideKind::Arithmetic {
            "arithmetic"
        } else {
            "function"
        };
        result(Kind::No, Some(rule), detail, Some(side))
    };
    let (column_side, others): (&'q Expr, Vec<&'q Expr>) = match node {
        Expr::BinaryOp { left, op, right } if is_compare(*op) => {
            let (in_left, in_right) = (touches(Some(left), scan), touches(Some(right), scan));
            if in_left && in_right {
                return result(Kind::Unknown, None, String::new(), None);
            }
            if in_left {
                (&**left, vec![&**right])
            } else {
                (&**right, vec![&**left])
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            if touches(Some(low), scan) || touches(Some(high), scan) {
                return result(Kind::Unknown, None, String::new(), None);
            }
            (&**expr, vec![&**low, &**high])
        }
        Expr::InList { expr, list, .. } => {
            if !touches(Some(expr), scan) {
                return result(Kind::Unknown, None, String::new(), None);
            }
            (&**expr, list.iter().collect())
        }
        Expr::InUnnest { expr, array, .. } => {
            if !touches(Some(expr), scan) {
                return result(Kind::Unknown, None, String::new(), None);
            }
            (&**expr, vec![&**array])
        }
        Expr::InSubquery { expr, .. } => {
            if !touches(Some(expr), scan) {
                return result(Kind::Unknown, None, String::new(), None);
            }
            let side = column_side_of(expr, scan);
            if matches!(side.kind, SideKind::Function | SideKind::Arithmetic) {
                return side_result(side);
            }
            return result(
                Kind::No,
                Some("dynamic_value"),
                why("in_subquery").into(),
                Some(side),
            );
        }
        Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => (&**expr, Vec::new()),
        Expr::Like { .. } | Expr::LikeQuantified { .. } | Expr::Function(_) | Expr::Cast { .. } => {
            let side = column_side_of(touching_argument(node, scan), scan);
            if matches!(side.kind, SideKind::Function | SideKind::Arithmetic) {
                return side_result(side);
            }
            return result(Kind::Unknown, None, String::new(), None);
        }
        _ => return result(Kind::Unknown, None, String::new(), None),
    };
    let side = column_side_of(column_side, scan);
    if matches!(side.kind, SideKind::Function | SideKind::Arithmetic) {
        return side_result(side);
    }
    match constness(&others, &scan.variables_set(), &scan.constants) {
        Const::Subquery => result(
            Kind::No,
            Some("dynamic_value"),
            why("subquery").into(),
            Some(side),
        ),
        Const::Column => result(
            Kind::No,
            Some("dynamic_value"),
            why("column").into(),
            Some(side),
        ),
        Const::Unknown => result(Kind::Unknown, None, String::new(), Some(side)),
        Const::Constant if side.kind == SideKind::Unknown => {
            result(Kind::Unknown, None, String::new(), Some(side))
        }
        Const::Constant => result(Kind::Prunes, None, String::new(), Some(side)),
    }
}

impl Scan<'_, '_> {
    fn variables_set(&self) -> HashSet<String> {
        self.variables.clone()
    }
}

/// The path from `root` down to `target` (both included), when `target` is inside `root` at the
/// same query level.
fn path_to<'q>(root: &'q Expr, target: &Expr) -> Option<Vec<&'q Expr>> {
    if std::ptr::eq(root, target) {
        return Some(vec![root]);
    }
    for child in value_children(root) {
        if let Some(mut path) = path_to(child, target) {
            path.insert(0, root);
            return Some(path);
        }
    }
    None
}

/// How the side of a comparison that holds the partition column treats it.
fn column_side_of<'q>(node: &'q Expr, scan: &Scan<'_, '_>) -> Side<'q> {
    let node = unparen(node);
    let owned: Vec<Col<'q>> = columns(node)
        .into_iter()
        .filter(|c| scan.owns(c) != Owns::No)
        .collect();
    if owned.len() != 1 {
        return Side::unknown();
    }
    let column = owned[0];
    if std::ptr::eq(column.node, node) {
        return Side {
            kind: SideKind::Direct,
            label: String::new(),
            layers: Vec::new(),
            column: Some(column),
        };
    }
    let Some(path) = path_to(node, column.node) else {
        return Side::unknown();
    };
    // (layer, child) pairs from the column upward
    let pairs: Vec<(&'q Expr, &'q Expr)> = path.windows(2).rev().map(|w| (w[0], w[1])).collect();
    let rank = |k: SideKind| match k {
        SideKind::Supported | SideKind::Direct => 0,
        SideKind::Unknown => 1,
        SideKind::Function | SideKind::Arithmetic => 2,
    };
    let (mut worst, mut label) = (SideKind::Supported, String::new());
    for (layer, child) in &pairs {
        let (mut kind, mut text) = match layer_kind(layer, scan) {
            None => continue, // transparent
            Some(found) => found,
        };
        if kind == SideKind::Supported && !other_arguments_constant(layer, child, scan) {
            kind = SideKind::Function;
            text = format!("{text} with an argument that is not constant");
        }
        if rank(kind) > rank(worst) || (rank(kind) == 2 && rank(worst) == 2 && label.is_empty()) {
            worst = kind;
            label = text;
        }
    }
    Side {
        kind: worst,
        label,
        layers: pairs.iter().map(|(layer, _)| *layer).collect(),
        column: Some(column),
    }
}

fn function_label(node: &Expr) -> String {
    match node {
        Expr::Function(f) => f.upper_name(),
        Expr::Case { .. } => "CASE".into(),
        Expr::Cast { safe, .. } => if *safe { "SAFE_CAST" } else { "CAST" }.into(),
        Expr::Extract { .. } => "EXTRACT".into(),
        Expr::Subscript { .. } => "SUBSCRIPT".into(),
        Expr::FieldAccess { .. } => "DOT".into(),
        Expr::BinaryOp { op, .. } => op.as_str().to_string(),
        _ => "EXPRESSION".into(),
    }
}

fn string_literal(e: &Expr) -> Option<&str> {
    match e {
        Expr::Literal(Literal::String(s)) => Some(&s.value),
        _ => None,
    }
}

/// `(kind, label)` of one function or operator around the partition column; `None` when it is
/// transparent (parentheses).
fn layer_kind(node: &Expr, scan: &Scan<'_, '_>) -> Option<(SideKind, String)> {
    let arithmetic = || Some((SideKind::Arithmetic, "arithmetic".to_string()));
    match node {
        Expr::Nested(_) => return None,
        Expr::BinaryOp {
            op:
                BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Divide,
            ..
        }
        | Expr::UnaryOp {
            op: UnaryOperator::Minus,
            ..
        } => return arithmetic(),
        Expr::Function(f) if matches!(f.upper_name().as_str(), "MOD" | "DIV") => {
            return arithmetic()
        }
        _ => {}
    }
    if scan.spec.integer_range() {
        // "Partition pruning is not supported for functions over an integer range"
        return Some((SideKind::Function, function_label(node)));
    }
    let kind = scan.spec.kind();
    match node {
        Expr::Function(f) => {
            let name = f.upper_name();
            let args: Vec<&Expr> = f
                .args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(e) => Some(e),
                    _ => None,
                })
                .collect();
            match name.as_str() {
                "FORMAT_TIMESTAMP" => {
                    let spec = args.first().and_then(|e| string_literal(e));
                    match spec {
                        Some(s) if FORMATS.contains(&s) => {
                            if args.len() < 3 {
                                Some((SideKind::Supported, name))
                            } else {
                                // a listed format with a time zone: the page's wording would keep
                                // it, no dry run here measured it
                                Some((
                                    SideKind::Unknown,
                                    "FORMAT_TIMESTAMP with a time zone".into(),
                                ))
                            }
                        }
                        Some(s) => {
                            Some((SideKind::Function, format!("FORMAT_TIMESTAMP with '{s}'")))
                        }
                        None => Some((SideKind::Function, name)),
                    }
                }
                // not on the page's list; measured: no pruning with '%Y%m%d', '%Y-%m-%d', '%Y-%m'
                "FORMAT_DATE" => Some((SideKind::Function, name)),
                "TIMESTAMP" => {
                    if kind == "DATE" && args.len() == 1 {
                        Some((SideKind::Supported, "TIMESTAMP(...)".into())) // measured on a DATE column
                    } else {
                        Some((SideKind::Unknown, "TIMESTAMP(...)".into()))
                    }
                }
                n if SUPPORTED.contains(&n) => Some((SideKind::Supported, name)),
                n if UNSUPPORTED.contains(&n) => Some((SideKind::Function, name)),
                _ => Some((SideKind::Unknown, name)),
            }
        }
        Expr::Cast {
            data_type, safe, ..
        } => {
            let target = kumosql_sql::printer::data_type_to_sql(data_type).to_ascii_uppercase();
            let label = format!(
                "{}(... AS {target})",
                if *safe { "SAFE_CAST" } else { "CAST" }
            );
            let basic = matches!(
                data_type,
                DataType::String(_)
                    | DataType::Bytes(_)
                    | DataType::Int64
                    | DataType::Numeric(..)
                    | DataType::BigNumeric(..)
                    | DataType::Float64
                    | DataType::Bool
                    | DataType::Json
            );
            if basic {
                Some((SideKind::Function, label))
            } else if matches!(data_type, DataType::Date) {
                // measured: SAFE_CAST(ts AS DATE) does not prune
                Some((
                    if *safe {
                        SideKind::Function
                    } else {
                        SideKind::Supported
                    },
                    label,
                ))
            } else if matches!(data_type, DataType::Timestamp) && !*safe && kind == "DATE" {
                Some((SideKind::Supported, label)) // measured on a DATE column
            } else {
                Some((SideKind::Unknown, label))
            }
        }
        Expr::Extract { part, .. } => {
            let part = match &**part {
                Expr::Identifier(i) => i.value.to_ascii_uppercase(),
                Expr::Literal(Literal::String(s)) => s.value.to_ascii_uppercase(),
                _ => String::new(),
            };
            let label = format!("EXTRACT({part} ...)");
            if part == "YEAR" || (part == "DATE" && kind != "DATE") {
                Some((SideKind::Supported, label))
            } else {
                Some((SideKind::Function, label))
            }
        }
        other => Some((SideKind::Unknown, function_label(other))),
    }
}

fn other_arguments_constant(layer: &Expr, child: &Expr, scan: &Scan<'_, '_>) -> bool {
    value_children(layer)
        .into_iter()
        .filter(|v| !std::ptr::eq(*v, child))
        .all(|v| constness(&[v], &scan.variables_set(), &scan.constants) == Const::Constant)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Const {
    Constant,
    /// Reads a table.
    Subquery,
    Column,
    Unknown,
}

/// For the values a column is compared with.
fn constness(nodes: &[&Expr], variables: &HashSet<String>, constants: &HashSet<String>) -> Const {
    let mut worst = Const::Constant;
    for node in nodes {
        match const_of(node, variables, constants) {
            found @ (Const::Subquery | Const::Column) => return found,
            Const::Unknown => worst = Const::Unknown,
            Const::Constant => {}
        }
    }
    worst
}

fn const_of(node: &Expr, variables: &HashSet<String>, constants: &HashSet<String>) -> Const {
    match node {
        Expr::Subquery(query) => {
            let from_less = match &query.body {
                SetExpr::Select(select) if query.pipes.is_empty() && select.from.is_empty() => {
                    Some(select)
                }
                _ => None,
            };
            let Some(select) = from_less else {
                return Const::Subquery;
            };
            // a scalar subquery with no FROM is folded into a constant (measured)
            let values: Vec<&Expr> = select
                .projection
                .iter()
                .filter_map(|p| match p {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                })
                .collect();
            constness(&values, variables, &HashSet::new())
        }
        Expr::Exists(_) | Expr::ArraySubquery(_) | Expr::InSubquery { .. } => Const::Subquery,
        _ => {
            if let Some(c) = as_col(node) {
                if template_re().is_match(c.name) || crate::sqlx::dynamic(c.name) {
                    return Const::Unknown; // a Dataform ${...}: its text is not known here
                }
                return match c.table {
                    None if variables.contains(&c.name.to_lowercase()) => Const::Constant,
                    Some(t) if !c.path && constants.contains(&t.to_lowercase()) => Const::Constant,
                    _ => Const::Column,
                };
            }
            if let Expr::Function(f) = node {
                let name = f.upper_name();
                if name == "RAND" || !crate::signatures::is_builtin(&name) {
                    return Const::Unknown; // a function not known here
                }
            }
            constness(&value_children(node), variables, constants)
        }
    }
}

fn side_detail(side: &Side<'_>) -> String {
    if side.kind == SideKind::Arithmetic {
        return why("arithmetic").into();
    }
    format!("{} {}", side.label, why("function"))
}

// ------------------------------------------------------------------------------ pushdown

/// Whether a query that reads this scan's rows (as a subquery or a CTE) has a filter that may
/// reach it. Conservative: any filter of a reader that compares a column of the derived table with
/// constants counts, except an aggregate or window value, and any column when the reader uses a
/// window of the derived table that is not partitioned by it.
fn pushed_down(scan: &Scan<'_, '_>, tree: &TreeInfo<'_>, depth: usize) -> bool {
    let derived = scan.select;
    let Some(readers) = tree.readers.get(&address(derived)) else {
        return false;
    };
    for (reader, alias) in readers {
        let windows = windows_read(derived, reader, alias);
        let (counted, _) = conditions(reader);
        for atom_node in &counted {
            for column in columns(atom_node) {
                if let Some(t) = column.table {
                    if t.to_lowercase() != *alias {
                        continue;
                    }
                }
                let name = column.name.to_lowercase();
                if !pushable(derived, &name, &windows) {
                    continue;
                }
                let probe = Scan::new(
                    scan.table,
                    None,
                    reader,
                    scan.spec,
                    true,
                    scan.variables,
                    Some(alias.clone()),
                    Some(HashSet::from([name])),
                );
                if predicate(atom_node, &probe, false).kind == Kind::Prunes {
                    return true;
                }
            }
        }
        if depth < 6 && pushed_down(&scan.with_select(reader, false, alias), tree, depth + 1) {
            return true;
        }
    }
    false
}

fn windows_in(e: &Expr) -> Vec<&kumosql_sql::ast::WindowSpec> {
    let mut found = Vec::new();
    e.walk_shallow(&mut |node| {
        if let Expr::Function(f) = node {
            if let Some(WindowType::Spec(spec)) = &f.over {
                found.push(spec);
            }
        }
        true
    });
    found
}

/// The windows of `derived`'s output that `reader` reads (all of them when it reads `*`).
fn windows_read<'q>(
    derived: &'q Select,
    reader: &Select,
    alias: &str,
) -> Vec<&'q kumosql_sql::ast::WindowSpec> {
    let mut read: HashSet<String> = HashSet::new();
    let mut collect = |e: &Expr| {
        for c in columns(e) {
            if c.table.is_none_or(|t| t.to_lowercase() == alias) {
                read.insert(c.name.to_lowercase());
            }
        }
    };
    for item in &reader.projection {
        if let SelectItem::Expr { expr, .. } = item {
            collect(expr);
        }
    }
    for e in [&reader.where_clause, &reader.having, &reader.qualify]
        .into_iter()
        .flatten()
    {
        collect(e);
    }
    let star = reader.projection.iter().any(SelectItem::is_star);
    let mut found = Vec::new();
    for item in &derived.projection {
        let SelectItem::Expr { expr, .. } = item else {
            continue;
        };
        let name = item.output_name().unwrap_or_default().to_lowercase();
        if star || read.contains(&name) {
            found.extend(windows_in(expr));
        }
    }
    found
}

fn has_aggregate_or_window(e: &Expr) -> bool {
    let mut found = false;
    e.walk_shallow(&mut |node| {
        if let Expr::Function(f) = node {
            if f.over.is_some() || crate::signatures::is_aggregate(&f.upper_name()) {
                found = true;
            }
        }
        !found
    });
    found
}

/// Whether a filter on output `name` of `derived` can be pushed below it.
fn pushable(derived: &Select, name: &str, windows: &[&kumosql_sql::ast::WindowSpec]) -> bool {
    let mut found: Option<&Expr> = None;
    for item in &derived.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if item.output_name().unwrap_or_default().to_lowercase() == name {
                found = Some(expr);
                break;
            }
        }
    }
    if found.is_some_and(has_aggregate_or_window) {
        return false;
    }
    if !windows.is_empty() {
        let source = found
            .and_then(as_col)
            .map(|c| c.name.to_lowercase())
            .unwrap_or_else(|| name.to_string());
        for window in windows {
            let keys: HashSet<String> = window
                .partition_by
                .iter()
                .flat_map(columns)
                .map(|c| c.name.to_lowercase())
                .collect();
            if !keys.contains(&source) {
                return false;
            }
        }
    }
    true
}

// ------------------------------------------------------------------------------ rewrites

/// A pruning-friendly predicate with the same rows, when it is mechanical.
fn rewrite(verdict: &Verdict<'_>, scan: &Scan<'_, '_>) -> Option<String> {
    let node = verdict.node?;
    if verdict.rule == Some("or_mixed") {
        return or_rewrite(node, scan);
    }
    let side = verdict.side.as_ref()?;
    side.column?;
    match verdict.rule {
        Some("function") => function_rewrite(node, side, scan),
        Some("arithmetic") => arithmetic_rewrite(node, side, scan),
        Some("dynamic_value") => transitive_rewrite(node, side, scan),
        _ => None,
    }
}

fn column_text(side: &Side<'_>) -> String {
    side.column.map(|c| expr_to_sql(c.node)).unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Cmp(BinaryOperator),
    In,
    Between,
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

fn contains(root: &Expr, target: &Expr) -> bool {
    path_to(root, target).is_some()
}

/// `(operator, values)` of a comparison whose column side is `side`, the operator as seen from
/// the column.
fn parts<'q>(node: &'q Expr, side: &Side<'_>) -> Option<(Op, Vec<&'q Expr>)> {
    let column = side.column?.node;
    match node {
        Expr::BinaryOp { left, op, right } if is_compare(*op) => {
            if contains(left, column) {
                Some((Op::Cmp(*op), vec![&**right]))
            } else {
                Some((Op::Cmp(flip(*op)), vec![&**left]))
            }
        }
        Expr::InList {
            list,
            negated: false,
            ..
        } => Some((Op::In, list.iter().collect())),
        Expr::Between {
            low,
            high,
            negated: false,
            ..
        } => Some((Op::Between, vec![&**low, &**high])),
        _ => None,
    }
}

fn emit(column: &str, op: Op, values: &[String]) -> String {
    match op {
        Op::In => format!("{column} IN ({})", values.join(", ")),
        Op::Between => format!("{column} BETWEEN {} AND {}", values[0], values[1]),
        Op::Cmp(o) => format!("{column} {} {}", o.as_str(), values[0]),
    }
}

fn day(text: &str) -> Option<String> {
    let re = {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("valid"))
    };
    if !re.is_match(text) {
        return None;
    }
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .map(|d| d.format("%Y-%m-%d").to_string())
}

fn hour(text: &str) -> Option<String> {
    let re = {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"^(\d{4}-\d{2}-\d{2}) (\d{2})$").expect("valid"))
    };
    let caps = re.captures(text)?;
    day(&caps[1])?;
    let h: u32 = caps[2].parse().ok()?;
    (h <= 23).then(|| format!("{} {}:00:00", &caps[1], &caps[2]))
}

/// `CAST(d AS STRING) = '2024-01-01'` -> `d = DATE '2024-01-01'`; `FORMAT_DATE` likewise.
fn function_rewrite(node: &Expr, side: &Side<'_>, scan: &Scan<'_, '_>) -> Option<String> {
    let layers: Vec<&Expr> = side
        .layers
        .iter()
        .copied()
        .filter(|l| !matches!(l, Expr::Nested(_)))
        .collect();
    if layers.len() != 1 {
        return None;
    }
    let layer = layers[0];
    let (op, values) = parts(node, side)?;
    let texts: Vec<&str> = values
        .iter()
        .map(|v| string_literal(v))
        .collect::<Option<Vec<_>>>()?;
    if texts.is_empty() {
        return None;
    }
    let column = column_text(side);
    let kind = scan.spec.kind();
    let dates = |days: Vec<Option<String>>| -> Option<Vec<String>> {
        days.into_iter()
            .map(|d| d.map(|d| format!("DATE '{d}'")))
            .collect()
    };
    if let Expr::Cast {
        data_type: DataType::String(_),
        safe: false,
        ..
    } = layer
    {
        if kind == "DATE" {
            let found = dates(texts.iter().map(|t| day(t)).collect())?;
            return Some(emit(&column, op, &found));
        }
        return None;
    }
    if let Expr::Function(f) = layer {
        let name = f.upper_name();
        let args: Vec<&Expr> = f
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                _ => None,
            })
            .collect();
        let fmt = args.first().and_then(|e| string_literal(e))?;
        if args.len() > 2 {
            return None; // a time zone
        }
        if kind == "DATE" && name == "FORMAT_DATE" {
            if FORMATS.contains(&fmt) {
                let found = dates(
                    texts
                        .iter()
                        .map(|t| match t.len() {
                            8 if fmt == "%Y%m%d" => {
                                day(&format!("{}-{}-{}", &t[..4], &t[4..6], &t[6..]))
                            }
                            10 if fmt != "%Y%m%d" => day(t),
                            8 | 10 => day(t),
                            _ => None,
                        })
                        .collect(),
                )?;
                return Some(emit(&column, op, &found));
            }
            if fmt == "%Y-%m" || fmt == "%Y%m" {
                let found = dates(
                    texts
                        .iter()
                        .map(|t| match t.len() {
                            7 if fmt == "%Y-%m" => day(&format!("{t}-01")),
                            6 if fmt == "%Y%m" => day(&format!("{}-{}-01", &t[..4], &t[4..])),
                            _ => None,
                        })
                        .collect(),
                )?;
                return Some(emit(&format!("DATE_TRUNC({column}, MONTH)"), op, &found));
            }
        }
        if kind == "TIMESTAMP"
            && name == "FORMAT_TIMESTAMP"
            && (fmt == "%Y-%m-%d %H" || fmt == "%F %H")
            && matches!(op, Op::Cmp(BinaryOperator::Eq) | Op::In)
        {
            let found: Vec<String> = texts
                .iter()
                .map(|t| hour(t).map(|h| format!("TIMESTAMP '{h}'")))
                .collect::<Option<Vec<_>>>()?;
            return Some(emit(
                &format!("TIMESTAMP_TRUNC({column}, HOUR)"),
                op,
                &found,
            ));
        }
    }
    None
}

fn int_literal(e: &Expr) -> Option<i64> {
    match e.unnested() {
        Expr::Literal(Literal::Int(n)) => n.parse().ok(),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match &**expr {
            Expr::Literal(Literal::Int(n)) => n.parse::<i64>().ok().map(|v| -v),
            _ => None,
        },
        _ => None,
    }
}

enum Typed {
    Date,
    Datetime,
    Other,
}

fn typed_value(e: &Expr) -> Typed {
    match e {
        Expr::Literal(Literal::Date(_)) => Typed::Date,
        Expr::Literal(Literal::Datetime(_)) => Typed::Datetime,
        Expr::Cast {
            data_type: DataType::Date,
            ..
        } => Typed::Date,
        Expr::Cast {
            data_type: DataType::Datetime,
            ..
        } => Typed::Datetime,
        _ => Typed::Other,
    }
}

/// `ts + INTERVAL 1 DAY > c` -> `ts > TIMESTAMP_SUB(c, INTERVAL 1 DAY)`; `id + 1 BETWEEN 30 AND
/// 50` -> `id BETWEEN 29 AND 49`. Only a literal amount of a fixed-length unit moves.
fn arithmetic_rewrite(node: &Expr, side: &Side<'_>, scan: &Scan<'_, '_>) -> Option<String> {
    let layers: Vec<&Expr> = side
        .layers
        .iter()
        .copied()
        .filter(|l| !matches!(l, Expr::Nested(_)))
        .collect();
    if layers.len() != 1 {
        return None;
    }
    let Expr::BinaryOp {
        left,
        op: op @ (BinaryOperator::Plus | BinaryOperator::Minus),
        right,
    } = layers[0]
    else {
        return None;
    };
    let column = column_text(side);
    let column_left = contains(left, side.column?.node);
    let shift: &Expr = if column_left { right } else { left };
    if *op == BinaryOperator::Minus && !column_left {
        return None; // c - ts: the sign of the column flips
    }
    let adding = *op == BinaryOperator::Plus;
    let (cmp, values) = parts(node, side)?;
    if cmp == Op::In {
        return None;
    }
    if scan.spec.integer_range() {
        let step = int_literal(shift)?;
        let moved: Vec<String> = values
            .iter()
            .map(|v| int_literal(v).map(|n| (if adding { n - step } else { n + step }).to_string()))
            .collect::<Option<Vec<_>>>()?;
        return Some(emit(&column, cmp, &moved));
    }
    let Expr::Literal(Literal::Interval(interval)) = shift else {
        return None;
    };
    let amount_ok = int_literal(&interval.value).is_some()
        || string_literal(&interval.value).is_some_and(|s| {
            let t = s.trim_start_matches('-');
            !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
        });
    if !amount_ok || interval.trailing.is_some() {
        return None; // a computed amount does not prune either
    }
    let unit = interval.leading.to_ascii_uppercase();
    let interval_text = text(shift);
    let kind = scan.spec.kind();
    let function = if kind == "TIMESTAMP" && FIXED_UNITS.contains(&unit.as_str()) {
        if adding {
            "TIMESTAMP_SUB"
        } else {
            "TIMESTAMP_ADD"
        }
    } else if kind == "DATE"
        && values
            .iter()
            .all(|v| !matches!(typed_value(v), Typed::Other))
    {
        if values.iter().all(|v| matches!(typed_value(v), Typed::Date)) {
            if unit != "DAY" && unit != "WEEK" {
                return None; // DATE_SUB takes no unit below a day
            }
            if adding {
                "DATE_SUB"
            } else {
                "DATE_ADD"
            }
        } else if FIXED_UNITS.contains(&unit.as_str()) || unit == "WEEK" {
            if adding {
                "DATETIME_SUB"
            } else {
                "DATETIME_ADD"
            }
        } else {
            return None;
        }
    } else {
        return None; // MONTH, QUARTER, YEAR: months differ in length
    };
    let moved: Vec<String> = values
        .iter()
        .map(|v| format!("{function}({}, {interval_text})", literal_text(v)))
        .collect();
    Some(emit(&column, cmp, &moved))
}

fn literal_text(node: &Expr) -> String {
    if let Expr::Cast {
        expr, data_type, ..
    } = node
    {
        if let Some(s) = string_literal(expr) {
            return format!(
                "{} '{s}'",
                kumosql_sql::printer::data_type_to_sql(data_type).to_ascii_uppercase()
            );
        }
    }
    text(node)
}

/// `e.d = c.d` with `c.d = DATE '2024-01-01'` in the same query -> `e.d = DATE '2024-01-01'`.
fn transitive_rewrite(node: &Expr, side: &Side<'_>, scan: &Scan<'_, '_>) -> Option<String> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = node
    else {
        return None;
    };
    if side.kind != SideKind::Direct {
        return None;
    }
    let column = side.column?;
    let other = if contains(left, column.node) {
        &**right
    } else {
        &**left
    };
    let other = as_col(other)?;
    let key = (
        other.table.unwrap_or("").to_lowercase(),
        other.name.to_lowercase(),
    );
    let (counted, _) = conditions(scan.select);
    for conjunct in counted {
        if std::ptr::eq(conjunct, node) || !is_predicate_shape(conjunct) {
            continue;
        }
        if matches!(
            conjunct,
            Expr::IsNull { .. } | Expr::IsBool { .. } | Expr::InSubquery { .. }
        ) {
            continue;
        }
        let found = columns(conjunct);
        if found.len() != 1
            || (
                found[0].table.unwrap_or("").to_lowercase(),
                found[0].name.to_lowercase(),
            ) != key
        {
            continue;
        }
        if has_subquery(conjunct) {
            continue;
        }
        let mut copy = conjunct.clone();
        let replacement = column.node.clone();
        let target = found[0].node.clone();
        replace_expr(&mut copy, &target, &replacement);
        return Some(text(&copy));
    }
    None
}

fn replace_expr(root: &mut Expr, target: &Expr, replacement: &Expr) {
    if root == target {
        *root = replacement.clone();
        return;
    }
    kumosql_sql::ast::walk_expr_mut(root, false, &mut |e| {
        if e == target {
            *e = replacement.clone();
        }
    });
}

/// `(d = A AND x) OR (d = B AND y)` -> `(d = A OR d = B) AND ((d = A AND x) OR (d = B AND y))`.
fn or_rewrite(node: &Expr, scan: &Scan<'_, '_>) -> Option<String> {
    let mut found = Vec::new();
    for branch in flatten(node, BinaryOperator::Or) {
        let conjuncts = flatten(unparen(branch), BinaryOperator::And);
        let own: Vec<String> = conjuncts
            .iter()
            .filter(|c| {
                let v = predicate(c, scan, false);
                v.kind == Kind::Prunes && v.pure_
            })
            .map(|c| text(c))
            .collect();
        if own.is_empty() {
            return None;
        }
        found.push(own.join(" AND "));
    }
    let result = format!("({}) AND ({})", found.join(" OR "), text(node));
    (result.chars().count() <= 180).then_some(result)
}

fn text(node: &Expr) -> String {
    static CAST: OnceLock<Regex> = OnceLock::new();
    static INTERVAL: OnceLock<Regex> = OnceLock::new();
    let sql = expr_to_sql(node);
    let cast = CAST.get_or_init(|| {
        Regex::new(r"CAST\('([^']*)' AS (DATE|TIMESTAMP|DATETIME)\)").expect("valid")
    });
    let interval = INTERVAL.get_or_init(|| Regex::new(r"INTERVAL '(-?\d+)' ").expect("valid"));
    let sql = cast.replace_all(&sql, "$2 '$1'");
    interval.replace_all(&sql, "INTERVAL $1 ").into_owned()
}

// ------------------------------------------------------------------------------ what is known

/// The partitioning a Dataform `partitionBy` expression gives (`DATE(created_at)` ->
/// `created_at`), or `None`. `column_type` gives a column's type when it is known.
pub fn partitioning_from_expression(
    expression: &str,
    column_type: &dyn Fn(&str) -> Option<String>,
) -> Option<Partitioning> {
    let input = crate::sqlx::prepare(expression).ok()?;
    let tree = parse_expr(&input.sql).ok()?;
    let mut names: Vec<String> = Vec::new();
    for c in columns(&tree) {
        if !names
            .iter()
            .any(|n| n.to_lowercase() == c.name.to_lowercase())
        {
            names.push(c.name.to_string());
        }
    }
    if names.len() != 1 {
        return None;
    }
    let column = names.remove(0);
    if crate::sqlx::dynamic(&column) {
        return None;
    }
    let known = column_type(&column)
        .map(|t| t.to_ascii_uppercase())
        .filter(|t| !t.is_empty());
    let folded = column.to_lowercase();
    if PSEUDO.contains(&folded.as_str()) {
        let kind = if folded == "_partitiontime" {
            "TIMESTAMP"
        } else {
            "DATE"
        };
        return Some(Partitioning::new(column.to_ascii_uppercase(), Some(kind)));
    }
    let tree = tree.unnested();
    match tree {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            Some(Partitioning::new(column, known.as_deref()))
        }
        Expr::Function(f) => match f.upper_name().as_str() {
            "TIMESTAMP_TRUNC" => Some(Partitioning::new(column, Some("TIMESTAMP"))),
            "DATETIME_TRUNC" => Some(Partitioning::new(column, Some("DATETIME"))),
            "DATE" | "DATE_TRUNC" => Some(Partitioning::new(column, known.as_deref())),
            "RANGE_BUCKET" => Some(Partitioning::new(column, Some("INT64"))),
            _ => None,
        },
        Expr::Cast {
            data_type: DataType::Date,
            ..
        } => Some(Partitioning::new(column, known.as_deref())),
        _ => None,
    }
}

/// `(partitioning, known)` from a schema snapshot's rows of one table; `known` is true when the
/// snapshot says the table is not partitioned. `rows`: `(column, data_type, is_partitioning,
/// require_partition_filter)`.
pub fn snapshot_partitioning(
    rows: &[(String, String, Option<bool>, Option<bool>)],
) -> (Option<Partitioning>, bool) {
    if rows.is_empty() || rows.iter().all(|r| r.2.is_none()) {
        return (None, false);
    }
    let found: Vec<&(String, String, Option<bool>, Option<bool>)> =
        rows.iter().filter(|r| r.2 == Some(true)).collect();
    let require = rows.iter().find_map(|r| r.3);
    let from = |column: &str, kind: Option<&str>| Partitioning {
        column: column.to_string(),
        column_type: kind.map(str::to_string),
        require_filter: require,
        source: "schema snapshot".into(),
    };
    if found.len() == 1 {
        let kind = found[0]
            .1
            .to_ascii_uppercase()
            .split('<')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let kind =
            matches!(kind.as_str(), "DATE" | "TIMESTAMP" | "DATETIME" | "INT64").then_some(kind);
        return (Some(from(&found[0].0, kind.as_deref())), true);
    }
    if found.is_empty() {
        return (None, true);
    }
    if found
        .iter()
        .all(|r| PSEUDO.contains(&r.0.to_lowercase().as_str()))
    {
        return (Some(from("_PARTITIONTIME", Some("TIMESTAMP"))), true);
    }
    (None, false)
}

/// What KumoSQL knows about how a table is partitioned, combining the schema snapshot (`snapshot`,
/// with `says`: the snapshot describes the table), the model's Dataform config and the saved table
/// metadata. `None` when none of them says, or when they disagree.
pub fn combine(
    snapshot: Option<Partitioning>,
    says: bool,
    config: Option<Partitioning>,
    catalog: Option<Partitioning>,
) -> Option<Partitioning> {
    if let (Some(s), Some(c)) = (&snapshot, &config) {
        if s.names() != c.names() {
            return None;
        }
    }
    if says && snapshot.is_none() {
        return None; // the deployed table is not partitioned
    }
    let chosen = snapshot
        .clone()
        .or_else(|| config.clone())
        .or_else(|| catalog.clone())?;
    let same: Vec<&Partitioning> = [&snapshot, &config, &catalog]
        .into_iter()
        .flatten()
        .filter(|s| s.names() == chosen.names())
        .collect();
    let requires: Vec<Option<bool>> = same.iter().map(|s| s.require_filter).collect();
    let require = if requires.contains(&Some(true)) {
        Some(true)
    } else if requires.contains(&Some(false)) {
        Some(false)
    } else {
        None
    };
    let kind = chosen
        .column_type
        .clone()
        .or_else(|| same.iter().find_map(|s| s.column_type.clone()));
    Some(Partitioning {
        column: chosen.column,
        column_type: kind,
        require_filter: require,
        source: chosen.source,
    })
}

/// The partitioning a saved `tables.get` answer carries (the opt-in schema fetch keeps it).
pub fn catalog_partitioning(
    layout: Option<&kumosql_bq::catalog::TablePartitioning>,
) -> Option<Partitioning> {
    let layout = layout?;
    if layout.column.is_empty() {
        return None;
    }
    Some(Partitioning {
        column: layout.column.clone(),
        column_type: layout.column_type.clone(),
        require_filter: layout.require_filter,
        source: "BigQuery table metadata".into(),
    })
}

/// The script variables (`DECLARE a, b ...`) in some statements: a filter may compare with them.
pub fn declared_variables<'a>(statements: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)\bDECLARE\s+([A-Za-z_]\w*(?:\s*,\s*[A-Za-z_]\w*)*)").expect("valid")
    });
    let mut names: Vec<String> = Vec::new();
    for text in statements {
        let Ok(input) = crate::sqlx::prepare(text) else {
            continue;
        };
        for caps in re.captures_iter(&input.sql) {
            for part in caps[1].split(',') {
                let part = part.trim().to_string();
                if !names.contains(&part) {
                    names.push(part);
                }
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day_partitioned(require: Option<bool>) -> Partitioning {
        Partitioning {
            column: "event_date".into(),
            column_type: Some("DATE".into()),
            require_filter: require,
            source: "schema snapshot".into(),
        }
    }

    fn check(sql: &str, spec: Partitioning) -> (Vec<Issue>, Vec<(String, String)>) {
        let lookup = move |name: &str| (name == "p.d.events").then(|| spec.clone());
        check_sql(sql, &lookup).unwrap()
    }

    #[test]
    fn cast_as_string_does_not_prune_and_has_a_rewrite() {
        let (issues, gaps) = check(
            "SELECT * FROM p.d.events WHERE CAST(event_date AS STRING) IN ('2024-01-01', '2024-01-02')",
            day_partitioned(None),
        );
        assert!(gaps.is_empty());
        assert_eq!(issues.len(), 1);
        let issue = &issues[0];
        assert_eq!(issue.rule, "function");
        assert_eq!(issue.level, "warning");
        assert_eq!(
            issue.rewrite.as_deref(),
            Some("event_date IN (DATE '2024-01-01', DATE '2024-01-02')")
        );
        assert!(issue.what().contains("BigQuery reads every partition"));
        assert_eq!(issue.finding()["check"], "partition_pruning");
    }

    #[test]
    fn direct_and_supported_filters_prune() {
        for sql in [
            "SELECT * FROM p.d.events WHERE event_date = DATE '2024-01-01'",
            "SELECT * FROM p.d.events WHERE event_date BETWEEN DATE '2024-01-01' AND CURRENT_DATE()",
            "SELECT * FROM p.d.events WHERE DATE_TRUNC(event_date, MONTH) = DATE '2024-01-01'",
            "SELECT * FROM p.d.events WHERE NOT (event_date < DATE '2024-01-01')",
            "SELECT * FROM p.d.events WHERE event_date > (SELECT DATE '2024-01-01')",
            "SELECT * FROM p.d.events WHERE x = 1 AND event_date >= '2024-01-01'",
        ] {
            let (issues, gaps) = check(sql, day_partitioned(Some(true)));
            assert!(issues.is_empty() && gaps.is_empty(), "{sql}: {issues:?} {gaps:?}");
        }
    }

    #[test]
    fn required_filter_missing_is_an_error() {
        let (issues, _) = check("SELECT * FROM p.d.events", day_partitioned(Some(true)));
        assert_eq!(issues[0].rule, "no_filter");
        assert_eq!(issues[0].check(), "partition_filter_required");
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE user_id = 3",
            day_partitioned(Some(true)),
        );
        assert_eq!(issues[0].rule, "other_column");
        let (silent, _) = check("SELECT * FROM p.d.events", day_partitioned(None));
        assert!(silent.is_empty());
    }

    #[test]
    fn dynamic_values_or_and_outer_join() {
        let spec = day_partitioned(None);
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE event_date = (SELECT MAX(d) FROM p.d.days)",
            spec.clone(),
        );
        assert_eq!(issues[0].rule, "dynamic_value");
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE event_date IN (SELECT d FROM p.d.days)",
            spec.clone(),
        );
        assert_eq!(issues[0].detail, why("in_subquery"));
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE event_date = DATE '2024-01-01' OR user_id = 3",
            spec.clone(),
        );
        assert_eq!(issues[0].rule, "or_other_column");
        let (issues, _) = check(
            "SELECT * FROM p.d.users u LEFT JOIN p.d.events e ON e.user_id = u.id AND e.event_date = DATE '2024-01-01'",
            day_partitioned(Some(true)),
        );
        assert_eq!(issues[0].rule, "outer_join_on");
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE (event_date = DATE '2024-01-01' AND x = 1) OR (event_date = DATE '2024-01-02' AND y = 2)",
            day_partitioned(Some(true)),
        );
        assert_eq!(issues[0].rule, "or_mixed");
        assert!(issues[0]
            .rewrite
            .as_deref()
            .unwrap()
            .starts_with("(event_date = DATE '2024-01-01' OR event_date = DATE '2024-01-02') AND"));
    }

    #[test]
    fn arithmetic_rewrites_only_fixed_units() {
        let ts = Partitioning {
            column: "ts".into(),
            column_type: Some("TIMESTAMP".into()),
            require_filter: None,
            source: String::new(),
        };
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE ts + INTERVAL 1 DAY > CURRENT_TIMESTAMP()",
            ts.clone(),
        );
        assert_eq!(issues[0].rule, "arithmetic");
        assert_eq!(
            issues[0].rewrite.as_deref(),
            Some("ts > TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 DAY)")
        );
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE ts + INTERVAL 1 MONTH > CURRENT_TIMESTAMP()",
            ts,
        );
        assert_eq!(issues[0].rule, "arithmetic");
        assert_eq!(issues[0].rewrite, None);
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE event_date + INTERVAL 1 MONTH > DATE '2024-01-01'",
            day_partitioned(None),
        );
        assert_eq!(issues[0].rewrite, None, "never across MONTH");
        let (issues, _) = check(
            "SELECT * FROM p.d.events WHERE event_date + INTERVAL 2 DAY >= DATE '2024-01-10'",
            day_partitioned(None),
        );
        assert_eq!(
            issues[0].rewrite.as_deref(),
            Some("event_date >= DATE_SUB(DATE '2024-01-10', INTERVAL 2 DAY)")
        );
    }

    #[test]
    fn undecided_shapes_are_gaps_not_findings() {
        let ts = Partitioning {
            column: "ts".into(),
            column_type: Some("TIMESTAMP".into()),
            require_filter: None,
            source: String::new(),
        };
        let (issues, gaps) = check(
            "SELECT * FROM p.d.events WHERE FORMAT_TIMESTAMP('%F', ts, 'America/New_York') = '2024-01-01'",
            ts,
        );
        assert!(issues.is_empty());
        assert_eq!(gaps.len(), 1);
        // an unqualified column with two tables in scope is never reported
        let (issues, _) = check(
            "SELECT * FROM p.d.events JOIN p.d.users USING (id) WHERE CAST(event_date AS STRING) = '2024-01-01'",
            day_partitioned(None),
        );
        assert!(issues.is_empty());
        // unknown partitioning is silent
        let lookup = |_: &str| None;
        let (issues, gaps) = check_sql(
            "SELECT * FROM p.d.events WHERE CAST(d AS STRING) = 'x'",
            &lookup,
        )
        .unwrap();
        assert!(issues.is_empty() && gaps.is_empty());
    }

    #[test]
    fn a_filter_outside_a_cte_is_pushed_down() {
        let (issues, _) = check(
            "WITH e AS (SELECT event_date AS day, user_id FROM p.d.events) SELECT * FROM e WHERE day = DATE '2024-01-01'",
            day_partitioned(Some(true)),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let (issues, _) = check(
            "SELECT * FROM (SELECT event_date, user_id FROM p.d.events) t WHERE t.event_date = DATE '2024-01-01'",
            day_partitioned(Some(true)),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let (issues, _) = check(
            "SELECT * FROM (SELECT event_date, ROW_NUMBER() OVER (PARTITION BY user_id ORDER BY ts) AS rn FROM p.d.events) t WHERE event_date = DATE '2024-01-01'",
            day_partitioned(Some(true)),
        );
        assert_eq!(
            issues.len(),
            1,
            "a window partitioned by another column stops pushdown"
        );
    }

    #[test]
    fn script_variables_are_constants() {
        let lookup = |name: &str| (name == "p.d.events").then(|| day_partitioned(None));
        let tree = parse_query("SELECT * FROM p.d.events WHERE event_date = run_day").unwrap();
        let by_name = |t: &TableName| lookup(&t.dotted().to_lowercase());
        let (issues, _) = check_query(&tree, &by_name, &["run_day".to_string()]);
        assert!(issues.is_empty());
        let (issues, _) = check_query(&tree, &by_name, &[]);
        assert_eq!(issues[0].rule, "dynamic_value");
        assert_eq!(
            declared_variables(["DECLARE run_day, other DATE DEFAULT CURRENT_DATE();"]),
            vec!["run_day", "other"]
        );
    }

    #[test]
    fn partitioning_sources() {
        let none = |_: &str| None;
        assert_eq!(
            partitioning_from_expression("DATE(created_at)", &none)
                .unwrap()
                .column,
            "created_at"
        );
        assert_eq!(
            partitioning_from_expression("TIMESTAMP_TRUNC(ts, DAY)", &none)
                .unwrap()
                .column_type
                .as_deref(),
            Some("TIMESTAMP")
        );
        assert_eq!(
            partitioning_from_expression("RANGE_BUCKET(id, GENERATE_ARRAY(0, 100, 10))", &none)
                .unwrap()
                .column_type
                .as_deref(),
            Some("INT64")
        );
        assert!(partitioning_from_expression("CONCAT(a, b)", &none).is_none());
        let rows = vec![
            ("d".to_string(), "DATE".to_string(), Some(true), Some(true)),
            (
                "x".to_string(),
                "INT64".to_string(),
                Some(false),
                Some(true),
            ),
        ];
        let (found, says) = snapshot_partitioning(&rows);
        assert!(says);
        assert_eq!(found.clone().unwrap().require_filter, Some(true));
        let config = Partitioning::new("other", Some("DATE"));
        assert!(
            combine(found.clone(), true, Some(config), None).is_none(),
            "they disagree"
        );
        let catalog = Partitioning {
            require_filter: Some(false),
            ..Partitioning::new("d", None)
        };
        let merged = combine(None, false, None, Some(catalog)).unwrap();
        assert_eq!(merged.require_filter, Some(false));
        let not_partitioned = vec![("d".to_string(), "DATE".to_string(), Some(false), None)];
        assert_eq!(snapshot_partitioning(&not_partitioned), (None, true));
        assert!(combine(None, true, Some(Partitioning::new("d", None)), None).is_none());
    }
}
