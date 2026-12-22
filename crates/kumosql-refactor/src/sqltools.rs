//! SQL helpers the refactor modules share: one-query parsing, physical table reads, replacing
//! table references (inline a model as a derived table, redirect a read to another table) with
//! name-capture checks, and run-to-run nondeterminism.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_prover::volatile::Nondeterminism;
use kumosql_rewrite::value_variation;
use kumosql_sql::ast::*;
use regex::Regex;

/// Give inline models stable patch paths and load their original text through the SQLX reader.
/// Refuse ambiguous inputs before a proposal can silently omit or replace a definition.
pub(crate) fn named_sqlx(
    models: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
) -> Result<(BTreeMap<String, String>, kumosql_pipeline::Pipeline), String> {
    let mut files = BTreeMap::new();
    let mut names = BTreeSet::new();
    for (name, text) in models {
        let name = name.as_ref();
        if name.trim().is_empty()
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            return Err("expected a non-empty model name without path separators".into());
        }
        if !names.insert(name.to_lowercase()) {
            return Err("duplicate inline model name".into());
        }
        files.insert(format!("definitions/{name}.sqlx"), text.into());
    }
    let pipeline = kumosql_pipeline::load_from_files(&files, None).map_err(|e| e.to_string())?;
    let targets: BTreeSet<_> = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .map(|key| key.to_lowercase())
        .collect();
    if targets.len() != files.len() {
        return Err(
            "each inline SQLX definition must load as a distinct model or declaration".into(),
        );
    }
    Ok((files, pipeline))
}

/// Exactly one statement, or why not.
pub fn parse_single(sql: &str) -> Result<Statement, String> {
    let mut statements = kumosql_sql::parse_statements(sql).map_err(|e| e.to_string())?;
    if statements.len() != 1 {
        return Err("expected one statement".into());
    }
    Ok(statements.remove(0))
}

/// The one query `sql` consists of, or `None` for a script, another statement or bad SQL.
pub fn single_query(sql: &str) -> Option<Query> {
    match parse_single(sql) {
        Ok(Statement::Query(q)) => Some(*q),
        _ => None,
    }
}

/// [`single_query`] with the reason it failed.
pub fn query_or_error(sql: &str) -> Result<Query, String> {
    match parse_single(sql)? {
        Statement::Query(q) => Ok(*q),
        _ => Err("not a single SELECT".into()),
    }
}

/// Print a query as GoogleSQL.
pub fn print(query: &Query) -> String {
    kumosql_sql::query_to_sql(query)
}

/// Every WITH table name anywhere in the query (lower case).
pub fn cte_names(query: &Query) -> BTreeSet<String> {
    query.cte_names().into_iter().collect()
}

/// The model `key` and every model of `state` it reads, directly or not, each with its SQL.
pub(crate) fn read_closure(
    state: &BTreeMap<String, String>,
    key: &str,
    reads: impl Fn(&str) -> BTreeSet<String>,
) -> Vec<(String, String)> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut todo = vec![key.to_string()];
    while let Some(model) = todo.pop() {
        if seen.contains_key(&model) {
            continue;
        }
        let Some(sql) = state.get(&model) else {
            continue;
        };
        seen.insert(model.clone(), sql.clone());
        todo.extend(reads(sql));
    }
    seen.into_iter().collect()
}

/// Whether two WITH tables anywhere in the query share a name.
pub fn repeated_cte_names(query: &Query) -> bool {
    let mut seen = BTreeSet::new();
    !query.cte_names().into_iter().all(|name| seen.insert(name))
}

/// Whether the query has a recursive WITH anywhere.
pub fn has_recursive_with(query: &Query) -> bool {
    struct Found(bool);
    impl Visitor for Found {
        fn visit_query(&mut self, query: &Query) {
            if query.with.as_ref().is_some_and(|w| w.recursive) {
                self.0 = true;
            }
        }
    }
    let mut found = Found(false);
    walk_query(query, &mut found);
    found.0
}

/// The physical tables a query reads (WITH tables in scope excluded), as dotted names.
pub fn physical_reads(query: &Query) -> Vec<String> {
    query
        .referenced_tables()
        .iter()
        .map(TableName::dotted)
        .collect()
}

/// An object name for a dotted key (`p.d.t`), one identifier per part.
pub fn object_name(key: &str) -> ObjectName {
    ObjectName(key.split('.').map(Ident::new).collect())
}

