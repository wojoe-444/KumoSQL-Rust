//! Scope, scoring and the report.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use kumosql_duckdb::{translate_sql, Cell, DuckDb, DuckDbError, ErrorKind, Rows};
use kumosql_googlesql_fixtures::classify::{classify_file, Classification, Flag, Reason};
use kumosql_googlesql_fixtures::inventory::{related_files_split_apart, shared_sql_held_out};
use kumosql_googlesql_fixtures::value::Order;
use kumosql_googlesql_fixtures::value::{Expected, RowSet};
use kumosql_googlesql_fixtures::{Case, FixtureFile, Scheme, Split};
use serde_json::{json, Value as Json};

use crate::compare::{compare, compare_rows, Mode, Verdict};
use crate::diag;
use crate::load;

/// The scheme this check reports under (the archived expected-results scorer's split).
pub const SCHEME: Scheme = Scheme::ExpectedResults;
/// The native evaluator's scheme (#306), reported beside it for cross-comparison.
pub const NATIVE_SCHEME: Scheme = Scheme::Conformance;
/// The most rows one case keeps.
pub const MAX_ROWS: usize = 10_000;

/// What a case in scope expects.
#[derive(Clone, Debug)]
pub enum Expectation {
    Rows(RowSet),
    Error { code: Option<String> },
}

/// Why a case is in scope, or the explicit reason it is not.
pub fn scope(
    case: &Case,
    class: &Classification,
    not_loaded: &BTreeMap<String, String>,
) -> Result<Expectation, String> {
    if !class.reason.is_eligible() {
        return Err(class.reason.as_str().to_string());
    }
    if class.has(|f| matches!(f, Flag::UsesPreparedObject { .. })) {
        return Err("uses_prepared_object".into());
    }
    if class.has(|f| matches!(f, Flag::TimeZone { .. })) {
        return Err("own_time_zone".into());
    }
    if class.has(|f| matches!(f, Flag::ReadsNonBigQueryTable { .. })) {
        return Err("reads_non_bigquery_table".into());
    }
    if class.has(|f| matches!(f, Flag::ReadsUnreadableTable { .. })) {
        return Err("reads_unreadable_table".into());
    }
    if case
        .prepared_references
        .iter()
        .any(|t| not_loaded.contains_key(&t.to_ascii_lowercase()))
    {
        return Err("input_not_loadable".into());
    }
    match (class.reason, case.expected.parsed()) {
        (Reason::EligibleError, Some(Expected::Error { code, .. })) => {
            Ok(Expectation::Error { code: code.clone() })
        }
        (Reason::EligibleRows, _) => case
            .expected_rows()
            .map(Expectation::Rows)
            .ok_or_else(|| "not_rows".to_string()),
        _ => Err("not_rows".into()),
    }
}

/// One case's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// `agree`, `refused`, `engine_error`, `timeout`, `conversion_loss`, `not_compared`,
    /// `oracle_time_zone`, `wrong`; for expected errors `error_refused`, `error_raised`,
    /// `missed_error`; or `excluded`.
    pub label: &'static str,
    /// `translation`, `execution`, `decoding`, `oracle` or empty.
    pub stage: &'static str,
    pub detail: String,
    pub allowances: BTreeSet<&'static str>,
}

impl Outcome {
    fn new(label: &'static str, stage: &'static str, detail: impl Into<String>) -> Outcome {
        Outcome {
            label,
            stage,
            detail: detail.into(),
            allowances: BTreeSet::new(),
        }
    }
}

/// Engine settings for a run.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub query: Duration,
    pub setup: Duration,
    pub diagnostics: bool,
}

fn engine_outcome(error: &DuckDbError) -> Outcome {
    match error.kind {
        ErrorKind::Timeout => Outcome::new("timeout", "execution", error.message.clone()),
        _ => Outcome::new(
            "engine_error",
            "execution",
            kumosql_duckdb::clip(&error.message, 240),
        ),
    }
}

