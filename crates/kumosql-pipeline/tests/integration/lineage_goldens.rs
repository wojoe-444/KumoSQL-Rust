//! DataHub and OpenLineage lineage goldens, scored as the reference's `tools/lineage_goldens_bench.py` scores them
//! (fixtures and provenance in `tests/fixtures/lineage_goldens`).
//!
//! Each case becomes a one-model pipeline and ends in one of
//!
//! * `exact`: every expected table and edge, no extra one;
//! * `coarse`: no extra edge; an expected struct sub-field edge (`a.b`) is met by an edge to its root column `a`;
//! * `finer`: no extra edge; an expected edge to a struct's root column is met by edges to the fields read (`a.b`);
//! * `unknown`: KumoSQL said it could not trace something and claimed nothing wrong;
//! * `missed`: confident, but an expected table or edge is missing;
//! * `wrong`: confident, and a table or edge is claimed that is not expected;
//! * `disputed`: the oracle defines the answer differently (four unused-CTE cases, each with its reason).
//!
//! Scope `in` is a BigQuery case (DataHub `bigquery`; OpenLineage `postgres`, `generic`, `bigquery`, which are ANSI
//! SQL here) that parses as BigQuery and is not skipped upstream. Other dialects are tried as BigQuery and counted
//! apart; they never move the floors. The corpora are scored separately and never added.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_pipeline::{
    ColumnRef, LineageStatus, Model, ModelKind, Pipeline, SourceSchema, Target,
};
use kumosql_sql::ast::{
    walk_statement, AlterAction, InsertSource, ObjectType, Statement, TableFactor, Visitor,
};
use regex::Regex;
use serde_json::Value;

const FLAGS: &[&str] = &[
    "skipped_statements",
    "parse_error",
    "no_query",
    "qualify_error",
    "unparsed_operation",
    "unexpanded_star",
    "lineage_error",
];

/// Cases whose expectation is not BigQuery lineage even though the dialect label allows it.
const EXCLUDED: &[(&str, &str)] = &[
    (
        r"use_|/test_use",
        "state across statements (USE) is not tracked",
    ),
    (
        r"tests_copy|create_stage|copy_into|alter_snowflake",
        "Snowflake/Hive load and stage statements",
    ),
    (
        r"test_compound_names",
        "not valid BigQuery: an alias hides the table name",
    ),
    (
        r"tests_select::select_into",
        "SELECT ... INTO is T-SQL, not BigQuery",
    ),
    (
        r"merge_identifier_function|select_identifier_function|update_identifier_function|delete_identifier_function",
        "Snowflake IDENTIFIER() function",
    ),
];

/// Oracle expectations that define the answer differently from KumoSQL (never used to hide a wrong edge).
const DISPUTED: &[&str] = &[
    "openlineage/table_lineage/test_alias_resolving::table_reference_with_simple_ctes",
    "openlineage/table_lineage/test_alias_resolving::table_reference_with_simple_q_ctes",
    "openlineage/table_lineage/test_alias_resolving::table_reference_with_passersby_ctes",
    "openlineage/table_lineage/test_alias_resolving::table_references_connected_ctes",
];

fn load(name: &str) -> Value {
    let text = match name {
        "datahub" => include_str!("../fixtures/lineage_goldens/datahub.json"),
        _ => include_str!("../fixtures/lineage_goldens/openlineage.json"),
    };
    serde_json::from_str(text).unwrap()
}

