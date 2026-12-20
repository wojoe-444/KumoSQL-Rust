//! The opt-in Z3 backend (`kumosql_prover::z3`).
//!
//! The first group of tests runs a stand-in for Z3 and needs nothing installed: it checks what the
//! backend reports when Z3 is missing, wrong, failing, slow or lying about its controls, and that a
//! proof is only ever built from `unsat` answers.
//!
//! The second group runs the **real** `z3` executable (from `KUMOSQL_Z3` or `PATH`). Those tests
//! skip with a message when no Z3 is installed, so a plain `cargo test` works everywhere; set
//! `KUMOSQL_REQUIRE_Z3=1` to make a missing Z3 a failure (that is how the result is verified).

use std::path::{Path, PathBuf};
use std::time::Duration;

use kumosql_prover::sqlsolver::SqlSolverSchema;
use kumosql_prover::z3::{
    locate_z3, locate_z3_in, prove_equivalent_z3, Z3Output, Z3Process, Z3Runner, Z3_ENV,
};
use kumosql_prover::{SmtEquivalenceResult, SmtStatus};

const SCHEMA: &str = r#"{"proj.ds.t": [["a","INT64"],["b","INT64"],["c","INT64"],["s","STRING"],["f","BOOL"],["d","FLOAT64"]],
                          "proj.ds.u": [["a","INT64"],["k","INT64"]]}"#;

fn schema() -> SqlSolverSchema {
    SqlSolverSchema::from_json(SCHEMA).unwrap()
}

// ----------------------------------------------------------------------------- stand-in Z3

/// Answers a fixed script of replies instead of running anything.
struct Scripted {
    version: Result<String, String>,
    output: Result<Z3Output, String>,
}

impl Z3Runner for Scripted {
    fn version(&self, _exe: &Path, _: Duration) -> Result<Option<String>, String> {
        self.version.clone().map(Some)
    }
    fn run(&self, _exe: &Path, _script: &str, _timeout: Duration) -> Result<Z3Output, String> {
        self.output.clone()
    }
}

fn scripted(output: &str) -> Scripted {
    Scripted {
        version: Ok("Z3 version 0.0.0 - stand-in".into()),
        output: Ok(Z3Output::Completed(output.to_string())),
    }
}

const L: &str = "SELECT a FROM proj.ds.t WHERE a > 1 AND b < 2";
const R: &str = "SELECT a FROM proj.ds.t WHERE b < 2 AND a > 1";

fn with(runner: &dyn Z3Runner, left: &str, right: &str) -> SmtEquivalenceResult {
    prove_equivalent_z3(
        left,
        right,
        Some(&schema()),
        Duration::from_secs(5),
        runner,
        Some(Path::new("z3-stand-in")),
    )
}

#[test]
fn a_missing_runtime_is_reported_not_replaced_by_another_prover() {
    // nothing named, nothing on PATH
    let why = locate_z3_in(None, Some("".into())).unwrap_err();
    assert!(why.starts_with("no z3 executable found"), "{why}");
    assert!(why.contains(Z3_ENV));
    // a named path that is not a file is an error, not a fall back to PATH
    let why = locate_z3_in(Some("this/is/not/a/file/z3".into()), None).unwrap_err();
    assert!(why.contains("which is not a file"), "{why}");
    // the prover reports it, and does not run the constraint prover instead
    struct Missing;
    impl Z3Runner for Missing {
        fn version(&self, exe: &Path, _: Duration) -> Result<Option<String>, String> {
            Err(format!("could not start {}: not found", exe.display()))
        }
        fn run(&self, _: &Path, _: &str, _: Duration) -> Result<Z3Output, String> {
            panic!("nothing to run")
        }
    }
    let result = with(&Missing, L, R);
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(
        result.reason.starts_with("Z3 unavailable: "),
        "{}",
        result.reason
    );
    assert!(result.method.is_none());
    assert!(result.assumptions.is_empty());
    // the constraint prover would have proven this pair; the z3 backend must not
    assert!(!result.proven());
    // Use an encodable pair so the missing executable is the only failure.
    let result = prove_equivalent_z3(
        L,
        R,
        Some(&schema()),
        Duration::from_secs(5),
        &Z3Process,
        Some(Path::new("this/is/not/a/file/z3")),
    );
    assert!(
        result.reason.starts_with("Z3 unavailable: "),
        "{}",
        result.reason
    );
}