/// A table factor reading `key` under `alias`.
pub fn table_for(key: &str, alias: &str) -> TableFactor {
    TableFactor::table(object_name(key), Some(Ident::new(alias)))
}

/// The alias a read of `key` is known by: its own alias, else the table's last name part.
pub fn alias_of(factor_alias: Option<&Ident>, key: &str) -> String {
    factor_alias
        .map(|a| a.value.clone())
        .unwrap_or_else(|| key.rsplit('.').next().unwrap_or(key).to_string())
}

/// Why a table replacement was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceError {
    /// The SQL could not be read as one query.
    Parse(String),
    /// A WITH table of the reader has the name of a table the replacement reads.
    Captured(String),
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplaceError::Parse(m) => write!(f, "{m}"),
            ReplaceError::Captured(name) => write!(
                f,
                "a WITH table of the reader has the name of {name}, which the replacement reads"
            ),
        }
    }
}

/// `sql` with every physical table read that `resolve` maps to a key replaced by what `swap`
/// returns (`None` keeps the read). Only single queries are rewritten.
pub fn replace_tables(
    sql: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
    swap: &mut dyn FnMut(
        &ObjectName,
        Option<&Ident>,
        &str,
    ) -> Result<Option<TableFactor>, ReplaceError>,
) -> Result<String, ReplaceError> {
    let mut query = query_or_error(sql).map_err(ReplaceError::Parse)?;
    replace_in_query(&mut query, resolve, swap)?;
    Ok(print(&query))
}

/// [`replace_tables`] on a parsed query, in place. Returns how many reads were replaced.
pub fn replace_in_query(
    query: &mut Query,
    resolve: &dyn Fn(&str) -> Option<String>,
    swap: &mut dyn FnMut(
        &ObjectName,
        Option<&Ident>,
        &str,
    ) -> Result<Option<TableFactor>, ReplaceError>,
) -> Result<usize, ReplaceError> {
    let mut error: Option<ReplaceError> = None;
    let mut count = 0;
    query.visit_tables_mut(&mut |factor, bound| {
        if bound || error.is_some() {
            return;
        }
        let TableFactor::Table {
            name,
            alias,
            system_time,
            sample,
        } = factor
        else {
            return;
        };
        let Some(key) = resolve(&name.dotted()) else {
            return;
        };
        match swap(name, alias.as_ref(), &key) {
            Ok(Some(new)) => {
                if system_time.is_some() || sample.is_some() {
                    error = Some(ReplaceError::Parse(format!(
                        "the read of {key} uses FOR SYSTEM_TIME or TABLESAMPLE"
                    )));
                    return;
                }
                *factor = new;
                count += 1;
            }
            Ok(None) => {}
            Err(e) => error = Some(e),
        }
    });
    match error {
        Some(e) => Err(e),
        None => Ok(count),
    }
}

/// One-part table names a query reads (lower case): the names a WITH table could capture.
pub fn bare_reads(query: &Query) -> BTreeSet<String> {
    query
        .referenced_tables()
        .iter()
        .filter(|t| t.project.is_none() && t.dataset.is_none())
        .map(|t| t.name.to_lowercase())
        .collect()
}

/// A model's query, one of its readers, and the reader's WITH tables named like a table the model
/// reads: they would capture that read if the model's query moved into the reader.
fn body_and_reader(
    body_sql: &str,
    reader_sql: &str,
) -> Result<(Query, Query, Vec<String>), ReplaceError> {
    let body = query_or_error(body_sql).map_err(ReplaceError::Parse)?;
    let reader = query_or_error(reader_sql).map_err(ReplaceError::Parse)?;
    let captured = cte_names(&reader)
        .intersection(&bare_reads(&body))
        .cloned()
        .collect();
    Ok((body, reader, captured))
}

/// `reader_sql` with every read of `target` replaced by `body_sql` as a derived table named like
/// the read. Refused when a WITH table of the reader has the name of a table the body reads.
pub fn inline_into(
    reader_sql: &str,
    target: &str,
    body_sql: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Result<String, ReplaceError> {
    let (body, mut reader, captured) = body_and_reader(body_sql, reader_sql)?;
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        if key != target {
            return Ok(None);
        }
        if let Some(name) = captured.first() {
            return Err(ReplaceError::Captured(name.clone()));
        }
        Ok(Some(TableFactor::Derived {
            subquery: Box::new(body.clone()),
            alias: Some(Ident::new(alias_of(alias, key))),
            sample: None,
        }))
    };
    replace_in_query(&mut reader, resolve, &mut swap)?;
    Ok(print(&reader))
}