/// Two runs' rows: as lists when the order is part of the answer, else as bags.
fn same_rows(a: &[Vec<Cell>], b: &[Vec<Cell>], ordered: bool) -> bool {
    if ordered || a.len() != b.len() {
        return a == b;
    }
    let mut used = vec![false; b.len()];
    a.iter().all(
        |row| match (0..b.len()).find(|&j| !used[j] && b[j] == *row) {
            Some(j) => {
                used[j] = true;
                true
            }
            None => false,
        },
    )
}

/// The verdict on rows the shipped path returned for translated text, localised when it differs.
pub fn judge(
    db: &DuckDb,
    expected: &RowSet,
    translated: &str,
    actual: &Rows,
    limits: Limits,
) -> Outcome {
    let verdict = compare_rows(expected, actual, Mode::Strict);
    let detail = match &verdict {
        Verdict::Match { allowances } => {
            return Outcome {
                allowances: allowances.clone(),
                ..Outcome::new("agree", "", "")
            };
        }
        Verdict::NotCompared(why) => return Outcome::new("not_compared", "", why.clone()),
        Verdict::ConversionLoss(why) => {
            return Outcome::new("conversion_loss", "decoding", why.clone())
        }
        Verdict::Schema(why) => format!("schema: {why}"),
        Verdict::Rows(why) => format!("rows: {why}"),
    };
    let mut wrong = Outcome::new("wrong", "translation", detail);
    if !limits.diagnostics {
        wrong.stage = "unlocalised";
        return wrong;
    }
    let rerun = |variant| {
        diag::run(
            db,
            translated,
            &actual.columns,
            variant,
            limits.query,
            MAX_ROWS,
        )
    };
    // DuckDB's own text, read by the comparator: an independent decoder of the same run
    if let Ok((rows, truncated)) = rerun(diag::TEXT) {
        if compare(expected, &actual.columns, &rows, truncated, Mode::Text).is_match() {
            wrong.stage = "decoding";
            wrong
                .detail
                .push_str(" [DuckDB's own text agrees: the backend's decoding differs]");
            return wrong;
        }
    }
    // the reproduction must give the shipped rows before a changed configuration is believed
    match rerun(diag::SAME) {
        Ok((rows, _)) if same_rows(&rows, &actual.rows, expected.order == Order::Known) => {}
        Ok(_) => {
            wrong.stage = "unlocalised";
            wrong
                .detail
                .push_str(" [a second run of the same configuration returned other rows]");
            return wrong;
        }
        Err(e) => {
            wrong.stage = "unlocalised";
            wrong
                .detail
                .push_str(&format!(" [reproduction failed: {e}]"));
            return wrong;
        }
    }
    if let Ok((rows, truncated)) = rerun(diag::DRIVER_ZONE) {
        if compare(expected, &actual.columns, &rows, truncated, Mode::Text).is_match() {
            // The reference ran in America/Los_Angeles; BigQuery runs in UTC. Not a counterexample.
            return Outcome::new(
                "oracle_time_zone",
                "oracle",
                format!(
                    "{} [agrees in the driver's America/Los_Angeles zone]",
                    wrong.detail
                ),
            );
        }
    }
    if let Ok((rows, truncated)) = rerun(diag::NO_OPTIMIZER) {
        if compare(expected, &actual.columns, &rows, truncated, Mode::Strict).is_match() {
            wrong.stage = "execution";
            wrong.detail.push_str(
                " [agrees with the optimizer off: optimizer suspected; the default result is kept]",
            );
            return wrong;
        }
    }
    wrong
}