fn in_scope_dialects(corpus: &str) -> &'static [&'static str] {
    if corpus == "datahub" {
        &["bigquery"]
    } else {
        &["postgres", "generic", "bigquery"]
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// A name without its partition decorator (`t$20240101` selects rows of the same table).
fn without_decorator(name: &str) -> String {
    static DECORATOR: OnceLock<Regex> = OnceLock::new();
    re(&DECORATOR, r"\$[^.]*$").replace(name, "").to_string()
}

fn norm(name: &str) -> String {
    static SHARD: OnceLock<Regex> = OnceLock::new();
    let name = name
        .replace(['`', '"'], "")
        .to_lowercase()
        .replace("<default>.", "");
    let name = without_decorator(&name);
    re(&SHARD, r"_(\d{8}|\d+\*|\*|yyyymmdd)$")
        .replace(&name, "_yyyymmdd")
        .to_string()
}

fn table(name: &str) -> String {
    name.to_lowercase().replace("<default>.", "")
}

/// Unnamed outputs are named by BigQuery here (`f0_`, `f1_`), `_col_N` in the reference and expression text
/// upstream: they compare as one kind.
fn target_column(name: &str) -> String {
    let name = name.to_lowercase();
    let plain = Regex::new(r"^[a-z_][a-z0-9_]*$").unwrap();
    let generated = Regex::new(r"^(_col_\d+|f\d+_)$").unwrap();
    if plain.is_match(&name) && !generated.is_match(&name) {
        name
    } else {
        "<expr>".into()
    }
}

/// OpenLineage calls an unnamed output `_0`, `_1`.
fn expected_column(name: &str) -> String {
    if Regex::new(r"^_\d+$")
        .unwrap()
        .is_match(&name.to_lowercase())
    {
        "<expr>".into()
    } else {
        target_column(name)
    }
}

fn same_table(want: &str, have: &str, lenient: bool) -> bool {
    let (want, have) = (norm(want), norm(have));
    if want == have {
        return true;
    }
    if !lenient {
        return false;
    }
    let a: Vec<&str> = want.split('.').collect();
    let b: Vec<&str> = have.split('.').collect();
    let shorter = a.len().min(b.len());
    a[a.len() - shorter..] == b[b.len() - shorter..]
}

fn statements(sql: &str) -> Option<Vec<Statement>> {
    kumosql_sql::parse_statements(sql).ok()
}

fn dotted(name: &kumosql_sql::ast::ObjectName) -> String {
    name.parts().join(".")
}

/// The table a statement writes (INSERT, CREATE and MERGE, plus the DML and DDL the goldens also cover).
fn destination(statement: &Statement) -> Option<String> {
    Some(match statement {
        Statement::CreateTable(c) => dotted(&c.name),
        Statement::CreateView(c) => dotted(&c.name),
        Statement::Insert(i) => dotted(&i.table),
        Statement::Merge(m) => dotted(&m.target),
        Statement::Update(u) => dotted(&u.table),
        Statement::Delete(d) => dotted(&d.table),
        Statement::Truncate { name } => dotted(name),
        // a rename reads the old name and writes the new one: one model name cannot say both
        Statement::AlterTable(a)
            if !a
                .actions
                .iter()
                .any(|x| matches!(x, AlterAction::RenameTo(_))) =>
        {
            dotted(&a.name)
        }
        Statement::Drop(d)
            if matches!(
                d.object_type,
                ObjectType::Table | ObjectType::View | ObjectType::MaterializedView
            ) =>
        {
            dotted(&d.name)
        }
        _ => return None,
    })
}

/// Table names as the SQL spells them (lower case).
fn spellings(statements: &[Statement]) -> Vec<String> {
    struct Names(Vec<String>);
    impl Visitor for Names {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table { name, .. } = factor {
                self.0.push(name.parts().join(".").to_lowercase());
            }
        }
    }
    let mut names = Names(Vec::new());
    for s in statements {
        walk_statement(s, &mut names);
        if let Some(d) = destination(s) {
            names.0.push(d.to_lowercase());
        }
    }
    names.0
}

fn created_in_script(statements: &[Statement]) -> BTreeSet<String> {
    statements
        .iter()
        .filter(|s| matches!(s, Statement::CreateTable(_) | Statement::CreateView(_)))
        .filter_map(destination)
        .map(|n| n.to_lowercase())
        .collect()
}

/// The schemas keyed by the spelling the query uses (a schema is keyed by the full name, a query may name the table
/// with fewer parts when the project or dataset is the default).
fn adapted_schemas(case: &Value, statements: &[Statement]) -> SourceSchema {
    let spelled = spellings(statements);
    let mut out = SourceSchema::new();
    let Some(schemas) = case["schemas"].as_object() else {
        return out;
    };
    for (name, columns) in schemas {
        let full = name.replace(['`', '"'], "").to_lowercase();
        let parts: Vec<&str> = full.split('.').collect();
        let key = (0..parts.len())
            .flat_map(|cut| spelled.iter().map(move |s| (cut, s)))
            .find(|(cut, s)| norm(s) == norm(&parts[*cut..].join(".")))
            .map(|(_, s)| s.clone())
            .unwrap_or(full.clone());
        let key = without_decorator(&key);
        let cols = columns
            .as_object()
            .map(|c| {
                c.keys()
                    .map(|k| (k.to_lowercase(), String::new()))
                    .collect()
            })
            .or_else(|| {
                columns.as_array().map(|c| {
                    c.iter()
                        .filter_map(Value::as_str)
                        .map(|k| (k.to_lowercase(), String::new()))
                        .collect()
                })
            })
            .unwrap_or_default();
        out.insert(key, cols);
    }
    out
}

/// The upstream convention for `INSERT INTO t SELECT ...` when the case gives no schema for `t`: `t`'s columns are
/// named like the SELECT's outputs, in order.
fn insert_convention(
    statements: &[Statement],
    key: &str,
    schemas: &SourceSchema,
) -> Option<indexmap::IndexMap<String, String>> {
    if schemas.contains_key(&key.to_lowercase()) {
        return None;
    }
    for statement in statements.iter().rev() {
        if let Statement::Insert(insert) = statement {
            if !insert.columns.is_empty() {
                return None;
            }
            let InsertSource::Query(query) = &insert.source else {
                return None;
            };
            let reads_itself = query
                .referenced_tables()
                .iter()
                .any(|t| table(&t.to_string()) == table(key));
            if reads_itself {
                return None;
            }
            let names = query.output_names()?;
            let lower: BTreeSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
            if names.is_empty() || names.iter().any(|n| n == "*") || lower.len() != names.len() {
                return None;
            }
            return Some(
                names
                    .iter()
                    .map(|n| (n.to_lowercase(), String::new()))
                    .collect(),
            );
        }
        if destination(statement).is_some() {
            return None;
        }
    }
    None
}

struct Prediction {
    edges: BTreeSet<(String, String, String, String)>,
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    unknown: Vec<String>,
    diagnostics: BTreeSet<String>,
}

fn predict(case: &Value, statements: &[Statement]) -> Prediction {
    let sql = case["sql"].as_str().unwrap();
    let target_name = statements
        .iter()
        .rev()
        .find_map(destination)
        .unwrap_or_else(|| "__select__".to_string());
    let parts: Vec<String> = target_name.split('.').map(str::to_string).collect();
    let mut padded = vec![String::new(), String::new()];
    padded.extend(parts);
    let last3 = &padded[padded.len() - 3..];
    let target = Target::new(last3[0].clone(), last3[1].clone(), last3[2].clone());
    let model = Model::new(target, ModelKind::Table, sql);
    let key = model.key();
    let mut schemas = adapted_schemas(case, statements);
    if let Some(convention) = insert_convention(statements, &key, &schemas) {
        schemas.insert(key.to_lowercase(), convention);
    }
    let pipeline = Pipeline::new([model], [], schemas);
    let mut edges = BTreeSet::new();
    let mut unknown = Vec::new();
    for (column, record) in pipeline.explain_lineage() {
        if column.table != key {
            continue;
        }
        if column.column == "*" {
            unknown.push(format!("*:{:?}", record.reason));
            continue;
        }
        for source in &record.sources {
            edges.insert((
                table(&source.table),
                source_dotted(source).to_lowercase(),
                table(&key),
                target_column(&column.column),
            ));
        }
        if record.status == LineageStatus::Unknown {
            unknown.push(format!("{}:{:?}", column.column, record.reason));
        }
    }
    let diagnostics = pipeline
        .all_diagnostics()
        .into_iter()
        .filter(|d| d.model == key)
        .map(|d| d.code)
        .collect();
    let reads = pipeline
        .table_reads()
        .get(&key)
        .map(|r| r.iter().map(|n| table(n)).collect())
        .unwrap_or_default();
    let writes = pipeline
        .table_writes()
        .get(&key)
        .map(|r| r.iter().map(|n| table(n)).collect())
        .unwrap_or_default();
    Prediction {
        edges,
        reads,
        writes,
        unknown,
        diagnostics,
    }
}

fn source_dotted(source: &ColumnRef) -> String {
    let mut text = source.column.clone();
    for p in &source.path {
        text.push('.');
        text.push_str(p);
    }
    text
}

fn scope_of(corpus: &str, case: &Value) -> String {
    let dialect = case["dialect"].as_str().unwrap_or("");
    if !in_scope_dialects(corpus).contains(&dialect) {
        return format!("dialect {dialect}");
    }
    if case["skipped_upstream"].as_bool().unwrap_or(false) {
        return "skipped by the upstream project itself".into();
    }
    let id = case["id"].as_str().unwrap();
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        EXCLUDED
            .iter()
            .map(|(pattern, reason)| (Regex::new(pattern).unwrap(), *reason))
            .collect()
    });
    if let Some((_, reason)) = patterns.iter().find(|(pattern, _)| pattern.is_match(id)) {
        return reason.to_string();
    }
    if Regex::new(r"(?im)^\s*use\s")
        .unwrap()
        .is_match(case["sql"].as_str().unwrap())
    {
        return "state across statements (USE) is not tracked".into();
    }
    if statements(case["sql"].as_str().unwrap()).is_none() {
        return "does not parse as BigQuery".into();
    }
    "in".into()
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    corpus: String,
    dialect: String,
    scope: String,
    outcome: &'static str,
    extra: Vec<String>,
    missing: Vec<String>,
    edges_expected: usize,
    edges_found: usize,
}