#[test]
fn something_that_is_not_z3_is_unavailable() {
    let runner = Scripted {
        version: Err("z3-stand-in is not Z3 (--version printed: hello)".into()),
        output: Ok(Z3Output::Completed("kumo:domain\nsat\n".into())),
    };
    let result = with(&runner, L, R);
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(
        result.reason.starts_with("Z3 unavailable: "),
        "{}",
        result.reason
    );
}

const ALL_UNSAT: &str = "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nunsat\n";

#[test]
fn a_proof_needs_the_controls_and_unsat_on_the_rows_check() {
    let result = with(&scripted(ALL_UNSAT), L, R);
    assert_eq!(result.status, SmtStatus::Proven, "{}", result.reason);
    assert_eq!(result.method.as_deref(), Some("z3"));
    assert!(result.diagnostics[0].starts_with("Z3 version 0.0.0"));
    assert!(result
        .assumptions
        .iter()
        .any(|a| a.contains("bag semantics")));
    // no arithmetic and no strings: neither of those assumptions is listed
    assert!(!result.assumptions.iter().any(|a| a.contains("overflow")));

    // a Z3 that says unsat to everything fails its control
    let liar = "kumo:domain\nunsat\nkumo:control\nunsat\nkumo:rows\nunsat\n";
    let result = with(&scripted(liar), L, R);
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(
        result.reason.contains("sanity controls"),
        "{}",
        result.reason
    );
    let liar = "kumo:domain\nsat\nkumo:control\nsat\nkumo:rows\nunsat\n";
    assert_eq!(with(&scripted(liar), L, R).status, SmtStatus::Unknown);
}

#[test]
fn sat_unknown_garbage_and_errors_are_never_proofs() {
    for output in [
        "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nsat\n",
        "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nunknown\n",
        "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\ntimeout\n",
        "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nbanana\n",
        "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nunsat\nextra\n",
        "kumo:domain\nsat\nkumo:control\nunsat\n",
        "",
        "unsat\nunsat\nunsat\n",
        "(error \"line 3 column 5: unknown constant\")\nkumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nunsat\n",
    ] {
        let result = with(&scripted(output), L, R);
        assert_eq!(result.status, SmtStatus::Unknown, "{output:?}");
        assert!(result.method.is_none(), "{output:?}");
        assert!(result.assumptions.is_empty(), "{output:?}");
    }
}

#[test]
fn a_killed_run_is_a_timeout_not_a_proof() {
    let runner = Scripted {
        version: Ok("Z3 version 0.0.0".into()),
        output: Ok(Z3Output::TimedOut),
    };
    let result = with(&runner, L, R);
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(result.timed_out);
    assert!(
        kumosql_prover::deadline::is_timeout_reason(&result.reason),
        "{}",
        result.reason
    );
    // a failure to start is a failure, not a proof either
    let runner = Scripted {
        version: Ok("Z3 version 0.0.0".into()),
        output: Err("could not start z3".into()),
    };
    let result = with(&runner, L, R);
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(result.reason.starts_with("Z3 failed: "));
}