/// Every identifier-like word of `text`, folded for comparison.
fn words_of(text: &str) -> BTreeSet<String> {
    static WORD: OnceLock<Regex> = OnceLock::new();
    WORD.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("regex"))
        .find_iter(text)
        .map(|m| kumosql_core::names::fold(m.as_str()))
        .collect()
}

/// A WITH table name built from `hint` that no word of `avoid` spells, ignoring case.
fn free_cte_name(hint: &str, avoid: &BTreeSet<String>) -> String {
    let mut base: String = hint
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if base.is_empty() || base.starts_with(|c: char| c.is_ascii_digit()) {
        base = format!("t_{base}");
    }
    let mut name = base.clone();
    let mut n = 1;
    while avoid.contains(&kumosql_core::names::fold(&name)) {
        n += 1;
        name = format!("{base}_{n}");
    }
    name
}

/// [`inline_into`] that gives a reader reading `target` more than once one shared
/// `WITH <name> AS (<body>)` table instead of a copy of the body at every read. The new table is
/// put first in the reader's own WITH clause (the body reads only tables, never a WITH table of
/// the reader, so that order keeps every definition before its use), under a name no word of the
/// reader or the body spells in any case. A reader that reads `target` once, or that has a
/// recursive WITH, gets the derived table [`inline_into`] gives.
pub fn inline_shared(
    reader_sql: &str,
    target: &str,
    body_sql: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Result<String, ReplaceError> {
    let (body, mut reader, captured) = body_and_reader(body_sql, reader_sql)?;
    // a first pass with a stand-in name: how many reads there are, and what else the reader says
    let stand_in = "kumosql_shared_read";
    let mut probe = reader.clone();
    let mut reads = 0usize;
    let mut count = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        if key != target {
            return Ok(None);
        }
        if let Some(name) = captured.first() {
            return Err(ReplaceError::Captured(name.clone()));
        }
        reads += 1;
        // an unaliased read is known by the table's own name, which the shared table takes over
        Ok(Some(match alias {
            Some(alias) => table_for(stand_in, &alias.value),
            None => TableFactor::table(object_name(stand_in), None),
        }))
    };
    replace_in_query(&mut probe, resolve, &mut count)?;
    if reads < 2 || reader.with.as_ref().is_some_and(|w| w.recursive) {
        return inline_into(reader_sql, target, body_sql, resolve);
    }
    let mut avoid = words_of(&print(&probe));
    avoid.extend(words_of(&print(&body)));
    avoid.extend(captured.iter().map(|n| kumosql_core::names::fold(n)));
    avoid.remove(stand_in);
    let name = free_cte_name(target.rsplit('.').next().unwrap_or(target), &avoid);
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        if key != target {
            return Ok(None);
        }
        Ok(Some(match alias {
            Some(alias) => table_for(&name, &alias.value),
            None => {
                // read as `<name> AS <the table's last part>` unless the names agree
                let own = alias_of(None, key);
                if kumosql_core::names::same(&own, &name) {
                    TableFactor::table(object_name(&name), None)
                } else {
                    table_for(&name, &own)
                }
            }
        }))
    };
    replace_in_query(&mut reader, resolve, &mut swap)?;
    let cte = Cte {
        name: Ident::new(&name),
        query: Box::new(body),
    };
    match reader.with.as_mut() {
        Some(with) => with.ctes.insert(0, cte),
        None => {
            reader.with = Some(With {
                recursive: false,
                ctes: vec![cte],
            })
        }
    }
    Ok(print(&reader))
}

/// `reader_sql` with every read of `old` pointed at table `new` (same alias).
pub fn redirect(
    reader_sql: &str,
    old: &str,
    new: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Result<String, ReplaceError> {
    let mut reader = query_or_error(reader_sql).map_err(ReplaceError::Parse)?;
    let ctes = cte_names(&reader);
    let bare = !new.contains('.');
    let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
        if key != old {
            return Ok(None);
        }
        if bare && ctes.contains(&new.to_lowercase()) {
            return Err(ReplaceError::Captured(new.to_string()));
        }
        Ok(Some(table_for(new, &alias_of(alias, key))))
    };
    replace_in_query(&mut reader, resolve, &mut swap)?;
    Ok(print(&reader))
}

