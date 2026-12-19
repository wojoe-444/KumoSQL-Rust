//! Per-table usage facts from [SQL or SQLX](observed_usage_sql), [typed reads](observed_usage_reads)
//! or [job history](observed_usage).
//!
//! Job records that carry query text are reduced to how each known table is read: joined as the
//! lookup side or the driving side, or not joined; on which columns; and which columns are grouped,
//! aggregated or selected. A fact is kept per table and per *reader*, never per job, so a scheduled
//! job that ran a hundred times counts once and an ad hoc query counts once per person.
//!
//! Only counts and column names leave this module: query text, job ids and reader identities are
//! hashed into anonymous keys held while a result is built.
//!
//! Records that cannot be examined still count, under a reason (`no_query_text`, `truncated`,
//! `parse_error`, `out_of_scope`, `view_definition`, `invalid_record`, `no_known_tables`), overall
//! and per table. Confidence per table is `low` on a small sample or when most readers could not be
//! examined, `medium` otherwise and `high` from [`HIGH_READERS`] examined readers with few unexamined.
//! Nothing here fails on bad input: a bad record is counted, not fatal.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_pipeline::{ObservedRead, Pipeline};
use kumosql_sql::ast::*;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::query_sources::{is_temporary, query_body, temporary_tables};
use crate::scopes::{evaluate_rule, Rule, ValueSource};
use crate::util::{fold, sha256_hex};

pub const MIN_READERS: usize = 3;
pub const HIGH_READERS: usize = 10;
const UNEXAMINED_LOW: f64 = 0.5;
const UNEXAMINED_HIGH: f64 = 0.2;
pub const JOINED_AS: &[&str] = &["lookup_side", "driving_side", "not_joined"];
pub const REASONS: &[&str] = &[
    "out_of_scope",
    "view_definition",
    "invalid_record",
    "no_query_text",
    "truncated",
    "parse_error",
    "no_known_tables",
];
const TEXT_KEYS: &[&str] = &["query", "query_text"];
const READER_KEYS: &[&str] = &[
    "reader",
    "user_email",
    "user",
    "principal",
    "service_account",
];
const TRUNCATED_KEYS: &[&str] = &["query_truncated", "truncated"];
const VIEW_STATEMENT_TYPES: &[&str] = &["CREATE_VIEW", "ALTER_VIEW", "DROP_VIEW"];

fn view_definition() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:CREATE\s+(?:OR\s+REPLACE\s+)?VIEW|ALTER\s+VIEW)\b").expect("regex")
    })
}

fn shard() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(_?\d{8}|_?\*)$").expect("regex"))
}

/// How one known table is read, counted by distinct readers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableUsage {
    pub table: String,
    pub confidence: String,
    pub reason: String,
    pub readers_examined: usize,
    pub readers_unexamined: usize,
    pub unexamined_reasons: BTreeMap<String, usize>,
    pub joined_as: BTreeMap<String, usize>,
    /// Column -> readers, most-read first.
    pub join_columns: Vec<(String, usize)>,
    pub columns_grouped: Vec<(String, usize)>,
    pub columns_aggregated: Vec<(String, usize)>,
    pub columns_selected: Vec<(String, usize)>,
}

fn ranked_json(items: &[(String, usize)]) -> Value {
    // a JSON object keeps insertion order nowhere: list the ranking as pairs and as a map
    Value::Object(items.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
}

impl TableUsage {
    pub fn to_json(&self) -> Value {
        json!({
            "table": self.table, "confidence": self.confidence, "reason": self.reason,
            "readers_examined": self.readers_examined, "readers_unexamined": self.readers_unexamined,
            "unexamined_reasons": self.unexamined_reasons, "joined_as": self.joined_as,
            "join_columns": ranked_json(&self.join_columns),
            "columns_grouped": ranked_json(&self.columns_grouped),
            "columns_aggregated": ranked_json(&self.columns_aggregated),
            "columns_selected": ranked_json(&self.columns_selected),
        })
    }
}

/// Usage of every known table job history reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageResult {
    pub tables: BTreeMap<String, TableUsage>,
    pub records_total: usize,
    pub records_examined: usize,
    pub records_unexamined: BTreeMap<String, usize>,
    pub readers_examined: usize,
    pub readers_unexamined: usize,
    pub temporary_references_ignored: usize,
    pub sharded_references_folded: usize,
}