/// Runs translated text on the shipped path and judges it.
pub fn execute(
    db: &DuckDb,
    expectation: &Expectation,
    translated: &str,
    limits: Limits,
) -> Outcome {
    let result = db.run(translated, MAX_ROWS);
    match (expectation, result) {
        (Expectation::Rows(expected), Ok(rows)) => judge(db, expected, translated, &rows, limits),
        (Expectation::Rows(_), Err(e)) => engine_outcome(&e),
        (Expectation::Error { .. }, Ok(rows)) => Outcome::new(
            "missed_error",
            "execution",
            format!(
                "the reference raises an error; DuckDB returned {} rows",
                rows.total_rows
            ),
        ),
        (Expectation::Error { .. }, Err(e)) if e.kind == ErrorKind::Timeout => engine_outcome(&e),
        (Expectation::Error { code }, Err(e)) => Outcome::new(
            "error_raised",
            "execution",
            format!(
                "expected {}; {}",
                code.as_deref().unwrap_or("an error"),
                kumosql_duckdb::clip(&e.message, 200)
            ),
        ),
    }
}

/// The shipped translation of a case, or the refusal.
pub fn translate_case(case: &Case, expectation: &Expectation) -> Result<String, Outcome> {
    translate_sql(&case.sql).map_err(|why| match expectation {
        Expectation::Rows(_) => Outcome::new("refused", "translation", why),
        Expectation::Error { .. } => Outcome::new("error_refused", "translation", why),
    })
}

/// One case's row in the report.
#[derive(Clone, Debug)]
pub struct Record {
    pub id: String,
    pub split: Split,
    pub native_split: Split,
    pub expects_error: bool,
    pub outcome: Outcome,
}

pub fn excluded(reason: String) -> Outcome {
    Outcome::new("excluded", "", reason)
}

/// Scores every case of one file. `cli` is `None` for a translation-only pass (no engine).
pub fn score_file(
    file: &FixtureFile,
    cli: Option<&Path>,
    limits: Limits,
) -> (Vec<Record>, Option<String>) {
    let classes = classify_file(file);
    let (_, mut not_loaded) = load::file_scripts(file);
    let split = SCHEME.assign(&file.stem);
    let native_split = NATIVE_SCHEME.assign(&file.stem);
    let mut problem = None;
    let mut db = None;
    let mut _folder = None;
    let in_scope = file
        .cases
        .iter()
        .zip(&classes)
        .any(|(c, k)| scope(c, k, &not_loaded).is_ok());
    if let (Some(cli), true) = (cli, in_scope) {
        let folder = tempfile::Builder::new()
            .prefix("kumosql-gsql-")
            .tempdir()
            .expect("scratch folder");
        let loaded = load::build_database(cli, folder.path(), file, limits.setup);
        not_loaded = loaded.not_loaded;
        let path = loaded
            .database
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| ":memory:".into());
        match DuckDb::open(&path, Some(cli), limits.query.as_secs_f64()) {
            Ok(d) => db = Some(d),
            Err(e) => problem = Some(format!("{}: {}", file.name, e.message)),
        }
        _folder = Some(folder);
    }
    let mut records = Vec::new();
    for (case, class) in file.cases.iter().zip(&classes) {
        let mut expects_error = false;
        let outcome = match scope(case, class, &not_loaded) {
            Err(reason) => excluded(reason),
            Ok(expectation) => {
                expects_error = matches!(expectation, Expectation::Error { .. });
                match translate_case(case, &expectation) {
                    Err(refusal) => refusal,
                    Ok(text) => match &db {
                        Some(db) => execute(db, &expectation, &text, limits),
                        None => Outcome::new("translated", "", ""),
                    },
                }
            }
        };
        records.push(Record {
            id: case.id.0.clone(),
            split,
            native_split,
            expects_error,
            outcome,
        });
    }
    (records, problem)
}

/// A refusal reason without its specific names, for grouping (`the function X` stays whole).
pub fn refusal_group(detail: &str) -> String {
    kumosql_duckdb::clip(detail, 80)
}

