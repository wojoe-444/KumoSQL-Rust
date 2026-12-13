//! Scores the evaluator, case by case, against the reference results of the compliance fixtures.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, EvalResult};
use kumosql_googlesql_fixtures::case::PrepareStatement;
use kumosql_googlesql_fixtures::classify::{classify_file, Flag, Reason};
use kumosql_googlesql_fixtures::inventory::{related_files_split_apart, shared_sql_held_out};
use kumosql_googlesql_fixtures::pin::COMPLIANCE_DEFAULT_TIME_ZONE;
use kumosql_googlesql_fixtures::value::Expected;
use kumosql_googlesql_fixtures::value::{RowSet, Value as FV};
use kumosql_googlesql_fixtures::{Case, FixtureFile, Scheme, Split};

use super::compare::{compare, Mode, Verdict};
use super::convert;

/// The split scheme of the archived evaluator benchmark this port continues.
pub const SCHEME: Scheme = Scheme::Conformance;

/// The instant `CURRENT_TIMESTAMP()` reads, so that runs repeat. Cases whose reference result
/// depends on the clock are nondeterministic and outside the scored subset.
pub const NOW_MICROS: i64 = 1_767_225_600_000_000; // 2026-01-01T00:00:00Z

/// The default per-case time limit.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// The system under test: the evaluator, or a deliberately broken wrapper in a negative control.
pub type Engine =
    Arc<dyn Fn(&str, &Database, &EvalOptions) -> Result<EvalResult, EvalFailure> + Send + Sync>;

pub fn evaluator() -> Engine {
    Arc::new(|sql: &str, db: &Database, options: &EvalOptions| evaluate(sql, db, options))
}

/// What happened to one case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The same schema and rows, or an error of the same code.
    Exact {
        error: bool,
        tolerance: bool,
    },
    /// A wrong answer: other columns, types or rows, or rows where an error is expected.
    Disagreement {
        kind: &'static str,
    },
    /// The evaluator raised an analysis or runtime error where rows are expected.
    UnexpectedError,
    /// Both raised an error, with different codes.
    ErrorCodeDiffers,
    /// A documented difference between BigQuery and the GoogleSQL reference, where the
    /// evaluator gave the BigQuery answer. Never counted exact, never hidden: see
    /// [`NULL_ARRAY_ELEMENT`].
    Divergence {
        kind: &'static str,
    },
    /// The evaluator declined (`EvalFailure::Unsupported`).
    Refusal,
    /// The evaluator flagged its rows as depending on an undetermined choice, and they match
    /// when order is ignored. Never counted exact.
    Undetermined,
    Timeout,
    /// The evaluator panicked.
    Crash,
    /// In scope, but the scorer could not build the inputs independently.
    Skipped {
        reason: &'static str,
    },
    /// Outside the scored subset, by the fixture crate's primary reason.
    Excluded {
        reason: Reason,
    },
}

impl Outcome {
    /// A stable label, used in the baseline.
    pub fn label(&self) -> String {
        match self {
            Outcome::Exact { error: true, .. } => "exact_error".into(),
            Outcome::Exact {
                tolerance: true, ..
            } => "exact_ulp".into(),
            Outcome::Exact { .. } => "exact".into(),
            Outcome::Disagreement { kind } => format!("disagreement:{kind}"),
            Outcome::UnexpectedError => "unexpected_error".into(),
            Outcome::ErrorCodeDiffers => "error_code_differs".into(),
            Outcome::Divergence { kind } => format!("divergence:{kind}"),
            Outcome::Refusal => "refusal".into(),
            Outcome::Undetermined => "undetermined".into(),
            Outcome::Timeout => "timeout".into(),
            Outcome::Crash => "crash".into(),
            Outcome::Skipped { reason } => format!("skipped:{reason}"),
            Outcome::Excluded { reason } => format!("excluded:{}", reason.as_str()),
        }
    }