fn classify(corpus: &str, case: &Value) -> Row {
    let id = case["id"].as_str().unwrap().to_string();
    let scope = scope_of(corpus, case);
    let mut row = Row {
        id: id.clone(),
        corpus: corpus.into(),
        dialect: case["dialect"].as_str().unwrap_or("").to_string(),
        scope,
        outcome: "missed",
        extra: Vec::new(),
        missing: Vec::new(),
        edges_expected: 0,
        edges_found: 0,
    };
    let Some(parsed) = statements(case["sql"].as_str().unwrap()) else {
        row.missing.push("does not parse".into());
        row.outcome = "unknown";
        return row;
    };
    let got = predict(case, &parsed);
    let flagged =
        !got.unknown.is_empty() || got.diagnostics.iter().any(|d| FLAGS.contains(&d.as_str()));
    let lenient = !case["default_db"].is_null() || !case["default_schema"].is_null();
    let kind = case["kind"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            if case["edges"].as_array().is_some_and(|e| !e.is_empty()) {
                "column".into()
            } else {
                "table".into()
            }
        });
    let mut coarse = false;
    let mut finer = false;
    let mut extra: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut missing_edges = 0;
    let have_sources: BTreeSet<String> = got.reads.iter().map(|t| norm(t)).collect();
    let have_targets: BTreeSet<String> = got.writes.iter().map(|t| norm(t)).collect();
    for (field, have) in [("sources", &have_sources), ("targets", &have_targets)] {
        if let Some(want) = case[field].as_array() {
            let want: Vec<&str> = want.iter().filter_map(Value::as_str).collect();
            extra.extend(
                have.iter()
                    .filter(|t| !want.iter().any(|w| same_table(w, t, lenient)))
                    .cloned(),
            );
            missing.extend(
                want.iter()
                    .filter(|w| !have.iter().any(|t| same_table(w, t, lenient)))
                    .map(|w| w.to_string()),
            );
        }
    }
    if kind == "column" {
        let want: BTreeSet<(String, String, String, String)> = case["edges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let (s, t) = (&e[0], &e[1]);
                let target_table = t[0].as_str().unwrap();
                (
                    norm(s[0].as_str().unwrap()),
                    s[1].as_str().unwrap().to_lowercase(),
                    if target_table == "__select__" {
                        "__select__".to_string()
                    } else {
                        norm(target_table)
                    },
                    expected_column(t[1].as_str().unwrap()),
                )
            })
            .collect();
        let have = &got.edges;
        let star_expected: BTreeSet<_> = want.iter().filter(|e| e.1 == "*").cloned().collect();
        let tail = |e: &(String, String, String, String)| (e.2.clone(), e.3.clone());
        for e in want.difference(&star_expected) {
            if have.contains(e)
                || have
                    .iter()
                    .any(|h| tail(h) == tail(e) && same_table(&e.0, &h.0, lenient) && h.1 == e.1)
            {
                continue;
            }
            let root = e.1.split('.').next().unwrap();
            if e.1.contains('.')
                && have
                    .iter()
                    .any(|h| tail(h) == tail(e) && same_table(&e.0, &h.0, lenient) && h.1 == root)
            {
                coarse = true;
                continue;
            }
            if !e.1.contains('.')
                && have.iter().any(|h| {
                    tail(h) == tail(e)
                        && same_table(&e.0, &h.0, lenient)
                        && h.1.split('.').next() == Some(e.1.as_str())
                })
            {
                finer = true;
                continue;
            }
            missing.push(format!("{e:?}"));
            missing_edges += 1;
        }
        let created = created_in_script(&parsed);
        for h in have {
            let expected = want.iter().any(|w| {
                tail(w) == tail(h)
                    && same_table(&w.0, &h.0, lenient)
                    && (w.1 == h.1
                        || w.1.split('.').next() == Some(h.1.as_str())
                        || (!w.1.contains('.') && h.1.split('.').next() == Some(w.1.as_str())))
            });
            if expected || h.1 == "*" || created.contains(&h.0) {
                continue;
            }
            extra.push(format!("{h:?}"));
        }
        row.edges_expected = want.len() - star_expected.len();
        row.edges_found = row.edges_expected - missing_edges;
    }
    row.outcome = if extra.is_empty() && missing.is_empty() {
        if coarse {
            "coarse"
        } else if finer {
            "finer"
        } else {
            "exact"
        }
    } else if flagged && extra.is_empty() {
        "unknown"
    } else if !extra.is_empty() && DISPUTED.contains(&id.as_str()) {
        "disputed"
    } else if !extra.is_empty() {
        "wrong"
    } else {
        "missed"
    };
    row.extra = extra;
    row.missing = missing;
    row
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Tally {
    total: usize,
    exact: usize,
    coarse: usize,
    finer: usize,
    disputed: usize,
    unknown: usize,
    missed: usize,
    wrong: usize,
    edges_expected: usize,
    edges_found: usize,
}