#[test]
fn what_is_outside_the_fragment_never_reaches_z3() {
    struct Forbidden;
    impl Z3Runner for Forbidden {
        fn version(&self, _: &Path, _: Duration) -> Result<Option<String>, String> {
            panic!("rejected inputs must not start Z3")
        }
        fn run(&self, _: &Path, _: &str, _: Duration) -> Result<Z3Output, String> {
            panic!("the script must not be sent to Z3")
        }
    }
    let s = "FROM proj.ds.t";
    for (left, right, why) in [
        (
            format!("SELECT t.missing AS a {s} AS t"),
            format!("SELECT a {s}"),
            "not in the schema",
        ),
        (
            format!("SELECT SUM(a) {s}"),
            format!("SELECT SUM(a) {s}"),
            "function SUM is not encoded",
        ),
        (
            format!("SELECT DISTINCT a {s}"),
            format!("SELECT DISTINCT a {s}"),
            "DISTINCT",
        ),
        (
            format!("SELECT a {s} GROUP BY a"),
            format!("SELECT a {s} GROUP BY a"),
            "GROUP BY",
        ),
        (
            format!("SELECT a {s} ORDER BY a"),
            format!("SELECT a {s} ORDER BY a"),
            "ORDER BY",
        ),
        (
            format!("SELECT a {s} LIMIT 1"),
            format!("SELECT a {s} LIMIT 1"),
            "LIMIT",
        ),
        (
            format!("SELECT a / 2 AS x {s}"),
            format!("SELECT a / 2 AS x {s}"),
            "operator /",
        ),
        (
            format!("SELECT CAST(a AS STRING) AS x {s}"),
            format!("SELECT CAST(a AS STRING) AS x {s}"),
            "CAST",
        ),
        (
            format!("SELECT d + d AS x {s}"),
            format!("SELECT d + d AS x {s}"),
            "FLOAT64 column",
        ),
        (
            format!("SELECT a {s} WHERE d > 1"),
            format!("SELECT a {s} WHERE d > 1"),
            "FLOAT64 column",
        ),
        (
            // BigQuery folds `-` into an integer literal only when the literal is not
            // parenthesized: `(9223372036854775808)` is an invalid INT64 literal on its own.
            format!("SELECT -(9223372036854775808) AS x {s}"),
            format!("SELECT -9223372036854775808 AS x {s}"),
            "outside INT64",
        ),
        (
            format!("SELECT a + 1.5 AS x {s}"),
            format!("SELECT a + 1.5 AS x {s}"),
            "FLOAT64 and NUMERIC literals",
        ),
        (
            format!("SELECT UPPER(s) AS x {s}"),
            format!("SELECT UPPER(s) AS x {s}"),
            "function UPPER",
        ),
        (
            format!("SELECT RAND() AS x {s}"),
            format!("SELECT RAND() AS x {s}"),
            "function RAND",
        ),
        (
            format!("SELECT a {s} WHERE a = 'x'"),
            format!("SELECT a {s} WHERE a = 'x'"),
            "operand types INT64 and STRING",
        ),
        (
            format!("SELECT a {s} WHERE s = 1"),
            format!("SELECT a {s} WHERE s = 1"),
            "operand types STRING and INT64",
        ),
        (
            format!("SELECT a {s} WHERE a"),
            format!("SELECT a {s} WHERE a"),
            "expected BOOL",
        ),
        (
            format!("SELECT a {s} WHERE a IN (SELECT a {s})"),
            format!("SELECT a {s} WHERE a IN (SELECT a {s})"),
            "subqueries",
        ),
        (
            "SELECT t.a FROM proj.ds.t AS t LEFT JOIN proj.ds.u AS u ON t.a = u.a".to_string(),
            "SELECT t.a FROM proj.ds.t AS t LEFT JOIN proj.ds.u AS u ON t.a = u.a".to_string(),
            "INNER and CROSS joins",
        ),
        (
            format!("SELECT a {s}"),
            "SELECT a FROM proj.ds.u".to_string(),
            "different tables",
        ),
        (
            format!("SELECT a {s}"),
            format!("SELECT a, b {s}"),
            "1 and 2 columns",
        ),
        (
            format!("SELECT a AS x {s}"),
            format!("SELECT a AS y {s}"),
            "named x on the left and y on the right",
        ),
        (
            format!("SELECT a + 0 {s}"),
            format!("SELECT a {s}"),
            "(unnamed) on the left and a on the right",
        ),
        (
            format!("SELECT a {s}"),
            format!("SELECT s AS a {s}"),
            "type INT64 on the left and STRING",
        ),
        (
            format!("SELECT a {s} WHERE nope = 1"),
            format!("SELECT a {s} WHERE nope = 1"),
            "not in the schema",
        ),
        (
            "SELECT a FROM proj.ds.missing".to_string(),
            "SELECT a FROM proj.ds.missing".to_string(),
            "not in the schema",
        ),
        (
            format!("SELECT NULL AS x {s}"),
            format!("SELECT NULL AS x {s}"),
            "bare NULL",
        ),
        (
            "SELEC".to_string(),
            format!("SELECT a {s}"),
            "does not parse",
        ),
    ] {
        let result = with(&Forbidden, &left, &right);
        assert_eq!(result.status, SmtStatus::Unknown, "{left} / {right}");
        assert!(
            result.reason.contains(why),
            "{left} / {right}: wanted {why:?} in {:?}",
            result.reason
        );
        assert!(result.method.is_none());
    }
}