impl UsageResult {
    pub fn to_json(&self) -> Value {
        json!({
            "tables": self.tables.iter().map(|(k, v)| (k.clone(), v.to_json())).collect::<Map<_, _>>(),
            "records_total": self.records_total, "records_examined": self.records_examined,
            "records_unexamined": self.records_unexamined, "readers_examined": self.readers_examined,
            "readers_unexamined": self.readers_unexamined,
            "temporary_references_ignored": self.temporary_references_ignored,
            "sharded_references_folded": self.sharded_references_folded,
        })
    }
}

#[derive(Debug, Default, Clone)]
struct Outcome {
    joined: BTreeMap<String, BTreeSet<String>>,
    join_cols: BTreeMap<String, BTreeSet<String>>,
    grouped: BTreeMap<String, BTreeSet<String>>,
    aggregated: BTreeMap<String, BTreeSet<String>>,
    selected: BTreeMap<String, BTreeSet<String>>,
    /// Every column mentioned anywhere in a select (projection, joins, filters, grouping).
    read: BTreeMap<String, BTreeSet<String>>,
    temporary: usize,
    folded: usize,
}

#[derive(Debug, Default)]
struct Reader {
    examined: bool,
    failed: BTreeMap<String, usize>,
    referenced: BTreeSet<String>,
    facts: Outcome,
}

impl Reader {
    fn merge(&mut self, outcome: Outcome) {
        for (target, source) in [
            (&mut self.facts.joined, outcome.joined),
            (&mut self.facts.join_cols, outcome.join_cols),
            (&mut self.facts.grouped, outcome.grouped),
            (&mut self.facts.aggregated, outcome.aggregated),
            (&mut self.facts.selected, outcome.selected),
            (&mut self.facts.read, outcome.read),
        ] {
            for (table, values) in source {
                target.entry(table).or_default().extend(values);
            }
        }
    }
}

/// One input to [`observed_usage_reads`]. Only the available fields need to be set.
/// Reader identity falls back to destination, then normalized query, then job or row.
#[derive(Clone, Default)]
pub struct UsageRecord {
    pub job_id: String,
    pub destination: Option<String>,
    pub referenced_tables: Vec<String>,
    pub query: Option<String>,
    pub truncated: bool,
    pub reader: Option<String>,
    pub statement_type: Option<String>,
}

impl From<&str> for UsageRecord {
    fn from(sql: &str) -> Self {
        Self {
            query: Some(sql.to_owned()),
            ..Self::default()
        }
    }
}