fn tally<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Tally {
    let mut t = Tally::default();
    for r in rows {
        t.total += 1;
        t.edges_expected += r.edges_expected;
        t.edges_found += r.edges_found;
        match r.outcome {
            "exact" => t.exact += 1,
            "coarse" => t.coarse += 1,
            "finer" => t.finer += 1,
            "disputed" => t.disputed += 1,
            "unknown" => t.unknown += 1,
            "wrong" => t.wrong += 1,
            _ => t.missed += 1,
        }
    }
    t
}

fn run() -> Vec<Row> {
    let mut rows = Vec::new();
    for corpus in ["datahub", "openlineage"] {
        let data = load(corpus);
        for case in data["cases"].as_array().unwrap() {
            rows.push(classify(corpus, case));
        }
    }
    rows
}

fn report(rows: &[Row]) -> BTreeMap<String, Tally> {
    let mut out = BTreeMap::new();
    for corpus in ["datahub", "openlineage"] {
        let mine: Vec<&Row> = rows.iter().filter(|r| r.corpus == corpus).collect();
        out.insert(
            format!("{corpus}/in"),
            tally(mine.iter().copied().filter(|r| r.scope == "in")),
        );
        out.insert(
            format!("{corpus}/dialects"),
            tally(
                mine.iter()
                    .copied()
                    .filter(|r| r.scope.starts_with("dialect")),
            ),
        );
    }
    out
}