#[test]
fn queries_without_a_schema_only_move_opaque_values() {
    struct Forbidden;
    impl Z3Runner for Forbidden {
        fn version(&self, _: &Path, _: Duration) -> Result<Option<String>, String> {
            Ok(Some("Z3 version 0.0.0".into()))
        }
        fn run(&self, _: &Path, _: &str, _: Duration) -> Result<Z3Output, String> {
            panic!("the script must not be sent to Z3")
        }
    }
    for sql in [
        "SELECT a + b AS x FROM t",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a = 'x'",
        "SELECT * FROM t",
    ] {
        let result = prove_equivalent_z3(
            sql,
            sql,
            None,
            Duration::from_secs(5),
            &Forbidden,
            Some(Path::new("z3")),
        );
        assert_eq!(result.status, SmtStatus::Unknown, "{sql}");
        assert!(
            result.reason.starts_with("cannot encode for Z3: "),
            "{}",
            result.reason
        );
    }
    let distinct_tables = prove_equivalent_z3(
        "SELECT a FROM proj.ds.T",
        "SELECT a FROM proj.ds.t",
        None,
        Duration::from_secs(5),
        &Forbidden,
        Some(Path::new("z3")),
    );
    assert!(
        distinct_tables.reason.contains("different tables"),
        "{}",
        distinct_tables.reason
    );
    assert!(!distinct_tables.proven());
}

// ----------------------------------------------------------------------------- the real Z3

fn real_z3() -> Option<PathBuf> {
    match locate_z3() {
        Ok(path) => Some(path),
        Err(why) => {
            assert!(
                std::env::var_os("KUMOSQL_REQUIRE_Z3").is_none(),
                "KUMOSQL_REQUIRE_Z3 is set but there is no Z3: {why}"
            );
            eprintln!("skipping: {why}");
            None
        }
    }
}

fn real(left: &str, right: &str) -> SmtEquivalenceResult {
    let exe = real_z3().expect("checked by the caller");
    prove_equivalent_z3(
        left,
        right,
        Some(&schema()),
        Duration::from_secs(60),
        &Z3Process,
        Some(&exe),
    )
}

#[track_caller]
fn assert_proven(left: &str, right: &str) -> SmtEquivalenceResult {
    let result = real(left, right);
    assert_eq!(
        result.status,
        SmtStatus::Proven,
        "{left}\n{right}\n{}\n{:?}",
        result.reason,
        result.diagnostics
    );
    assert_eq!(result.method.as_deref(), Some("z3"));
    assert!(
        result.diagnostics[0].starts_with("Z3 version"),
        "{:?}",
        result.diagnostics
    );
    result
}

#[track_caller]
fn assert_not_proven(left: &str, right: &str, reason_has: &str) -> SmtEquivalenceResult {
    let result = real(left, right);
    assert_eq!(
        result.status,
        SmtStatus::Unknown,
        "{left}\n{right}\n{}",
        result.reason
    );
    assert!(
        result.reason.contains(reason_has),
        "{left}\n{right}\nwanted {reason_has:?} in {:?}",
        result.reason
    );
    assert!(result.method.is_none());
    assert!(result.assumptions.is_empty());
    result
}

#[test]
fn real_z3_proves_commutative_select_addition() {
    if real_z3().is_none() {
        return;
    }
    let result = assert_proven(
        "SELECT a + b AS x FROM proj.ds.t",
        "SELECT b + a AS x FROM proj.ds.t",
    );
    assert!(result.assumptions.iter().any(|a| a.contains("overflow")));
    assert_proven(
        "SELECT a * b + c AS x FROM proj.ds.t",
        "SELECT c + b * a AS x FROM proj.ds.t",
    );
    // a * 2 and a + a overflow on exactly the same rows
    assert_proven(
        "SELECT a * 2 AS x FROM proj.ds.t",
        "SELECT a + a AS x FROM proj.ds.t",
    );
    // in a filter too, with the comparison flipped
    assert_proven(
        "SELECT c FROM proj.ds.t WHERE a + b > 3",
        "SELECT c FROM proj.ds.t WHERE 3 < b + a",
    );
}