impl From<&ObservedRead> for UsageRecord {
    fn from(read: &ObservedRead) -> Self {
        let attributes = &read.attributes;
        let text = TEXT_KEYS
            .iter()
            .find_map(|k| {
                attributes
                    .get(*k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_string);
        let truncated = TRUNCATED_KEYS
            .iter()
            .any(|k| attributes.get(*k).is_some_and(crate::util::truthy));
        let reader = READER_KEYS
            .iter()
            .find_map(|k| crate::util::present(attributes.get(*k)).map(crate::util::py_str));
        Self {
            job_id: read.job_id.clone(),
            destination: read.destination.clone(),
            referenced_tables: read.referenced_tables.clone(),
            query: text,
            truncated,
            reader,
            statement_type: attributes
                .get("statement_type")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }
}

fn defines_view(fields: &UsageRecord) -> bool {
    if fields
        .statement_type
        .as_deref()
        .is_some_and(|s| VIEW_STATEMENT_TYPES.contains(&s.to_uppercase().as_str()))
    {
        return true;
    }
    let Some(text) = &fields.query else {
        return false;
    };
    if !view_definition().is_match(text) {
        return false;
    }
    !text.trim().trim_end_matches(';').contains(';')
}

fn hash_parts(parts: &[&str]) -> String {
    sha256_hex(&parts.join("\0"))
}

fn reader_key(fields: &UsageRecord, index: usize) -> String {
    if let Some(reader) = &fields.reader {
        return hash_parts(&["reader", &fold(reader)]);
    }
    if let Some(destination) = fields.destination.as_deref().filter(|d| !d.is_empty()) {
        return hash_parts(&["destination", destination]);
    }
    if let Some(text) = &fields.query {
        return hash_parts(&[
            "text",
            &text.split_whitespace().collect::<Vec<_>>().join(" "),
        ]);
    }
    let row = format!("row:{index}");
    hash_parts(&[
        "job",
        if fields.job_id.is_empty() {
            &row
        } else {
            &fields.job_id
        },
    ])
}

/// Usage facts for every known table job history reads. Records are job-history rows (JSON
/// objects); `scope` (an expanded rule) keeps only the rows it matches.
pub fn observed_usage(
    pipeline: &Pipeline,
    records: &[Value],
    scope: Option<(&Rule, &dyn ValueSource)>,
) -> UsageResult {
    let rows = records.iter().map(|raw| {
        let read = ObservedRead::from_json(raw).map_err(|_| "invalid_record")?;
        if let Some((rule, values)) = scope {
            let attributes = read.attributes.clone().into_iter().collect();
            if !evaluate_rule(rule, &attributes, values).unwrap_or(false) {
                return Err("out_of_scope");
            }
        }
        Ok(UsageRecord::from(&read))
    });
    analyse(Some(pipeline), rows)
}

/// Analyse [`UsageRecord`] values, borrowed [`ObservedRead`]s or SQL/SQLX strings without a catalog.
/// Table names are taken as written, with no suffix matching or shard folding.
/// A read without text still contributes an unexamined reader to its reported tables.
pub fn observed_usage_reads(
    records: impl IntoIterator<Item = impl Into<UsageRecord>>,
) -> UsageResult {
    analyse(None, records.into_iter().map(|row| Ok(row.into())))
}

/// Analyse one SQL script or the full-refresh query body of a SQLX snippet as one reader.
/// No project, job metadata or table declarations are needed.
///
/// ```
/// use kumosql_refactor::observed_usage::observed_usage_sql;
/// let usage = observed_usage_sql("SELECT SUM(amount) FROM orders");
/// assert_eq!(usage.tables["orders"].columns_aggregated, [("amount".into(), 1)]);
/// ```
pub fn observed_usage_sql(sql: &str) -> UsageResult {
    observed_usage_reads([sql])
}

fn analyse(
    pipeline: Option<&Pipeline>,
    rows: impl Iterator<Item = Result<UsageRecord, &'static str>>,
) -> UsageResult {
    let mut records_total = 0;
    let mut readers: BTreeMap<String, Reader> = BTreeMap::new();
    let mut totals: BTreeMap<String, usize> = BTreeMap::new();
    let mut examined_records = 0;
    let mut temporary = 0;
    let mut folded = 0;
    for (index, row) in rows.enumerate() {
        records_total += 1;
        let fields = match row {
            Ok(fields) => fields,
            Err(reason) => {
                *totals.entry(reason.into()).or_default() += 1;
                continue;
            }
        };
        if defines_view(&fields) {
            *totals.entry("view_definition".into()).or_default() += 1;
            continue;
        }
        let key = reader_key(&fields, index);
        let refs: BTreeSet<String> = fields
            .referenced_tables
            .iter()
            .filter_map(|r| match pipeline {
                Some(p) => p.resolve(r),
                None => (!r.trim().is_empty()).then(|| r.clone()),
            })
            .collect();
        let reader = readers.entry(key).or_default();
        match examine(pipeline, &fields) {
            Err(reason) => {
                *totals.entry(reason.into()).or_default() += 1;
                *reader.failed.entry(reason.into()).or_default() += 1;
                reader.referenced.extend(refs);
            }
            Ok(outcome) => {
                examined_records += 1;
                temporary += outcome.temporary;
                folded += outcome.folded;
                reader.examined = true;
                reader.merge(outcome);
                reader.referenced.extend(refs);
            }
        }
    }
    let tables = summarise(&readers);
    let examined_readers = readers.values().filter(|r| r.examined).count();
    UsageResult {
        tables,
        records_total,
        records_examined: examined_records,
        records_unexamined: REASONS
            .iter()
            .filter_map(|r| totals.get(*r).map(|n| (r.to_string(), *n)))
            .filter(|(_, n)| *n > 0)
            .collect(),
        readers_examined: examined_readers,
        readers_unexamined: readers.len() - examined_readers,
        temporary_references_ignored: temporary,
        sharded_references_folded: folded,
    }
}

/// [`observed_usage`] as JSON.
pub fn observed_usage_report(pipeline: &Pipeline, records: &[Value]) -> Value {
    observed_usage(pipeline, records, None).to_json()
}

fn parse_text(text: &str) -> Vec<Statement> {
    if let Ok(statements) = kumosql_sql::parse_statements(text) {
        return statements;
    }
    // one statement that does not parse costs only itself
    kumosql_sql::split_script(text)
        .into_iter()
        .filter_map(|s| kumosql_sql::parse_statements(&s.text).ok())
        .flatten()
        .collect()
}

struct CteCollector(BTreeSet<String>);

impl Visitor for CteCollector {
    fn visit_query(&mut self, query: &Query) {
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                self.0.insert(cte.name.value.to_lowercase());
            }
        }
    }
}

fn examine(pipeline: Option<&Pipeline>, fields: &UsageRecord) -> Result<Outcome, &'static str> {
    let Some(text) = fields.query.as_deref().filter(|t| !t.trim().is_empty()) else {
        return Err("no_query_text");
    };
    if fields.truncated {
        return Err("truncated");
    }
    let statements = match pipeline {
        Some(_) => parse_text(text),
        None => parse_text(&query_body(text)?),
    };
    if statements.is_empty() {
        return Err("parse_error");
    }
    let temp_names = temporary_tables(&statements);
    let mut outcome = Outcome::default();
    for statement in &statements {
        let mut ctes = CteCollector(BTreeSet::new());
        walk_statement(statement, &mut ctes);
        statement.walk_selects(|select| {
            scan_select(pipeline, select, &mut outcome, &temp_names, &ctes.0)
        });
    }
    if outcome.joined.is_empty() {
        return Err("no_known_tables");
    }
    Ok(outcome)
}