// ---------------------------------------------------------------------------------- nondeterminism

/// A value that changes from run to run whatever is assumed about ties, or `""`: a clock, RAND,
/// a UUID, a system variable, sampling, an approximate aggregate, a wildcard table or time travel.
pub fn run_dependent(query: &Query) -> String {
    run_dependent_scan(query, kumosql_prover::volatile::scan_query(query))
}

/// [`run_dependent`], except that stable-per-query calls (`CURRENT_DATE()`) do not count. A proof
/// over such a query states [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`] instead.
pub fn run_dependent_beyond_stable(query: &Query) -> String {
    let mut scan = kumosql_prover::volatile::scan_query(query);
    scan.stable.clear();
    run_dependent_scan(query, scan)
}

/// The stable-per-query functions a query calls, upper case, sorted and without repeats.
pub fn stable_calls(query: &Query) -> Vec<String> {
    call_names(&kumosql_prover::volatile::scan_query(query).stable)
}

fn run_dependent_scan(query: &Query, scan: Nondeterminism) -> String {
    let value = scan.per_row.first().or(scan.stable.first());
    (value.map(|site| format!("value nondeterminism: {site}")))
        .or_else(|| scan.hard_blocking().into_iter().next())
        .or_else(|| placement_dependent(query).map(str::to_string))
        .unwrap_or_default()
}

/// [`run_dependent`], and the rows that ties and `LIMIT` choose: every reason two evaluations over
/// the same tables can differ, taking user routines as deterministic as the prover does.
pub fn rows_vary(query: &Query) -> String {
    let scan = kumosql_prover::volatile::scan_query(query);
    variation(&scan, query).unwrap_or_default()
}

/// The one judgment every question above and below is derived from (user routines aside).
fn variation(scan: &Nondeterminism, query: &Query) -> Option<String> {
    let limited = || {
        scan.inner_limits > 0
            || query.limit.is_some()
            || query
                .pipes
                .iter()
                .any(|p| matches!(p, PipeOperator::Limit(_)))
    };
    value_variation(scan)
        .or_else(|| {
            limited().then(|| "LIMIT or OFFSET may select different rows on each run".into())
        })
        .or_else(|| placement_dependent(query).map(str::to_string))
}

/// [`rows_vary`], also doubting user routines; `""` when none.
pub fn nondeterministic(query: &Query) -> String {
    let scan = kumosql_prover::volatile::scan_query(query);
    variation(&scan, query)
        .or_else(|| scan.routines.first().map(|r| format!("calls routine {r}")))
        .unwrap_or_default()
}

/// How a query's rows can change between two evaluations over the same tables, judged on its
/// syntax tree (identifiers, string literals and comments that merely spell a function name do
/// not count).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunVolatility {
    /// The same rows on every evaluation over the same tables (calls of user-defined routines
    /// are taken as deterministic, as the prover does).
    Deterministic,
    /// One value per query run and nothing else that varies: `CURRENT_DATE()`,
    /// `CURRENT_TIMESTAMP()`, `SESSION_USER()` and the like (`Volatility::StablePerQuery`). Two
    /// evaluations agree when they run at the same time as the same user, which is the
    /// execution assumption [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`]. Holds the
    /// upper-cased function names, never SQL text.
    StablePerQuery(Vec<String>),
    /// Rows that can differ between evaluations whatever is assumed about execution: per-row
    /// volatile calls (`RAND()`, `GENERATE_UUID()`), sampling, system variables, approximate or
    /// order-dependent aggregates (`ANY_VALUE`, `ARRAY_AGG` without an `ORDER BY` that decides
    /// it), positional windows, `LIMIT`, wildcard tables and time travel. Holds a short reason
    /// that names functions but no other SQL, or `unreadable` for text that is not one query.
    Volatile(String),
}

impl RunVolatility {
    /// Whether the query stays out of edits: anything but [`RunVolatility::Deterministic`], or,
    /// when execution assumptions are admitted, anything but a deterministic or
    /// stable-per-query query.
    pub fn blocks(&self, admit_execution: bool) -> bool {
        match self {
            RunVolatility::Deterministic => false,
            RunVolatility::StablePerQuery(_) => !admit_execution,
            RunVolatility::Volatile(_) => true,
        }
    }
}