#[test]
fn real_z3_proves_null_and_three_valued_logic_identities() {
    if real_z3().is_none() {
        return;
    }
    assert_proven(L, R);
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE NOT (a > 1)",
        "SELECT a FROM proj.ds.t WHERE a <= 1",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE a BETWEEN 1 AND 3",
        "SELECT a FROM proj.ds.t WHERE a >= 1 AND a <= 3",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE a NOT BETWEEN 1 AND 3",
        "SELECT a FROM proj.ds.t WHERE a < 1 OR a > 3",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE a IN (1, 2)",
        "SELECT a FROM proj.ds.t WHERE a = 2 OR a = 1",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE a NOT IN (1, 2)",
        "SELECT a FROM proj.ds.t WHERE a <> 1 AND a <> 2",
    );
    // De Morgan holds in three-valued logic
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE NOT (a > 1 AND b > 1)",
        "SELECT a FROM proj.ds.t WHERE a <= 1 OR b <= 1",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE a IS NOT NULL",
        "SELECT a FROM proj.ds.t WHERE NOT (a IS NULL)",
    );
    assert_proven(
        "SELECT COALESCE(a, 0) AS x FROM proj.ds.t",
        "SELECT IFNULL(a, 0) AS x FROM proj.ds.t",
    );
    assert_proven(
        "SELECT CASE WHEN a > 1 THEN 1 ELSE 2 END AS x FROM proj.ds.t",
        "SELECT IF(a > 1, 1, 2) AS x FROM proj.ds.t",
    );
    // a FALSE-or-NULL condition falls to ELSE, so the two are the same
    assert_proven(
        "SELECT CASE WHEN a > 1 THEN 1 ELSE 2 END AS x FROM proj.ds.t",
        "SELECT CASE WHEN NOT (a <= 1) THEN 1 ELSE 2 END AS x FROM proj.ds.t",
    );
    // a FLOAT64 column and an undeclared one can still be moved around and tested for NULL
    assert_proven(
        "SELECT d FROM proj.ds.t WHERE a IS NOT NULL AND d IS NULL",
        "SELECT d FROM proj.ds.t WHERE d IS NULL AND NOT (a IS NULL)",
    );
}

#[test]
fn real_z3_proves_strings_booleans_and_joins() {
    if real_z3().is_none() {
        return;
    }
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE s = 'x'",
        "SELECT a FROM proj.ds.t WHERE 'x' = s",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE s > 'a'",
        "SELECT a FROM proj.ds.t WHERE 'a' < s",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE s >= 'a' AND s <= 'b'",
        "SELECT a FROM proj.ds.t WHERE s BETWEEN 'a' AND 'b'",
    );
    // quotes, backslashes, control characters and non-ASCII reach Z3 intact
    assert_proven(
        r#"SELECT a FROM proj.ds.t WHERE s = 'it\'s a \\ "quote"' OR s = 'café \n' OR s = ''"#,
        r#"SELECT a FROM proj.ds.t WHERE s = '' OR s = 'café \n' OR s = 'it\'s a \\ "quote"'"#,
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE f",
        "SELECT a FROM proj.ds.t WHERE f IS TRUE",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE NOT f",
        "SELECT a FROM proj.ds.t WHERE f IS FALSE",
    );
    assert_proven(
        "SELECT a FROM proj.ds.t WHERE a IS DISTINCT FROM b",
        "SELECT a FROM proj.ds.t WHERE NOT (a IS NOT DISTINCT FROM b)",
    );
    assert_proven(
        "SELECT x.a, y.k FROM proj.ds.t AS x JOIN proj.ds.u AS y ON x.a = y.a WHERE y.k > 1",
        "SELECT p.a, q.k FROM proj.ds.t AS p, proj.ds.u AS q WHERE q.k > 1 AND q.a = p.a",
    );
    assert_proven(
        "SELECT * FROM proj.ds.u WHERE a > 1",
        "SELECT a, k FROM proj.ds.u WHERE 1 < a",
    );
}