/// Every column of every table one SQL text reads, by table as written, with `*` for a star.
/// Columns come from projections, join conditions, filters, grouping and `HAVING`/`QUALIFY`; a
/// column used only in `ORDER BY`, or in a subquery through an outer alias, is not found, so a
/// caller that needs every column treats the result as a lower bound. `Err` says why the text
/// could not be read (`no_query_text`, `parse_error`, `no_known_tables`). Nothing of the text is
/// kept.
pub fn columns_read_sql(sql: &str) -> Result<BTreeMap<String, BTreeSet<String>>, &'static str> {
    if sql.trim().is_empty() {
        return Err("no_query_text");
    }
    let statements = parse_text(sql);
    if statements.is_empty() {
        return Err("parse_error");
    }
    let temp_names = temporary_tables(&statements);
    let mut outcome = Outcome::default();
    for statement in &statements {
        let mut ctes = CteCollector(BTreeSet::new());
        walk_statement(statement, &mut ctes);
        statement
            .walk_selects(|select| scan_select(None, select, &mut outcome, &temp_names, &ctes.0));
    }
    if outcome.joined.is_empty() {
        return Err("no_known_tables");
    }
    Ok(outcome.read)
}

fn own_factors(select: &Select) -> Vec<(&TableFactor, Option<JoinKind>, bool)> {
    // (factor, join kind, is the FROM's first table)
    let mut out = Vec::new();
    for (i, twj) in select.from.iter().enumerate() {
        out.push((
            &twj.relation,
            if i == 0 { None } else { Some(JoinKind::Cross) },
            i == 0,
        ));
        for join in &twj.joins {
            out.push((&join.relation, Some(join.kind), false));
        }
    }
    out
}

fn resolve_table(pipeline: &Pipeline, name: &TableName) -> (Option<String>, bool) {
    if let Some(key) = pipeline.resolve(&name.dotted()) {
        return (Some(key), false);
    }
    let base = shard().replace(&name.name, "").to_string();
    if !base.is_empty() && base != name.name {
        let folded = TableName {
            name: base,
            ..name.clone()
        };
        return (pipeline.resolve(&folded.dotted()), true);
    }
    (None, false)
}

