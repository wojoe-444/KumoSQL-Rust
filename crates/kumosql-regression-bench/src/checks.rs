//! Checks shared by the families: a panic guard, parse / format / type checks, and the rewrite
//! pipeline judged structurally (text sources) or by execution (sources with data).

use std::panic::{catch_unwind, AssertUnwindSafe};

use kumosql_eval::{evaluate, results_equal, Database, EvalFailure, EvalOptions, EvalResult};
use kumosql_rewrite::{apply_rules, canonical_rule_order, layout_only_change};
use kumosql_sql::FormatPreferences;
use kumosql_types::{infer_query, TypeCatalog};

use crate::report::{Evidence, Outcome};

/// The outcome, evidence and detail of one check, before it is attached to a case.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub check: String,
    pub evidence: Evidence,
    pub outcome: Outcome,
    pub detail: String,
    /// For a rewrite that changed the text: `layout` or `semantic`.
    pub change: Option<&'static str>,
}

impl Verdict {
    pub fn new(
        check: impl Into<String>,
        evidence: Evidence,
        outcome: Outcome,
        detail: impl Into<String>,
    ) -> Verdict {
        Verdict {
            check: check.into(),
            evidence,
            outcome,
            detail: detail.into(),
            change: None,
        }
    }

    /// Mark the kind of change a rewrite made.
    pub fn with_change(mut self, change: &'static str) -> Verdict {
        self.change = Some(change);
        self
    }
}

/// Run `f`, turning a panic into its message.
pub fn guard<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "panic".into())
    })
}

/// Run a check that cannot panic its way out: a panic becomes [`Outcome::Crash`].
pub fn guarded(check: &str, evidence: Evidence, f: impl FnOnce() -> Verdict) -> Verdict {
    guard(f).unwrap_or_else(|message| {
        Verdict::new(
            check,
            evidence,
            Outcome::Crash,
            format!("panic: {}", first_line(&message)),
        )
    })
}

pub fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    let mut out: String = line.chars().take(160).collect();
    if line.chars().count() > 160 {
        out.push('…');
    }
    out
}

/// What a source's validity is presumed to be when KumoSQL refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// It ran on BigQuery or compiled in Dataform: a refusal is [`Outcome::Unsupported`].
    GoogleSql,
    /// It was written for another engine: a refusal is [`Outcome::ForeignDialect`].
    Foreign,
}

impl Provenance {
    pub fn refusal(self) -> Outcome {
        match self {
            Provenance::GoogleSql => Outcome::Unsupported,
            Provenance::Foreign => Outcome::ForeignDialect,
        }
    }
}

/// `parse`: the statement parser reads the text (SQLX included).
pub fn parse_check(sql: &str, provenance: Provenance) -> Verdict {
    guarded(
        "parse",
        Evidence::Structural,
        || match kumosql_sql::parse_statements(sql) {
            Ok(statements) => Verdict::new(
                "parse",
                Evidence::Structural,
                Outcome::Pass,
                format!("{} statements", statements.len()),
            ),
            Err(e) => Verdict::new(
                "parse",
                Evidence::Structural,
                provenance.refusal(),
                first_line(&e.to_string()),
            ),
        },
    )
}