#[test]
fn fixtures_are_pinned_and_complete() {
    let datahub = load("datahub");
    let openlineage = load("openlineage");
    assert!(datahub["commit"]
        .as_str()
        .unwrap()
        .starts_with("8a117ba1f5"));
    assert!(openlineage["commit"]
        .as_str()
        .unwrap()
        .starts_with("7a84fd4d48"));
    assert_eq!(datahub["cases"].as_array().unwrap().len(), 99);
    assert_eq!(openlineage["cases"].as_array().unwrap().len(), 140);
    assert_eq!(datahub["unharvested"].as_array().unwrap().len(), 2);
    assert_eq!(openlineage["unharvested"].as_array().unwrap().len(), 18);
    let ids: BTreeSet<&str> = datahub["cases"]
        .as_array()
        .unwrap()
        .iter()
        .chain(openlineage["cases"].as_array().unwrap())
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 239);
}

fn in_scope(rows: &[Row], corpus: &str) -> Tally {
    tally(
        rows.iter()
            .filter(|r| r.corpus == corpus && r.scope == "in"),
    )
}

fn problems(rows: &[Row], corpus: &str) -> Vec<String> {
    rows.iter()
        .filter(|r| {
            r.corpus == corpus && r.scope == "in" && matches!(r.outcome, "wrong" | "missed")
        })
        .map(|r| {
            format!(
                "{} {}: extra {:?} missing {:?}",
                r.outcome, r.id, r.extra, r.missing
            )
        })
        .collect()
}