/// Columns of one expression with whether they sit under an aggregate (subqueries not entered).
fn walk_columns(e: &Expr, in_agg: bool, f: &mut dyn FnMut(&[String], bool)) {
    match e {
        Expr::Identifier(i) => f(std::slice::from_ref(&i.value), in_agg),
        Expr::CompoundIdentifier(parts) => {
            let names: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
            f(&names, in_agg)
        }
        Expr::Function(func) => {
            let agg = in_agg || kumosql_prover::volatile::is_aggregate_name(&func.upper_name());
            for child in kumosql_prover::util::children(e) {
                walk_columns(child, agg, f);
            }
            let _ = func;
        }
        other => {
            for child in kumosql_prover::util::children(other) {
                walk_columns(child, in_agg, f);
            }
        }
    }
}

fn scan_select(
    pipeline: Option<&Pipeline>,
    select: &Select,
    outcome: &mut Outcome,
    temp_names: &BTreeSet<String>,
    ctes: &BTreeSet<String>,
) {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut from_alias: Option<String> = None;
    let mut joined_aliases: Vec<(String, Option<JoinKind>)> = Vec::new();
    for (factor, kind, first) in own_factors(select) {
        let TableFactor::Table { name, alias, .. } = factor else {
            continue;
        };
        let table = name.table_name();
        if table.project.is_none()
            && table.dataset.is_none()
            && ctes.contains(&table.name.to_lowercase())
        {
            continue;
        }
        if is_temporary(&table, temp_names) {
            outcome.temporary += 1;
            continue;
        }
        let (key, sharded) = match pipeline {
            Some(p) => resolve_table(p, &table),
            None => (Some(table.dotted()), false),
        };
        let Some(key) = key else {
            continue;
        };
        if sharded {
            outcome.folded += 1;
        }
        let alias = alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| table.name.clone())
            .to_lowercase();
        aliases.insert(alias.clone(), key);
        if first {
            from_alias = Some(alias.clone());
        } else {
            joined_aliases.push((alias, kind));
        }
    }
    if aliases.is_empty() {
        return;
    }
    let lone = (aliases.len() == 1)
        .then(|| aliases.values().next().cloned())
        .flatten();
    let owner = |parts: &[String]| -> Option<(String, String)> {
        if parts.len() >= 2 {
            if let Some(key) = aliases.get(&parts[0].to_lowercase()) {
                return Some((key.clone(), parts[1].to_lowercase()));
            }
        }
        lone.clone().map(|k| (k, parts[0].to_lowercase()))
    };
    let mut sides: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (alias, kind) in &joined_aliases {
        let Some(joined) = aliases.get(alias) else {
            continue;
        };
        let from_key = from_alias.as_ref().and_then(|f| aliases.get(f));
        if let (Some(JoinKind::Right), Some(from_key)) = (kind, from_key) {
            sides
                .entry(joined.clone())
                .or_default()
                .insert("driving_side".into());
            sides
                .entry(from_key.clone())
                .or_default()
                .insert("lookup_side".into());
        } else {
            sides
                .entry(joined.clone())
                .or_default()
                .insert("lookup_side".into());
            if let Some(from_key) = from_key {
                sides
                    .entry(from_key.clone())
                    .or_default()
                    .insert("driving_side".into());
            }
        }
    }
    for key in aliases.values() {
        let entry = outcome.joined.entry(key.clone()).or_default();
        match sides.get(key) {
            Some(s) if !s.is_empty() => entry.extend(s.iter().cloned()),
            _ => {
                entry.insert("not_joined".into());
            }
        }
    }
    // join columns
    for twj in &select.from {
        for join in &twj.joins {
            match &join.constraint {
                JoinConstraint::On(on) => walk_columns(on, false, &mut |parts, _| {
                    if let Some((key, column)) = owner(parts) {
                        outcome
                            .read
                            .entry(key.clone())
                            .or_default()
                            .insert(column.clone());
                        outcome.join_cols.entry(key).or_default().insert(column);
                    }
                }),
                JoinConstraint::Using(names) => {
                    let joined = match &join.relation {
                        TableFactor::Table { name, alias, .. } => Some(
                            alias
                                .as_ref()
                                .map(|a| a.value.clone())
                                .unwrap_or_else(|| name.base_name())
                                .to_lowercase(),
                        ),
                        _ => None,
                    };
                    for using in names {
                        let column = using.value.to_lowercase();
                        for alias in joined.iter().chain(from_alias.iter()) {
                            if let Some(key) = aliases.get(alias) {
                                outcome
                                    .read
                                    .entry(key.clone())
                                    .or_default()
                                    .insert(column.clone());
                                outcome
                                    .join_cols
                                    .entry(key.clone())
                                    .or_default()
                                    .insert(column.clone());
                            }
                        }
                    }
                }
                JoinConstraint::None => {}
            }
        }
    }
    // projections
    for item in &select.projection {
        match item {
            SelectItem::Wildcard(_) => {
                for key in aliases.values() {
                    outcome
                        .read
                        .entry(key.clone())
                        .or_default()
                        .insert("*".into());
                    outcome
                        .selected
                        .entry(key.clone())
                        .or_default()
                        .insert("*".into());
                }
            }
            SelectItem::QualifiedWildcard { qualifier, .. } => {
                let target = kumosql_analysis::sqlutil::column_parts(qualifier)
                    .and_then(|p| aliases.get(&p[0].to_lowercase()).cloned());
                let targets: Vec<String> = match target {
                    Some(k) => vec![k],
                    None => aliases.values().cloned().collect(),
                };
                for key in targets {
                    outcome
                        .read
                        .entry(key.clone())
                        .or_default()
                        .insert("*".into());
                    outcome.selected.entry(key).or_default().insert("*".into());
                }
            }
            SelectItem::Expr { expr, .. } => walk_columns(expr, false, &mut |parts, agg| {
                if let Some((key, column)) = owner(parts) {
                    outcome
                        .read
                        .entry(key.clone())
                        .or_default()
                        .insert(column.clone());
                    let target = if agg {
                        &mut outcome.aggregated
                    } else {
                        &mut outcome.selected
                    };
                    target.entry(key).or_default().insert(column);
                }
            }),
        }
    }
    for clause in [&select.where_clause, &select.having, &select.qualify]
        .into_iter()
        .flatten()
    {
        walk_columns(clause, false, &mut |parts, agg| {
            if let Some((key, column)) = owner(parts) {
                outcome
                    .read
                    .entry(key.clone())
                    .or_default()
                    .insert(column.clone());
                if agg {
                    outcome.aggregated.entry(key).or_default().insert(column);
                }
            }
        });
    }
    // grouping
    let projection_exprs: Vec<Option<&Expr>> = select
        .projection
        .iter()
        .map(|i| match i {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        })
        .collect();
    let by_alias: BTreeMap<String, &Expr> = select
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr {
                expr,
                alias: Some(a),
            } => Some((a.value.to_lowercase(), expr)),
            _ => None,
        })
        .collect();
    let mut grouped_exprs: Vec<&Expr> = Vec::new();
    match &select.group_by {
        Some(GroupBy::All) => grouped_exprs.extend(
            projection_exprs
                .iter()
                .flatten()
                .copied()
                .filter(|e| !kumosql_analysis::sqlutil::has_aggregate(e)),
        ),
        Some(GroupBy::Items(items)) => {
            fn flatten<'a>(item: &'a GroupByItem, out: &mut Vec<&'a Expr>) {
                match item {
                    GroupByItem::Expr(e) => out.push(e),
                    GroupByItem::Rollup(es) | GroupByItem::Cube(es) => out.extend(es.iter()),
                    GroupByItem::GroupingSets(items) => {
                        for i in items {
                            flatten(i, out);
                        }
                    }
                    GroupByItem::Empty => {}
                }
            }
            let mut raw = Vec::new();
            for item in items {
                flatten(item, &mut raw);
            }
            for e in raw {
                match e {
                    Expr::Literal(Literal::Int(n)) => {
                        if let Some(Some(target)) = n
                            .parse::<usize>()
                            .ok()
                            .and_then(|p| p.checked_sub(1))
                            .and_then(|p| projection_exprs.get(p))
                        {
                            grouped_exprs.push(target);
                        }
                    }
                    Expr::Identifier(i) if by_alias.contains_key(&i.value.to_lowercase()) => {
                        grouped_exprs.push(by_alias[&i.value.to_lowercase()]);
                    }
                    other => grouped_exprs.push(other),
                }
            }
        }
        None => {}
    }
    for e in grouped_exprs {
        walk_columns(e, false, &mut |parts, _| {
            if let Some((key, column)) = owner(parts) {
                outcome
                    .read
                    .entry(key.clone())
                    .or_default()
                    .insert(column.clone());
                outcome.grouped.entry(key).or_default().insert(column);
            }
        });
    }
}