#[test]
fn real_z3_refuses_the_soundness_near_misses() {
    if real_z3().is_none() {
        return;
    }
    // NULL: NOT (a > 1) keeps no row where a is NULL, `a <= 1 OR a IS NULL` keeps them
    assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE NOT (a > 1)",
        "SELECT a FROM proj.ds.t WHERE a <= 1 OR a IS NULL",
        "keep different rows",
    );
    // NOT IN with a NULL in the list is never TRUE
    assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE a NOT IN (1, NULL)",
        "SELECT a FROM proj.ds.t WHERE a <> 1",
        "keep different rows",
    );
    // `x = NULL` is never TRUE: it is not `x IS NULL`
    assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE a = NULL",
        "SELECT a FROM proj.ds.t WHERE a IS NULL",
        "keep different rows",
    );
    // three-valued OR: NULL OR TRUE is TRUE
    assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE b > 1 OR a > 1",
        "SELECT a FROM proj.ds.t WHERE b > 1",
        "keep different rows",
    );
    // an empty string is not NULL
    assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE s = ''",
        "SELECT a FROM proj.ds.t WHERE s IS NULL",
        "keep different rows",
    );
    // string order is by code point, not case-insensitive
    assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE s < 'b'",
        "SELECT a FROM proj.ds.t WHERE s < 'B'",
        "keep different rows",
    );
    // COALESCE changes NULL into a value; it is not the column
    assert_not_proven(
        "SELECT COALESCE(a, 0) AS x FROM proj.ds.t",
        "SELECT a AS x FROM proj.ds.t",
        "keep different rows",
    );
    // a join is not a cross join, and order of the tables is not paired by name
    assert_not_proven(
        "SELECT x.a FROM proj.ds.t AS x JOIN proj.ds.u AS y ON x.a = y.a",
        "SELECT x.a FROM proj.ds.t AS x, proj.ds.u AS y",
        "keep different rows",
    );
    // a + b - b is a when nothing overflows, but a + b can overflow and a cannot
    let result = assert_not_proven(
        "SELECT a + b - b AS x FROM proj.ds.t",
        "SELECT a AS x FROM proj.ds.t",
        "only one of the queries overflows",
    );
    assert!(!result.timed_out);
    // a + 1 > a is TRUE except at INT64_MAX, where it is an error
    assert_not_proven(
        "SELECT c FROM proj.ds.t WHERE a + 1 > a",
        "SELECT c FROM proj.ds.t WHERE a IS NOT NULL",
        "only one of the queries overflows",
    );
    // a sum in a different order can overflow in only one order
    assert_not_proven(
        "SELECT (a + b) + c AS x FROM proj.ds.t",
        "SELECT a + (b + c) AS x FROM proj.ds.t",
        "only one of the queries overflows",
    );
    // overflow behind AND / CASE / IF depends on evaluation order, which is not modeled
    assert_not_proven(
        "SELECT c FROM proj.ds.t WHERE a > 0 AND a + b > 0",
        "SELECT c FROM proj.ds.t WHERE a + b > 0 AND a > 0",
        "may or may not evaluate",
    );
    assert_not_proven(
        "SELECT IF(a > 0, a + b, 0) AS x FROM proj.ds.t",
        "SELECT IF(a > 0, b + a, 0) AS x FROM proj.ds.t",
        "may or may not evaluate",
    );
    // several tables: where a filter runs is the engine's choice
    assert_not_proven(
        "SELECT x.a + y.k AS v FROM proj.ds.t AS x, proj.ds.u AS y",
        "SELECT y.k + x.a AS v FROM proj.ds.t AS x, proj.ds.u AS y",
        "may or may not evaluate",
    );
    // Only the unfiltered projection can overflow on a row rejected by the other filter.
    assert_not_proven(
        "SELECT a + b AS x FROM proj.ds.t WHERE c > 0",
        "SELECT b + a AS x FROM proj.ds.t",
        "only one of the queries overflows",
    );
    assert_not_proven(
        "SELECT a + 1 AS x FROM proj.ds.t WHERE FALSE",
        "SELECT 0 AS x FROM proj.ds.t WHERE a + 1 < -9223372036854775808",
        "only one of the queries overflows",
    );
}