    /// The column it is counted in.
    pub fn class(&self) -> &'static str {
        match self {
            Outcome::Exact { .. } => "exact",
            Outcome::Disagreement { .. } => "disagreement",
            Outcome::UnexpectedError => "unexpected_error",
            Outcome::ErrorCodeDiffers => "error_code_differs",
            Outcome::Divergence { .. } => "divergence",
            Outcome::Refusal => "refusal",
            Outcome::Undetermined => "undetermined",
            Outcome::Timeout => "timeout",
            Outcome::Crash => "crash",
            Outcome::Skipped { .. } => "skipped",
            Outcome::Excluded { .. } => "excluded",
        }
    }

    pub fn is_scored(&self) -> bool {
        !matches!(self, Outcome::Excluded { .. })
    }

    pub fn is_exact(&self) -> bool {
        matches!(self, Outcome::Exact { .. })
    }

    /// A wrong answer: the evaluator claimed something the reference contradicts.
    pub fn is_wrong(&self) -> bool {
        matches!(
            self,
            Outcome::Disagreement { .. }
                | Outcome::UnexpectedError
                | Outcome::ErrorCodeDiffers
                | Outcome::Crash
        )
    }

    /// Listed case by case in the baseline (everything scored that is not a plain exact match).
    pub fn is_listed(&self) -> bool {
        self.is_scored() && !matches!(self.label().as_str(), "exact" | "exact_error")
    }
}

/// The result of one case.
#[derive(Clone, Debug)]
pub struct CaseResult {
    pub id: String,
    pub file: String,
    pub family: String,
    pub split: Split,
    /// Exposure labels: `shared_sql` (the same SQL is in a file of the other split) and
    /// `related_file_split` (a file with the same stem but for a numeric suffix is in the other split).
    pub overlap: Vec<&'static str>,
    pub outcome: Outcome,
    /// Diagnostic text from public fixture data only: the difference, error or refusal message.
    pub detail: String,
}

/// Per-file denominators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSummary {
    pub stem: String,
    pub split: Split,
    pub cases: usize,
    pub scored: usize,
    pub exact: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Run {
    pub files: Vec<FileSummary>,
    pub results: Vec<CaseResult>,
}

/// The file family used in reports: the stem up to its first `_`, after dropping a numeric
/// suffix (`analytic_sum_2` is in `analytic`).
pub fn family(stem: &str) -> String {
    let base = match stem.rsplit_once('_') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    };
    base.split('_').next().unwrap_or(base).to_string()
}

/// Selects cases for a replay: comma-separated case IDs or patterns with `*` (`analytic_*`,
/// `numeric/*`). A pattern without `/` matches file stems.
#[derive(Clone, Debug, Default)]
pub struct Filter(Vec<String>);

impl Filter {
    pub fn parse(text: &str) -> Filter {
        Filter(
            text.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect(),
        )
    }

    pub fn matches(&self, case_id: &str, stem: &str) -> bool {
        self.0.iter().any(|p| {
            if p.contains('/') {
                glob(p, case_id)
            } else {
                glob(p, stem)
            }
        })
    }

    pub fn wants_file(&self, stem: &str) -> bool {
        self.0.iter().any(|p| {
            let file_part = p.split('/').next().unwrap_or(p);
            glob(file_part, stem)
        })
    }
}

fn glob(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, rest)) => {
            let Some(mut tail) = text.strip_prefix(head) else {
                return false;
            };
            if rest.is_empty() {
                return true;
            }
            loop {
                if glob(rest, tail) {
                    return true;
                }
                let mut chars = tail.chars();
                if chars.next().is_none() {
                    return false;
                }
                tail = chars.as_str();
            }
        }
    }
}

pub struct Config {
    pub engine: Engine,
    pub timeout: Duration,
    pub filter: Option<Filter>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            engine: evaluator(),
            timeout: DEFAULT_TIMEOUT,
            filter: None,
        }
    }
}