/// Reads whose rows depend on where or when the query runs rather than on its inputs: a
/// wildcard table (`dataset.events_*`, and the `_TABLE_SUFFIX` it exposes) or a
/// `FOR SYSTEM_TIME AS OF` read.
fn placement_dependent(query: &Query) -> Option<&'static str> {
    struct Reads(Option<&'static str>);
    impl Visitor for Reads {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table {
                name, system_time, ..
            } = factor
            {
                if name.dotted().contains('*') {
                    self.0
                        .get_or_insert("a wildcard table reads whichever tables match");
                }
                if system_time.is_some() {
                    self.0
                        .get_or_insert("FOR SYSTEM_TIME AS OF reads a snapshot that expires");
                }
            }
        }
        fn visit_expr(&mut self, expr: &Expr) {
            let suffix = match expr {
                Expr::Identifier(ident) => ident.value.eq_ignore_ascii_case("_TABLE_SUFFIX"),
                Expr::CompoundIdentifier(parts) => parts
                    .last()
                    .is_some_and(|p| p.value.eq_ignore_ascii_case("_TABLE_SUFFIX")),
                _ => false,
            };
            if suffix {
                self.0
                    .get_or_insert("_TABLE_SUFFIX depends on which tables match a wildcard");
            }
        }
    }
    let mut reads = Reads(None);
    walk_query(query, &mut reads);
    reads.0
}

/// The function names of scanned call sites, upper case, sorted and without repeats.
fn call_names(sites: &[String]) -> Vec<String> {
    let names = sites
        .iter()
        .filter_map(|s| s.split(['(', ' ', '\n']).next());
    let names: BTreeSet<String> = names.map(str::to_ascii_uppercase).collect();
    names.into_iter().collect()
}

/// The [`RunVolatility`] of one parsed query, from [`kumosql_prover::volatile::scan_query`]:
/// the same classification the prover's gate uses, so an ordered `ARRAY_AGG(x ORDER BY x)` or
/// `STRING_AGG(s, ',' ORDER BY s)` is deterministic exactly when the prover decides it
/// (`ORDER BY` holds the aggregated value, so ties hold equal values).
pub fn query_volatility(query: &Query) -> RunVolatility {
    let mut scan = kumosql_prover::volatile::scan_query(query);
    // reasons name functions, never SQL text
    for sites in [
        &mut scan.per_row,
        &mut scan.stable,
        &mut scan.approximate,
        &mut scan.order_dependent,
        &mut scan.positional_windows,
        &mut scan.row_frames,
    ] {
        *sites = call_names(sites);
    }
    let stable = std::mem::take(&mut scan.stable);
    match variation(&scan, query) {
        Some(reason) => RunVolatility::Volatile(reason),
        None if !stable.is_empty() => RunVolatility::StablePerQuery(stable),
        None => RunVolatility::Deterministic,
    }
}

/// Whether the only reason `query` can differ between runs is a window whose rows can tie (and,
/// with `admit_execution`, stable-per-query calls): what a same tie-breaking assumption covers.
pub(crate) fn only_window_ties(query: &Query, admit_execution: bool) -> bool {
    let scan = kumosql_prover::volatile::scan_query(query);
    (!scan.positional_windows.is_empty() || !scan.row_frames.is_empty())
        && scan.per_row.is_empty()
        && !scan.sampling
        && scan.system.is_empty()
        && scan.approximate.is_empty()
        && scan.order_dependent.is_empty()
        && (admit_execution || scan.stable.is_empty())
        && scan.inner_limits == 0
        && query.limit.is_none()
        && !query
            .pipes
            .iter()
            .any(|p| matches!(p, PipeOperator::Limit(_)))
        && placement_dependent(query).is_none()
}

/// The [`RunVolatility`] of a query's text. Text that is not exactly one query is
/// `Volatile("unreadable")`.
pub fn run_volatility(sql: &str) -> RunVolatility {
    match single_query(sql) {
        Some(q) => query_volatility(&q),
        None => RunVolatility::Volatile("unreadable".into()),
    }
}

/// Whether a query can return different rows when evaluated twice or in another place: random
/// and time functions, a representative or unordered aggregate, LIMIT, sampling, wildcard
/// suffixes or time travel. Unreadable text counts as volatile. The judgment reads the syntax
/// tree, so a column, alias, string or comment that only spells such a word does not count.
pub fn volatile(sql: &str) -> bool {
    run_volatility(sql).blocks(false)
}