/// Counts by split and outcome, with the overlap sets.
pub fn summary(files: &[FixtureFile], records: &[Record], engine: &Json) -> Json {
    let leaked: BTreeSet<String> = shared_sql_held_out(files, SCHEME)
        .into_keys()
        .map(|k| k.0)
        .collect();
    let mut by_split: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut by_split_without_overlap: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut excluded_by_reason: BTreeMap<String, usize> = BTreeMap::new();
    let mut allowances: BTreeMap<&str, usize> = BTreeMap::new();
    let mut refusals: BTreeMap<String, usize> = BTreeMap::new();
    let mut stages: BTreeMap<String, usize> = BTreeMap::new();
    let mut cross: BTreeMap<String, usize> = BTreeMap::new();
    for r in records {
        let o = &r.outcome;
        if o.label == "excluded" {
            *excluded_by_reason.entry(o.detail.clone()).or_default() += 1;
            continue;
        }
        let key = o.label.to_string();
        *by_split
            .entry(r.split.as_str().into())
            .or_default()
            .entry(key.clone())
            .or_default() += 1;
        *by_split
            .entry(r.split.as_str().into())
            .or_default()
            .entry("in_scope".into())
            .or_default() += 1;
        if !leaked.contains(&r.id) {
            *by_split_without_overlap
                .entry(r.split.as_str().into())
                .or_default()
                .entry(key.clone())
                .or_default() += 1;
            *by_split_without_overlap
                .entry(r.split.as_str().into())
                .or_default()
                .entry("in_scope".into())
                .or_default() += 1;
        }
        for a in &o.allowances {
            *allowances.entry(a).or_default() += 1;
        }
        if o.label == "refused" || o.label == "error_refused" {
            *refusals.entry(refusal_group(&o.detail)).or_default() += 1;
        }
        if !o.stage.is_empty() && o.label != "refused" && o.label != "error_refused" {
            *stages
                .entry(format!("{}:{}", o.label, o.stage))
                .or_default() += 1;
        }
        *cross
            .entry(format!(
                "{}/{}:{}",
                r.split.as_str(),
                r.native_split.as_str(),
                o.label
            ))
            .or_default() += 1;
    }
    let mut tables_not_loaded: BTreeMap<String, usize> = BTreeMap::new();
    for file in files {
        for (_, why) in load::file_scripts(file).1 {
            *tables_not_loaded.entry(why).or_default() += 1;
        }
    }
    let mut top_refusals: Vec<(String, usize)> = refusals.into_iter().collect();
    top_refusals.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    top_refusals.truncate(40);
    let wrong: Vec<Json> = records
        .iter()
        .filter(|r| r.outcome.label != "excluded" && r.outcome.label != "agree" && r.outcome.label != "refused" && r.outcome.label != "error_refused")
        .map(|r| json!({"id": r.id, "split": r.split.as_str(), "native_split": r.native_split.as_str(), "label": r.outcome.label, "stage": r.outcome.stage, "detail": r.outcome.detail}))
        .collect();
    json!({
        "scheme": SCHEME.as_str(),
        "native_scheme": NATIVE_SCHEME.as_str(),
        "engine": engine,
        "cases": records.len(),
        "excluded_by_reason": excluded_by_reason,
        "tables_not_loaded_by_reason": tables_not_loaded,
        "by_split": by_split,
        "by_split_without_cross_split_sql": by_split_without_overlap,
        "cross_split_sql_held_out_cases": leaked,
        "related_files_split_apart": related_files_split_apart(files, SCHEME),
        "by_split_and_native_split": cross,
        "stages": stages,
        "allowances": allowances,
        "top_refusals": top_refusals,
        "not_agreeing": wrong,
    })
}

/// One line per in-scope case: `id`, split, native split, label, stage.
pub fn case_lines(records: &[Record]) -> String {
    let mut out = String::from(
        "# case_id\texpects\texpected_results_split\tconformance_split\toutcome\tstage\n",
    );
    for r in records.iter().filter(|r| r.outcome.label != "excluded") {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            r.id,
            if r.expects_error { "error" } else { "rows" },
            r.split.as_str(),
            r.native_split.as_str(),
            r.outcome.label,
            r.outcome.stage
        ));
    }
    out
}