/// One evaluation's end.
pub enum Ran {
    Done(Result<EvalResult, EvalFailure>),
    Timeout,
    Crash(String),
}

/// Runs the engine on its own thread with a time limit. A timed-out thread is left to finish on
/// its own; it holds only its copies of the inputs.
pub fn run_engine(
    engine: &Engine,
    sql: &str,
    db: &Arc<Database>,
    options: &EvalOptions,
    timeout: Duration,
) -> Ran {
    let (tx, rx) = mpsc::channel();
    let engine = Arc::clone(engine);
    let db = Arc::clone(db);
    let sql = sql.to_string();
    let options = options.clone();
    let spawned = std::thread::Builder::new()
        .name("conformance-case".into())
        .stack_size(256 << 20)
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| engine(&sql, &db, &options)));
            let _ = tx.send(result);
        });
    if let Err(e) = spawned {
        return Ran::Crash(format!("could not start the case thread: {e}"));
    }
    match rx.recv_timeout(timeout) {
        Ok(Ok(result)) => Ran::Done(result),
        Ok(Err(panic)) => Ran::Crash(
            panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "panic".into()),
        ),
        Err(mpsc::RecvTimeoutError::Timeout) => Ran::Timeout,
        Err(mpsc::RecvTimeoutError::Disconnected) => Ran::Crash("the case thread died".into()),
    }
}

/// The evaluator inputs of one file: the tables its preparation blocks print, and the tables that
/// could not be converted, with the reason.
pub struct FileInputs {
    pub db: Arc<Database>,
    /// Lower-cased table name to the reason it could not be built.
    pub refused: BTreeMap<String, String>,
    /// Lower-cased names of the other objects the preparation blocks create (views, constants...).
    /// The fixture crate already flags functions and graphs.
    pub other_objects: BTreeSet<String>,
}