/// `format_reparse`: formatting succeeds, the output parses into as many statements, a second format
/// changes nothing, and Dataform expressions and backticked names survive.
pub fn format_check(sql: &str, provenance: Provenance) -> Verdict {
    const CHECK: &str = "format_reparse";
    guarded(CHECK, Evidence::Structural, || {
        let prefs = FormatPreferences::default();
        let formatted = match kumosql_sql::format_sql(sql, &prefs) {
            Ok(f) => f,
            Err(e) => {
                return Verdict::new(
                    CHECK,
                    Evidence::Structural,
                    provenance.refusal(),
                    first_line(&e.to_string()),
                )
            }
        };
        if let Some(problem) = preserved(sql, &formatted, false) {
            return Verdict::new(CHECK, Evidence::Structural, Outcome::Wrong, problem);
        }
        match (
            kumosql_sql::parse_statements(sql),
            kumosql_sql::parse_statements(&formatted),
        ) {
            (Ok(a), Ok(b)) if a.len() != b.len() => {
                return Verdict::new(
                    CHECK,
                    Evidence::Structural,
                    Outcome::Wrong,
                    format!("{} statements became {}", a.len(), b.len()),
                )
            }
            (Ok(_), Err(e)) => {
                return Verdict::new(
                    CHECK,
                    Evidence::Structural,
                    Outcome::Wrong,
                    format!(
                        "formatted text no longer parses: {}",
                        first_line(&e.to_string())
                    ),
                )
            }
            _ => {}
        }
        match kumosql_sql::format_sql(&formatted, &prefs) {
            Ok(again) if again == formatted => Verdict::new(
                CHECK,
                Evidence::Structural,
                Outcome::Pass,
                if formatted == sql {
                    "unchanged"
                } else {
                    "stable"
                },
            ),
            Ok(_) => Verdict::new(
                CHECK,
                Evidence::Structural,
                Outcome::Wrong,
                "a second format changes the text",
            ),
            Err(e) => Verdict::new(
                CHECK,
                Evidence::Structural,
                Outcome::Wrong,
                format!(
                    "formatted text cannot be formatted: {}",
                    first_line(&e.to_string())
                ),
            ),
        }
    })
}

/// `types`: static type inference with no catalog gives output columns. With no schema this is the
/// shape of the result, not its types; sources' columns are unknown.
pub fn types_check(sql: &str, provenance: Provenance) -> Verdict {
    guarded("types", Evidence::Structural, || {
        let result = infer_query(sql, &TypeCatalog::new());
        match (&result.error, &result.columns) {
            (None, Some(columns)) => Verdict::new(
                "types",
                Evidence::Structural,
                Outcome::Pass,
                format!("{} columns", columns.len()),
            ),
            (Some(e), _) if e.contains("not a query") => Verdict::new(
                "types",
                Evidence::Structural,
                Outcome::Excluded,
                "not a query",
            ),
            (e, _) => Verdict::new(
                "types",
                Evidence::Structural,
                provenance.refusal(),
                first_line(e.as_deref().unwrap_or("no columns")),
            ),
        }
    })
}

/// Text fragments a rewrite or format must not alter: `${...}` Dataform expressions (each kept,
/// unless `allow_drop`) and backticked names (none new or respelled).
pub fn preserved(before: &str, after: &str, allow_drop: bool) -> Option<String> {
    let a = templates(before);
    let b = templates(after);
    if !allow_drop && a != b {
        return Some(format!(
            "Dataform expressions changed ({} before, {} after)",
            a.len(),
            b.len()
        ));
    }
    if b.iter().any(|t| !a.contains(t)) {
        return Some("a Dataform expression was respelled".into());
    }
    let names = backticked(before);
    if let Some(new) = backticked(after).into_iter().find(|n| !names.contains(n)) {
        return Some(format!(
            "backticked name {} is not in the input",
            new.chars().take(40).collect::<String>()
        ));
    }
    None
}

/// `${...}` expressions, sorted, with balanced braces.
pub fn templates(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            let mut depth = 0usize;
            let mut j = i + 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            let end = (j + 1).min(bytes.len());
            out.push(String::from_utf8_lossy(&bytes[i..end]).into_owned());
            i = end;
        } else {
            i += 1;
        }
    }
    out.sort();
    out
}