#[test]
fn real_z3_that_cannot_finish_is_a_timeout_not_a_proof() {
    let Some(exe) = real_z3() else { return };
    let result = prove_equivalent_z3(
        "SELECT a + b AS x FROM proj.ds.t",
        "SELECT b + a AS x FROM proj.ds.t",
        Some(&schema()),
        Duration::from_millis(1),
        &Z3Process,
        Some(&exe),
    );
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(result.timed_out, "{}", result.reason);
    assert!(result.method.is_none());
    assert!(result.assumptions.is_empty());
}

#[test]
fn real_z3_reports_a_model_for_a_difference() {
    if real_z3().is_none() {
        return;
    }
    let result = assert_not_proven(
        "SELECT a FROM proj.ds.t WHERE a > 1",
        "SELECT a FROM proj.ds.t WHERE a > 2",
        "keep different rows",
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.contains("not replayed")),
        "{:?}",
        result.diagnostics
    );
    assert!(result.counterexample.is_none());
}

#[test]
fn a_file_that_is_not_z3_is_unavailable() {
    // any executable that is not Z3 must be rejected by the version banner, never trusted
    let not_z3 = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default())
            .join("System32")
            .join("whoami.exe")
    } else {
        PathBuf::from("/bin/echo")
    };
    if !not_z3.is_file() {
        return;
    }
    let result = prove_equivalent_z3(
        L,
        R,
        Some(&schema()),
        Duration::from_secs(5),
        &Z3Process,
        Some(&not_z3),
    );
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(
        result.reason.starts_with("Z3 unavailable: "),
        "{}",
        result.reason
    );
    assert!(result.reason.contains("is not Z3"), "{}", result.reason);
}

#[test]
fn real_z3_moves_untyped_columns_as_opaque_values_without_a_schema() {
    let Some(exe) = real_z3() else { return };
    let run = |l: &str, r: &str| {
        prove_equivalent_z3(l, r, None, Duration::from_secs(60), &Z3Process, Some(&exe))
    };
    let result = run(
        "SELECT a, b FROM t WHERE a IS NOT NULL AND b IS NULL",
        "SELECT a, b FROM t WHERE NOT (b IS NOT NULL) AND NOT (a IS NULL)",
    );
    assert_eq!(result.status, SmtStatus::Proven, "{}", result.reason);
    assert!(result
        .assumptions
        .iter()
        .any(|a| a.contains("no schema was given")));
    // a different column selected is not the same value (its own opaque sort, so not even comparable)
    let result = run(
        "SELECT a FROM t WHERE a IS NOT NULL",
        "SELECT b AS a FROM t WHERE a IS NOT NULL",
    );
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(
        result.reason.contains("output column 1 has type"),
        "{}",
        result.reason
    );
    // the same column and a different filter is a difference Z3 finds
    let result = run(
        "SELECT a FROM t WHERE a IS NOT NULL",
        "SELECT a FROM t WHERE b IS NOT NULL",
    );
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(
        result
            .reason
            .contains("keep different rows or return different values"),
        "{}",
        result.reason
    );
    // and a table that is not the same
    let result = run("SELECT a FROM t", "SELECT a FROM u");
    assert!(
        result.reason.contains("different tables"),
        "{}",
        result.reason
    );
}

#[test]
fn expired_outer_deadline_stops_z3_process_before_spawning() {
    let not_z3 = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default())
            .join("System32")
            .join("whoami.exe")
    } else {
        PathBuf::from("/bin/echo")
    };
    let _scope = kumosql_prover::deadline::scope(Some(Duration::ZERO));
    let result = prove_equivalent_z3(
        L,
        R,
        Some(&schema()),
        Duration::from_secs(30),
        &Z3Process,
        Some(&not_z3),
    );
    assert_eq!(result.status, SmtStatus::Unknown);
    assert!(result.timed_out, "{}", result.reason);
    assert!(
        kumosql_prover::deadline::is_timeout_reason(&result.reason),
        "{}",
        result.reason
    );
}