/// `CREATE [OR REPLACE] [TEMP|PUBLIC|PRIVATE ...] <kind> [IF NOT EXISTS] <name>`.
fn created_name(sql: &str) -> Option<String> {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?is)^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:(?:TEMP|TEMPORARY|PUBLIC|PRIVATE)\s+)*(?:MATERIALIZED\s+|RECURSIVE\s+)?\w+\s+(?:IF\s+NOT\s+EXISTS\s+)?([\w.`]+)",
        )
        .expect("valid regex")
    });
    re.captures(sql)
        .map(|c| c[1].trim_matches('`').to_ascii_lowercase())
}

pub fn file_inputs(file: &FixtureFile) -> FileInputs {
    let mut db = Database::new();
    let mut refused = BTreeMap::new();
    static COLLATE: OnceLock<regex::Regex> = OnceLock::new();
    let collate =
        COLLATE.get_or_init(|| regex::Regex::new(r"(?i)\bCOLLATE\b").expect("valid regex"));
    for table in file.tables() {
        let prepare_sql = file
            .prepare
            .iter()
            .find(|p| p.ordinal == table.source)
            .map(|p| p.sql.as_str())
            .unwrap_or("");
        let converted = if collate.is_match(prepare_sql) {
            // The printed rows do not carry a column's collation, so the table cannot be rebuilt.
            Err("the preparation SQL sets a collation, which the printed rows do not carry".into())
        } else {
            table
                .contents
                .as_ref()
                .map_err(|e| format!("unreadable: {e}"))
                .and_then(convert::table)
        };
        match converted {
            Ok(t) => db.add(&table.name, t),
            Err(why) => {
                refused.insert(table.name.to_ascii_lowercase(), why);
            }
        }
    }
    let other_objects = file
        .prepare
        .iter()
        .filter(|p| matches!(p.statement, PrepareStatement::Other { .. }))
        .filter_map(|p| created_name(&p.sql))
        .collect();
    FileInputs {
        db: Arc::new(db),
        refused,
        other_objects,
    }
}

/// Whether the SQL names `name` as a word (case-insensitive), as the fixture crate matches tables.
fn mentions(sql: &str, name: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    sql.match_indices(name).any(|(at, _)| {
        !word(sql[..at].chars().next_back()) && !word(sql[at + name.len()..].chars().next())
    })
}

/// The options the compliance driver would use for the case.
pub fn options_for(case: &Case) -> EvalOptions {
    let mut options = EvalOptions::default()
        .with_time_zone(case.time_zone().unwrap_or(COMPLIANCE_DEFAULT_TIME_ZONE));
    options.now_micros = Some(NOW_MICROS);
    options
}

/// Scores one in-scope case.
pub fn score_case(
    case: &Case,
    flags: &[Flag],
    inputs: &FileInputs,
    config: &Config,
) -> (Outcome, String) {
    if flags
        .iter()
        .any(|f| matches!(f, Flag::UsesPreparedObject { .. }))
    {
        return (
            Outcome::Skipped {
                reason: "uses_prepared_object",
            },
            "reads a function or graph that a preparation block creates".into(),
        );
    }
    if let Some(name) = inputs.other_objects.iter().find(|n| mentions(&case.sql, n)) {
        return (
            Outcome::Skipped {
                reason: "uses_prepared_object",
            },
            format!("reads {name}, which a preparation block creates and the rows do not print"),
        );
    }
    for name in &case.prepared_references {
        if let Some(why) = inputs.refused.get(name) {
            return (
                Outcome::Skipped {
                    reason: "input_unconvertible",
                },
                format!("table {name}: {why}"),
            );
        }
    }
    let Some(expected) = case.expected.parsed() else {
        return (
            Outcome::Skipped {
                reason: "no_expected",
            },
            String::new(),
        );
    };
    let ran = run_engine(
        &config.engine,
        &case.sql,
        &inputs.db,
        &options_for(case),
        config.timeout,
    );
    let result = match ran {
        Ran::Done(result) => result,
        Ran::Timeout => {
            return (
                Outcome::Timeout,
                format!("no answer within {:?}", config.timeout),
            )
        }
        Ran::Crash(message) => return (Outcome::Crash, message),
    };
    judge(expected, result)
}

/// Judges an engine result against the expected output.
pub fn judge(expected: &Expected, result: Result<EvalResult, EvalFailure>) -> (Outcome, String) {
    match (expected, result) {
        (_, Err(EvalFailure::Unsupported(m))) => (Outcome::Refusal, m),
        (Expected::Error { code, message }, Err(failure)) => {
            if failure.code() == code.as_deref() {
                (
                    Outcome::Exact {
                        error: true,
                        tolerance: false,
                    },
                    String::new(),
                )
            } else {
                (
                    Outcome::ErrorCodeDiffers,
                    format!(
                        "expected {}: {message}; got {}",
                        code.as_deref().unwrap_or("(no code)"),
                        failure
                    ),
                )
            }
        }
        (Expected::Error { code, .. }, Ok(rows)) => (
            Outcome::Disagreement {
                kind: "rows_instead_of_error",
            },
            format!(
                "expected error {}, got {} rows",
                code.as_deref().unwrap_or("(no code)"),
                rows.rows.len()
            ),
        ),
        (Expected::Value { .. }, Err(EvalFailure::RuntimeError(m)))
            if m.starts_with(NULL_ARRAY_ELEMENT)
                && expected.rows().is_some_and(|r| has_null_array_element(&r)) =>
        {
            (
                Outcome::Divergence {
                    kind: "null_array_element",
                },
                m,
            )
        }
        (Expected::Value { .. }, Err(failure)) => (Outcome::UnexpectedError, failure.to_string()),
        (Expected::Value { .. }, Ok(actual)) => {
            let Some(rows) = expected.rows() else {
                return (
                    Outcome::Skipped {
                        reason: "no_expected",
                    },
                    String::new(),
                );
            };
            let strict = compare(&rows, &actual, Mode::Strict);
            if !actual.deterministic {
                let loose = compare(&rows, &actual, Mode::IgnoreOrder);
                return if loose.is_equal() {
                    (
                        Outcome::Undetermined,
                        format!("evaluator flagged: {}", actual.reasons.join("; ")),
                    )
                } else {
                    disagreement(loose)
                };
            }
            match strict {
                Verdict::Equal { tolerance, .. } => (
                    Outcome::Exact {
                        error: false,
                        tolerance,
                    },
                    String::new(),
                ),
                other => disagreement(other),
            }
        }
        (Expected::Script { .. }, _) => (
            Outcome::Skipped {
                reason: "no_expected",
            },
            String::new(),
        ),
    }
}

/// The evaluator's BigQuery error for a result array that holds a NULL element. The GoogleSQL
/// reference returns such arrays; BigQuery refuses to write them. The divergence applies only when
/// the evaluator raises exactly this error and the expected rows really hold such an array.
pub const NULL_ARRAY_ELEMENT: &str = "Array cannot have a null element";

/// Whether a result holds an array with a NULL element, at any depth.
pub fn has_null_array_element(rows: &RowSet) -> bool {
    let mut found = false;
    for row in &rows.rows {
        for v in row {
            v.walk(&mut |x| {
                if let FV::Array(a) = x {
                    found |= a.elements.iter().any(FV::is_null);
                }
            });
        }
    }
    found
}

fn disagreement(v: Verdict) -> (Outcome, String) {
    match v {
        Verdict::Differ { kind, detail } => (
            Outcome::Disagreement {
                kind: kind.as_str(),
            },
            detail,
        ),
        Verdict::Equal { .. } => unreachable!("only called on a difference"),
    }
}

/// Scores every case of the files. Out-of-scope cases are kept with their reason, so every case is
/// in exactly one denominator.
pub fn score_files(files: &[FixtureFile], config: &Config) -> Run {
    let shared: BTreeSet<String> = shared_sql_held_out(files, SCHEME)
        .into_keys()
        .map(|id| id.0)
        .collect();
    let related: BTreeSet<String> = related_files_split_apart(files, SCHEME)
        .into_iter()
        .flat_map(|(a, b)| [a, b])
        // The pairs are file names (`x.test`); cases carry stems.
        .map(|name| name.strip_suffix(".test").unwrap_or(&name).to_string())
        .collect();
    let mut run = Run::default();
    for file in files {
        if let Some(filter) = &config.filter {
            if !filter.wants_file(&file.stem) {
                continue;
            }
        }
        let split = SCHEME.assign(&file.stem);
        let classes = classify_file(file);
        let inputs = file_inputs(file);
        let mut summary = FileSummary {
            stem: file.stem.clone(),
            split,
            cases: 0,
            scored: 0,
            exact: 0,
        };
        for (case, class) in file.cases.iter().zip(classes) {
            if let Some(filter) = &config.filter {
                if !filter.matches(&case.id.0, &file.stem) {
                    continue;
                }
            }
            let (outcome, detail) = if class.reason.is_eligible() {
                score_case(case, &class.flags, &inputs, config)
            } else {
                (
                    Outcome::Excluded {
                        reason: class.reason,
                    },
                    String::new(),
                )
            };
            let mut overlap = Vec::new();
            if shared.contains(&case.id.0) {
                overlap.push("shared_sql");
            }
            if related.contains(&file.stem) {
                overlap.push("related_file_split");
            }
            summary.cases += 1;
            summary.scored += usize::from(outcome.is_scored());
            summary.exact += usize::from(outcome.is_exact());
            run.results.push(CaseResult {
                id: case.id.0.clone(),
                file: file.stem.clone(),
                family: family(&file.stem),
                split,
                overlap,
                outcome,
                detail,
            });
        }
        run.files.push(summary);
    }
    run
}
