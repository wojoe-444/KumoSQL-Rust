//! SQL helpers the refactor modules share: one-query parsing, physical table reads, replacing
//! table references (inline a model as a derived table, redirect a read to another table) with
//! name-capture checks, and run-to-run nondeterminism.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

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
    struct Names(BTreeSet<String>);
    impl Visitor for Names {
        fn visit_query(&mut self, query: &Query) {
            if let Some(with) = &query.with {
                for cte in &with.ctes {
                    self.0.insert(cte.name.value.to_lowercase());
                }
            }
        }
    }
    let mut names = Names(BTreeSet::new());
    walk_query(query, &mut names);
    names.0
}

/// Whether two WITH tables anywhere in the query share a name.
pub fn repeated_cte_names(query: &Query) -> bool {
    struct Names(Vec<String>);
    impl Visitor for Names {
        fn visit_query(&mut self, query: &Query) {
            if let Some(with) = &query.with {
                for cte in &with.ctes {
                    self.0.push(cte.name.value.to_lowercase());
                }
            }
        }
    }
    let mut names = Names(Vec::new());
    walk_query(query, &mut names);
    let unique: BTreeSet<&String> = names.0.iter().collect();
    unique.len() != names.0.len()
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

/// `reader_sql` with every read of `target` replaced by `body_sql` as a derived table named like
/// the read. Refused when a WITH table of the reader has the name of a table the body reads.
pub fn inline_into(
    reader_sql: &str,
    target: &str,
    body_sql: &str,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Result<String, ReplaceError> {
    let body = query_or_error(body_sql).map_err(ReplaceError::Parse)?;
    let mut reader = query_or_error(reader_sql).map_err(ReplaceError::Parse)?;
    let captured: Vec<String> = cte_names(&reader)
        .intersection(&bare_reads(&body))
        .cloned()
        .collect();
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
    let body = query_or_error(body_sql).map_err(ReplaceError::Parse)?;
    let mut reader = query_or_error(reader_sql).map_err(ReplaceError::Parse)?;
    let captured: Vec<String> = cte_names(&reader)
        .intersection(&bare_reads(&body))
        .cloned()
        .collect();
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

/// A value that changes from run to run even on the same input (a clock, RAND, a UUID), or `""`.
pub fn run_dependent(query: &Query) -> String {
    let scan = kumosql_prover::volatile::scan_query(query);
    match scan.per_row.first().or(scan.stable.first()) {
        Some(site) => format!("value nondeterminism: {site}"),
        None => String::new(),
    }
}

/// Why two evaluations of the query can return different rows, or `""`.
pub fn nondeterministic(query: &Query) -> String {
    let scan = kumosql_prover::volatile::scan_query(query);
    if let Some(reason) = scan.blocking().into_iter().next() {
        return reason;
    }
    if let Some(site) = scan.stable.first() {
        return format!("value nondeterminism: {site}");
    }
    if let Some(site) = scan.positional_windows.first().or(scan.row_frames.first()) {
        return format!("depends on how ties are broken: {site}");
    }
    if scan.inner_limits > 0 || query.limit.is_some() {
        return "LIMIT or OFFSET may select different rows on each run".into();
    }
    if !scan.routines.is_empty() {
        return format!("calls routine {}", scan.routines[0]);
    }
    String::new()
}

fn volatile_words() -> &'static Regex {
    static WORDS: OnceLock<Regex> = OnceLock::new();
    WORDS.get_or_init(|| {
        Regex::new(r"(?i)\b(GENERATE_UUID|SESSION_USER|_TABLE_SUFFIX|SYSTEM_TIME|ANY_VALUE|ARRAY_AGG|STRING_AGG|LIMIT|RAND|CURRENT_\w+|TABLESAMPLE)\b")
            .expect("valid regex")
    })
}

/// Whether a query can return different rows when evaluated twice or in another place: random and
/// time functions, a representative or unordered aggregate, LIMIT, sampling, wildcard suffixes or
/// time travel. Unreadable text counts as volatile.
pub fn volatile(sql: &str) -> bool {
    if volatile_words().is_match(sql) {
        return true;
    }
    match single_query(sql) {
        Some(q) => {
            !nondeterministic(&q).is_empty() && !nondeterministic(&q).starts_with("calls routine")
        }
        None => true,
    }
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
}