/// `` `...` `` names outside `${...}` expressions (whose JavaScript template literals also use
/// backticks).
pub fn backticked(text: &str) -> Vec<String> {
    let mut stripped = text.to_string();
    for t in templates(text) {
        stripped = stripped.replacen(&t, " ", 1);
    }
    let mut out = Vec::new();
    let mut rest = stripped.as_str();
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        match after.find('`') {
            Some(end) => {
                out.push(after[..end].to_string());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out
}

/// What the canonical rewrite pipeline did.
#[derive(Debug, Clone)]
pub struct Rewritten {
    pub sql: String,
    pub changed: bool,
    pub layout_only: bool,
    pub trusted: bool,
    pub status: String,
    pub rule_failures: Vec<String>,
}

/// Run every built-in rule in canonical order on `sql`.
pub fn rewrite(sql: &str) -> Result<Rewritten, String> {
    let result = apply_rules(&canonical_rule_order(), sql).map_err(|e| e.to_string())?;
    let changed = result.sql != sql;
    let rule_failures = result
        .steps
        .iter()
        .filter(|s| !s.rule_success)
        .map(|s| s.rule.clone())
        .collect();
    Ok(Rewritten {
        layout_only: changed && layout_only_change(sql, &result.sql),
        changed,
        trusted: result.verification.trusted(),
        status: if result.verification.trusted() {
            format!("{:?}", result.verification.status).to_lowercase()
        } else {
            // Report stable reason codes without copying any SQL into the log.
            format!(
                "{} {}",
                format!("{:?}", result.verification.status).to_lowercase(),
                serde_json::json!(result.verification.admission.summary().reasons)
            )
        },
        sql: result.sql,
        rule_failures,
    })
}

/// `rewrite` for sources with no data: a trusted change must keep the text parseable and keep every
/// Dataform expression and backticked name. The verdict is the verifier's (proof), judged structurally.
pub fn rewrite_structural_check(sql: &str) -> Verdict {
    const CHECK: &str = "rewrite";
    guarded(CHECK, Evidence::Proof, || {
        let r = match rewrite(sql) {
            Ok(r) => r,
            Err(e) => {
                return Verdict::new(CHECK, Evidence::Proof, Outcome::Declined, first_line(&e))
            }
        };
        if !r.changed {
            return Verdict::new(CHECK, Evidence::Proof, Outcome::Declined, "unchanged");
        }
        let broken = preserved(sql, &r.sql, true).or_else(|| {
            match (
                kumosql_sql::parse_statements(sql),
                kumosql_sql::parse_statements(&r.sql),
            ) {
                (Ok(_), Err(e)) => Some(format!(
                    "rewritten text no longer parses: {}",
                    first_line(&e.to_string())
                )),
                _ => None,
            }
        });
        let kind = if r.layout_only { "layout" } else { "semantic" };
        let verdict = match (r.trusted, broken) {
            (true, Some(problem)) => Verdict::new(
                CHECK,
                Evidence::Proof,
                Outcome::UnsafeAcceptance,
                format!("{} trusted ({kind}): {problem}", r.status),
            ),
            (true, None) => Verdict::new(
                CHECK,
                Evidence::Proof,
                Outcome::Handled,
                format!("{} ({kind})", r.status),
            ),
            (false, problem) => Verdict::new(
                CHECK,
                Evidence::Proof,
                Outcome::Declined,
                format!(
                    "{} ({kind}){}{}",
                    r.status,
                    if r.rule_failures.is_empty() {
                        String::new()
                    } else {
                        format!(", rule failures: {}", r.rule_failures.join(" "))
                    },
                    problem
                        .map(|p| format!(", caught: {p}"))
                        .unwrap_or_default()
                ),
            ),
        };
        verdict.with_change(kind)
    })
}

/// Evaluate with the in-memory evaluator, a panic becoming an error message.
pub fn run_eval(sql: &str, db: &Database) -> Result<Result<EvalResult, EvalFailure>, String> {
    guard(|| evaluate(sql, db, &EvalOptions::default()))
}

/// Adapted variants that give the cleanup rules work without changing the result as a bag
/// (the archived harness's set). `None` when the variant does not apply to `sql`.
pub fn variants(sql: &str) -> Vec<(&'static str, Option<String>)> {
    let body = sql.trim().trim_end_matches(';').trim();
    let starts_with_with = body
        .get(..4)
        .is_some_and(|w| w.eq_ignore_ascii_case("with"));
    vec![
        ("original", Some(body.to_string())),
        (
            "subquery",
            Some(format!("SELECT * FROM ({body}) AS kumo_bench_sub")),
        ),
        (
            "cte",
            Some(format!(
                "WITH kumo_bench_cte AS ({body}) SELECT * FROM kumo_bench_cte"
            )),
        ),
        (
            "unused_cte",
            (!starts_with_with)
                .then(|| format!("WITH kumo_bench_unused AS (SELECT 1 AS x) {body}")),
        ),
        (
            "trivial_predicate",
            Some(format!(
                "SELECT * FROM ({body}) AS kumo_bench_sub WHERE 1 = 1 AND (TRUE)"
            )),
        ),
    ]
}

/// `rewrite_exec:<variant>`: rewrite the variant, and when the text changed run both on `db`.
/// The expectation is the variant's own result, which the rewrite under test cannot influence.
/// `control` is the original query's result; a variant whose result differs from it is excluded.
pub fn rewrite_executed_check(
    variant: &str,
    sql: &str,
    db: &Database,
    control: &EvalResult,
) -> Verdict {
    let check = format!("rewrite_exec:{variant}");
    let evidence = Evidence::Executed;
    guarded(&check.clone(), evidence, || {
        let before = match run_eval(sql, db) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return Verdict::new(
                    &check,
                    evidence,
                    Outcome::Excluded,
                    format!("variant does not evaluate: {}", first_line(&e.to_string())),
                )
            }
            Err(p) => {
                return Verdict::new(
                    &check,
                    evidence,
                    Outcome::Crash,
                    format!("evaluator panic: {}", first_line(&p)),
                )
            }
        };
        if !kumosql_eval::results_bag_equal(&before, control) {
            return Verdict::new(
                &check,
                evidence,
                Outcome::Excluded,
                "variant result differs from the original's",
            );
        }
        let r = match rewrite(sql) {
            Ok(r) => r,
            Err(e) => return Verdict::new(&check, evidence, Outcome::Declined, first_line(&e)),
        };
        if !r.changed {
            return Verdict::new(&check, evidence, Outcome::Declined, "unchanged");
        }
        let kind = if r.layout_only { "layout" } else { "semantic" };
        let after = match run_eval(&r.sql, db) {
            Ok(result) => result,
            Err(p) => {
                return Verdict::new(
                    &check,
                    evidence,
                    Outcome::Crash,
                    format!("evaluator panic on the rewrite: {}", first_line(&p)),
                )
            }
        };
        let same = matches!(&after, Ok(a) if results_equal(a, &before)
            || (!before.deterministic && kumosql_eval::results_bag_equal(a, &before)));
        let difference = if same {
            None
        } else {
            Some(match &after {
                Ok(a) => format!(
                    "result differs: {} before, {} after",
                    crate::values::shape(&before),
                    crate::values::shape(a)
                ),
                Err(e) => format!(
                    "rewrite no longer evaluates: {}",
                    first_line(&e.to_string())
                ),
            })
        };
        let verdict = match (r.trusted, difference) {
            (true, None) => Verdict::new(
                &check,
                evidence,
                Outcome::Handled,
                format!("{} ({kind}), same result", r.status),
            ),
            (true, Some(d)) => Verdict::new(
                &check,
                evidence,
                Outcome::UnsafeAcceptance,
                format!("{} ({kind}): {d}", r.status),
            ),
            (false, d) => Verdict::new(
                &check,
                evidence,
                Outcome::Declined,
                format!(
                    "{} ({kind}){}",
                    r.status,
                    d.map(|d| format!(", caught: {d}")).unwrap_or_default()
                ),
            ),
        };
        verdict.with_change(kind)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_and_backticks_are_found() {
        let sql = "select * from ${ref({schema: x, name: \"a\"})} join `p.d.t` on ${when(incremental(), `b`)}";
        assert_eq!(templates(sql).len(), 2);
        assert!(backticked("from `p.d.t` x").contains(&"p.d.t".to_string()));
        assert!(preserved("select 1 from `a`", "select 1 from `b`", false).is_some());
        assert_eq!(preserved("select ${x}", "select ${x}", false), None);
    }

    #[test]
    fn a_panic_is_a_crash() {
        let v = guarded("parse", Evidence::Structural, || panic!("boom"));
        assert_eq!(v.outcome, Outcome::Crash);
        assert!(v.detail.contains("boom"));
    }
}