fn ranked(counter: BTreeMap<String, usize>) -> Vec<(String, usize)> {
    let mut items: Vec<(String, usize)> = counter.into_iter().collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    items
}

fn confidence(examined: usize, unexamined: usize) -> (String, String) {
    let total = (examined + unexamined) as f64;
    if examined == 0 {
        return ("low".into(), "no reader could be examined".into());
    }
    if examined < MIN_READERS {
        return (
            "low".into(),
            format!("small sample: {examined} reader(s) examined"),
        );
    }
    if unexamined as f64 / total > UNEXAMINED_LOW {
        return (
            "low".into(),
            format!(
                "most readers ({unexamined} of {}) could not be examined",
                examined + unexamined
            ),
        );
    }
    if examined >= HIGH_READERS && unexamined as f64 / total <= UNEXAMINED_HIGH {
        return ("high".into(), format!("{examined} readers examined"));
    }
    (
        "medium".into(),
        format!("{examined} readers examined, {unexamined} could not be"),
    )
}

fn summarise(readers: &BTreeMap<String, Reader>) -> BTreeMap<String, TableUsage> {
    let mut tables: BTreeSet<String> = BTreeSet::new();
    for reader in readers.values() {
        tables.extend(reader.facts.joined.keys().cloned());
        tables.extend(reader.referenced.iter().cloned());
    }
    let mut out = BTreeMap::new();
    for table in tables {
        let mut examined = 0;
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        let mut joined: BTreeMap<String, usize> =
            JOINED_AS.iter().map(|j| (j.to_string(), 0)).collect();
        let mut counters: [BTreeMap<String, usize>; 4] = Default::default();
        for reader in readers.values() {
            if let Some(sides) = reader.facts.joined.get(&table) {
                examined += 1;
                for side in sides {
                    *joined.entry(side.clone()).or_default() += 1;
                }
                for (counter, facts) in counters.iter_mut().zip([
                    &reader.facts.join_cols,
                    &reader.facts.grouped,
                    &reader.facts.aggregated,
                    &reader.facts.selected,
                ]) {
                    for column in facts.get(&table).into_iter().flatten() {
                        *counter.entry(column.clone()).or_default() += 1;
                    }
                }
            } else if reader.referenced.contains(&table) && !reader.examined {
                let reason = reader
                    .failed
                    .keys()
                    .max_by(|a, b| {
                        let ia = REASONS.iter().position(|r| r == a).unwrap_or(0);
                        let ib = REASONS.iter().position(|r| r == b).unwrap_or(0);
                        ib.cmp(&ia).then(a.cmp(b))
                    })
                    .cloned()
                    .unwrap_or_else(|| "no_known_tables".into());
                *reasons.entry(reason).or_default() += 1;
            } else if reader.referenced.contains(&table) {
                *reasons.entry("no_known_tables".into()).or_default() += 1;
            }
        }
        let unexamined: usize = reasons.values().sum();
        let (confidence, why) = confidence(examined, unexamined);
        let [join_cols, grouped, aggregated, selected] = counters;
        out.insert(
            table.clone(),
            TableUsage {
                table,
                confidence,
                reason: why,
                readers_examined: examined,
                readers_unexamined: unexamined,
                unexamined_reasons: reasons,
                joined_as: joined,
                join_columns: ranked(join_cols),
                columns_grouped: ranked(grouped),
                columns_aggregated: ranked(aggregated),
                columns_selected: ranked(selected),
            },
        );
    }
    out
}