/// [`volatile`], except that with `admit_execution` a query whose only variation is
/// stable-per-query calls ([`RunVolatility::StablePerQuery`]) is not volatile: it rests on the
/// execution assumption [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`] instead.
pub fn volatile_under(sql: &str, admit_execution: bool) -> bool {
    run_volatility(sql).blocks(admit_execution)
}

/// The output column names of a query when every one is named (no star).
pub fn select_names(sql: &str) -> Option<Vec<String>> {
    single_query(sql)?.output_names()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver(keys: &'static [&'static str]) -> impl Fn(&str) -> Option<String> {
        move |name: &str| {
            let lower = name.to_lowercase();
            keys.iter()
                .find(|k| **k == lower || k.ends_with(&format!(".{lower}")))
                .map(|k| k.to_string())
        }
    }

    #[test]
    fn inlines_and_redirects_reads() {
        let resolve = resolver(&["d.a", "d.b", "d.c"]);
        let sql = inline_into(
            "SELECT x FROM d.a JOIN d.b AS bb ON a.id = bb.id",
            "d.b",
            "SELECT id FROM d.c",
            &resolve,
        )
        .unwrap();
        let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            flat,
            "SELECT x FROM d.a JOIN ( SELECT id FROM d.c ) AS bb ON a.id = bb.id"
        );
        let sql = redirect("SELECT x FROM d.a", "d.a", "d.c", &resolve).unwrap();
        let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(flat, "SELECT x FROM d.c AS a");
    }

    fn flat(sql: &str) -> String {
        sql.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn several_reads_share_one_with_table_and_one_read_keeps_the_derived_table() {
        let resolve = resolver(&["d.a", "d.b", "d.c"]);
        let twice = inline_shared(
            "SELECT x.id, y.id FROM d.b AS x JOIN d.b AS y ON x.id = y.id JOIN d.a ON a.id = x.id",
            "d.b",
            "SELECT id FROM d.c GROUP BY id",
            &resolve,
        )
        .unwrap();
        assert_eq!(
            flat(&twice),
            "WITH b AS ( SELECT id FROM d.c GROUP BY id ) SELECT x.id, y.id FROM b AS x JOIN b AS y ON x.id = y.id JOIN d.a ON a.id = x.id"
        );
        let once = inline_shared(
            "SELECT x.id FROM d.b AS x",
            "d.b",
            "SELECT id FROM d.c GROUP BY id",
            &resolve,
        )
        .unwrap();
        assert_eq!(
            flat(&once),
            "SELECT x.id FROM ( SELECT id FROM d.c GROUP BY id ) AS x"
        );
    }

    #[test]
    fn the_shared_name_is_free_in_every_case_and_goes_first_in_an_existing_with() {
        let resolve = resolver(&["d.a", "d.b", "d.c"]);
        let sql = inline_shared(
            "WITH first AS (SELECT 1 AS id FROM d.b), B_2 AS (SELECT 2 AS id) SELECT x.id AS B, y.id FROM d.b AS x JOIN first AS y ON x.id = y.id JOIN d.b AS z ON z.id = x.id",
            "d.b",
            "SELECT id FROM d.c WHERE id > 0",
            &resolve,
        )
        .unwrap();
        // `b` is spelled by an alias and `b_2` by a WITH table (`B_2`): the name is the next free one
        assert!(
            flat(&sql).starts_with("WITH b_3 AS ( SELECT id FROM d.c WHERE id > 0 ), first AS"),
            "{sql}"
        );
        assert_eq!(sql.matches("d.c").count(), 1, "{sql}");
        // a read inside the reader's own WITH table is the shared one too
        assert!(
            flat(&sql).contains("first AS ( SELECT 1 AS id FROM b_3 AS b )"),
            "{sql}"
        );
    }

    #[test]
    fn a_recursive_with_gets_the_copies() {
        let resolve = resolver(&["d.a", "d.b", "d.c"]);
        let sql = inline_shared(
            "WITH RECURSIVE r AS (SELECT 1 AS id UNION ALL SELECT id + 1 FROM r WHERE id < 3) SELECT x.id FROM d.b AS x JOIN d.b AS y ON x.id = y.id JOIN r ON r.id = x.id",
            "d.b",
            "SELECT id FROM d.c",
            &resolve,
        )
        .unwrap();
        assert_eq!(sql.matches("d.c").count(), 2, "{sql}");
        assert_eq!(sql.matches("WITH").count(), 1, "{sql}");
    }

    #[test]
    fn a_shared_table_still_refuses_a_captured_name() {
        let resolve = resolver(&["d.a", "c"]);
        let error = inline_shared(
            "WITH c AS (SELECT 1 AS x) SELECT * FROM d.a AS p, d.a AS q, c",
            "d.a",
            "SELECT * FROM c",
            &resolve,
        )
        .unwrap_err();
        assert!(matches!(error, ReplaceError::Captured(_)));
    }

    #[test]
    fn refuses_a_captured_name() {
        let resolve = resolver(&["d.a", "c"]);
        let error = inline_into(
            "WITH c AS (SELECT 1 AS x) SELECT * FROM d.a, c",
            "d.a",
            "SELECT * FROM c",
            &resolve,
        )
        .unwrap_err();
        assert!(matches!(error, ReplaceError::Captured(_)));
    }

    #[test]
    fn detects_run_dependence() {
        assert!(!run_dependent(&single_query("SELECT CURRENT_DATE() AS d").unwrap()).is_empty());
        assert!(run_dependent(&single_query("SELECT 1 AS d").unwrap()).is_empty());
        assert!(volatile("SELECT x FROM t LIMIT 1"));
        assert!(!volatile("SELECT x FROM t"));
    }

    #[test]
    fn run_dependence_covers_every_value_class_and_rows_vary_adds_row_choice() {
        let parsed = |sql: &str| single_query(sql).unwrap();
        for sql in [
            "SELECT @@current_job_id AS job",
            "SELECT id FROM shop.orders TABLESAMPLE SYSTEM (1 PERCENT)",
            "SELECT APPROX_COUNT_DISTINCT(id) AS n FROM shop.orders",
            "SELECT id FROM `shop.events_*`",
        ] {
            assert!(!run_dependent(&parsed(sql)).is_empty(), "{sql}");
        }
        for sql in [
            "SELECT ANY_VALUE(id) AS id FROM shop.orders",
            "SELECT id FROM shop.orders LIMIT 1",
        ] {
            assert!(run_dependent(&parsed(sql)).is_empty(), "{sql}");
            assert!(!rows_vary(&parsed(sql)).is_empty(), "{sql}");
        }
    }

    #[test]
    fn names_that_only_spell_a_volatile_word_are_deterministic() {
        for sql in [
            "SELECT rand_seed, current_date_key, uuid_text, tablesample_rate FROM shop.orders",
            "SELECT o.order_id AS current_timestamp_utc, o.session_user_id FROM shop.orders AS o",
            "SELECT 'RAND()' AS label, 'CURRENT_DATE' AS note, 'GENERATE_UUID()' AS how FROM shop.events",
            "SELECT customer_id -- RAND() CURRENT_DATE() TABLESAMPLE LIMIT\nFROM shop.customers",
            "SELECT customer_id /* ANY_VALUE ARRAY_AGG STRING_AGG */ FROM shop.customers",
            "SELECT any_value_flag, array_agg_count, string_agg_text, limit_amount FROM shop.orders",
            "SELECT system_time_col, table_suffix FROM shop.events",
        ] {
            assert_eq!(run_volatility(sql), RunVolatility::Deterministic, "{sql}");
            assert!(!volatile(sql), "{sql}");
        }
    }

    #[test]
    fn stable_per_query_calls_are_admitted_only_with_execution() {
        for (sql, name) in [
            (
                "SELECT order_id, CURRENT_DATE() AS d FROM shop.orders",
                "CURRENT_DATE",
            ),
            (
                "SELECT order_id FROM shop.orders WHERE created_at < CURRENT_TIMESTAMP()",
                "CURRENT_TIMESTAMP",
            ),
            (
                "SELECT SESSION_USER() AS who, customer_id FROM shop.customers",
                "SESSION_USER",
            ),
            (
                "SELECT CURRENT_DATETIME() AS t, CURRENT_TIME() AS c, CURRENT_USER() AS u",
                "CURRENT_DATETIME",
            ),
            (
                "SELECT order_id FROM shop.orders WHERE order_date = CURRENT_DATE",
                "CURRENT_DATE",
            ),
        ] {
            let found = run_volatility(sql);
            let RunVolatility::StablePerQuery(names) = &found else {
                panic!("{sql}: {found:?}");
            };
            assert!(names.iter().any(|n| n == name), "{sql}: {names:?}");
            assert!(volatile(sql), "{sql}");
            assert!(!volatile_under(sql, true), "{sql}");
        }
    }

    #[test]
    fn ordered_aggregates_follow_the_prover() {
        for sql in [
            "SELECT customer_id, ARRAY_AGG(order_id ORDER BY order_id) AS ids FROM shop.orders GROUP BY customer_id",
            "SELECT customer_id, STRING_AGG(status, ',' ORDER BY status) AS s FROM shop.orders GROUP BY customer_id",
            "SELECT customer_id, ARRAY_AGG(DISTINCT order_id ORDER BY order_id DESC) AS ids FROM shop.orders GROUP BY customer_id",
        ] {
            assert_eq!(run_volatility(sql), RunVolatility::Deterministic, "{sql}");
        }
        // an ordering by another column leaves ties between different values undecided
        for sql in [
            "SELECT customer_id, ARRAY_AGG(order_id) AS ids FROM shop.orders GROUP BY customer_id",
            "SELECT customer_id, STRING_AGG(status, ',') AS s FROM shop.orders GROUP BY customer_id",
            "SELECT customer_id, ARRAY_AGG(order_id ORDER BY created_at) AS ids FROM shop.orders GROUP BY customer_id",
            "SELECT customer_id, STRING_AGG(status, ',' ORDER BY created_at) AS s FROM shop.orders GROUP BY customer_id",
        ] {
            assert!(
                matches!(run_volatility(sql), RunVolatility::Volatile(_)),
                "{sql}"
            );
            assert!(volatile_under(sql, true), "{sql}");
        }
    }

    #[test]
    fn truly_nondeterministic_queries_stay_blocked_under_execution_admission() {
        for sql in [
            "SELECT RAND() AS r FROM shop.orders",
            "SELECT GENERATE_UUID() AS id, CURRENT_DATE() AS d FROM shop.orders",
            "SELECT NEWID() AS id FROM shop.orders",
            "SELECT * FROM shop.events TABLESAMPLE SYSTEM (10 PERCENT)",
            "SELECT customer_id, ANY_VALUE(status) AS s FROM shop.orders GROUP BY customer_id",
            "SELECT APPROX_COUNT_DISTINCT(customer_id) AS n FROM shop.orders",
            "SELECT AEAD.ENCRYPT(k, status, 'x') AS e FROM shop.orders",
            "SELECT KEYS.NEW_KEYSET('AEAD_AES_GCM_256') AS k",
            "SELECT @@current_job_id AS job, order_id FROM shop.orders",
            "SELECT order_id FROM shop.orders LIMIT 10",
            "SELECT order_id FROM (SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 5)",
            "SELECT order_id, ROW_NUMBER() OVER (ORDER BY created_at) AS n FROM shop.orders",
            "SELECT * FROM shop.events_* WHERE _TABLE_SUFFIX > '2024'",
            "SELECT * FROM shop.orders FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01'",
            "SELECT 1 +",
        ] {
            assert!(
                matches!(run_volatility(sql), RunVolatility::Volatile(_)),
                "{sql}: {:?}",
                run_volatility(sql)
            );
            assert!(volatile(sql), "{sql}");
            assert!(volatile_under(sql, true), "{sql}");
        }
    }

    #[test]
    fn placement_dependent_reads_are_read_from_the_tree() {
        for (sql, word) in [
            ("SELECT order_id FROM `shop.events_*`", "wildcard"),
            (
                "SELECT _TABLE_SUFFIX AS day FROM `shop.events_2024`",
                "_TABLE_SUFFIX",
            ),
            (
                "SELECT order_id FROM shop.orders FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01'",
                "SYSTEM_TIME",
            ),
            ("FROM shop.orders |> LIMIT 3", "LIMIT"),
        ] {
            match run_volatility(sql) {
                RunVolatility::Volatile(reason) => {
                    assert!(reason.contains(word), "{sql}: {reason}")
                }
                other => panic!("{sql}: {other:?}"),
            }
        }
    }

    #[test]
    fn volatile_reasons_name_functions_not_sql() {
        let RunVolatility::Volatile(reason) = run_volatility(
            "SELECT RAND() * secret_amount AS r FROM shop.orders WHERE note = 'pii'",
        ) else {
            panic!("expected volatile");
        };
        assert!(reason.contains("RAND"), "{reason}");
        assert!(
            !reason.contains("secret_amount") && !reason.contains("pii"),
            "{reason}"
        );
    }
}