#[test]
fn openlineage_independent_oracle_floor() {
    let rows = run();
    let t = in_scope(&rows, "openlineage");
    assert_eq!(
        (t.wrong, t.missed),
        (0, 0),
        "{:#?}",
        problems(&rows, "openlineage")
    );
    // the reference reads 92 to 94 of these; a dozen Postgres-only forms do not parse as BigQuery here
    assert_eq!(t.total, 80, "{t:?}");
    assert_eq!(t.disputed, DISPUTED.len(), "{t:?}");
    assert!(t.exact >= 75 && t.unknown <= 1, "{t:?}");
    assert_eq!(t.edges_found, t.edges_expected, "{t:?}");
}

#[test]
fn datahub_goldens_floor() {
    let rows = run();
    let t = in_scope(&rows, "datahub");
    assert_eq!(
        (t.wrong, t.missed),
        (0, 0),
        "{:#?}",
        problems(&rows, "datahub")
    );
    assert_eq!(t.total, 18, "{t:?}");
    // two cases read struct fields where the golden names the root column; two more are unknown with a reason
    assert_eq!(t.coarse, 0, "{t:?}");
    assert!(
        t.exact >= 14 && t.exact + t.finer >= 16 && t.finer <= 2,
        "{t:?}"
    );
}

#[test]
fn every_disputed_case_really_disagrees_with_the_oracle() {
    let rows = run();
    let disputed: BTreeSet<&str> = rows
        .iter()
        .filter(|r| r.outcome == "disputed")
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(disputed, DISPUTED.iter().copied().collect());
}

#[test]
fn other_dialects_are_reported_but_never_in_the_floors() {
    let rows = run();
    let result = report(&rows);
    assert_eq!(result["datahub/dialects"].total, 80);
    assert_eq!(result["openlineage/dialects"].total, 29);
    for r in &rows {
        if !in_scope_dialects(&r.corpus).contains(&r.dialect.as_str()) {
            assert_ne!(r.scope, "in", "{}", r.id);
        }
    }
}
