//! End-to-end tests of the SQL-level commands: help, lift-subqueries, prove-sql-equivalent,
//! prove-sql-smt, rewrite-sql, evidence-summary, dry-run and eval.

mod common;

use common::{Env, COMMANDS};

// ---------------------------------------------------------------------------------- help

#[test]
fn top_level_help_lists_every_command_and_the_exit_codes() {
    let env = Env::new();
    let run = env.run(&["--help"]);
    run.expect(0);
    for name in COMMANDS {
        assert!(run.stdout.contains(name), "--help does not list {name}");
    }
    assert!(run.stdout.contains("Exit codes:"));
    assert!(run.stdout.contains("4  idempotence failed"));
    env.run(&["--version"]).expect(0);
    // no command, or an unknown one, is a usage error
    env.run(&[]).expect(2);
    let unknown = env.run(&["no-such-command"]);
    unknown.expect(2);
    assert!(unknown.stderr.contains("unrecognized subcommand"));
}

#[test]
fn every_subcommand_has_help_and_does_no_work() {
    let env = Env::new();
    for name in COMMANDS {
        let run = env.run(&[name, "--help"]);
        run.expect(0);
        assert!(
            run.stdout.contains("Usage:"),
            "{name} --help:\n{}",
            run.stdout
        );
    }
    // --help never writes anything into the data folder
    assert!(env.snapshot("kumosql-home").is_empty());
}

#[test]
fn missing_required_arguments_exit_2() {
    let env = Env::new();
    for args in [
        &["prove-sql-equivalent", "SELECT 1"][..],
        &["rewrite-sql", "SELECT 1"][..],
        &["reduce-project", "."][..],
        &["reconcile", "--left", "a"][..],
        &["rules"][..],
    ] {
        env.run(args).expect(2);
    }
}

// ---------------------------------------------------------------------------------- lift-subqueries

#[test]
fn lift_subqueries_reads_files_stdin_and_inline_sql() {
    let env = Env::new();
    let input = env.write("in.sql", "SELECT a FROM (SELECT a FROM t) AS s\n");
    let run = env.run(&["lift-subqueries", input.to_str().unwrap(), "--report"]);
    run.expect(0);
    assert!(run.stdout.starts_with("WITH s AS ("), "{}", run.stdout);
    assert!(
        run.stderr.contains("lifted=1 remaining=0"),
        "{}",
        run.stderr
    );

    let piped = env.run_with_stdin(
        &["lift-subqueries", "-"],
        "SELECT a FROM (SELECT a FROM t) AS s",
    );
    piped.expect(0);
    assert_eq!(piped.stdout, run.stdout);

    env.run(&[
        "lift-subqueries",
        "SELECT a FROM (SELECT a FROM t) AS s",
        "-o",
        "out.sql",
    ])
    .expect(0);
    assert!(env.read("out.sql").starts_with("WITH s AS ("));

    let json = env.run(&[
        "lift-subqueries",
        "SELECT a FROM (SELECT a FROM t) AS s",
        "--json",
    ]);
    json.expect(0);
    let value = json.json();
    assert_eq!(value["success"], true);
    assert_eq!(value["lifted_subqueries"], 1);
}

#[test]
fn lift_subqueries_withholds_output_it_cannot_produce() {
    let env = Env::new();
    let run = env.run(&["lift-subqueries", "SELECT FROM WHERE"]);
    run.expect(2);
    assert!(run.stdout.is_empty());
    assert!(
        run.stderr.contains("diagnostic: parse_error"),
        "{}",
        run.stderr
    );
    let missing = env.run(&["lift-subqueries", "missing.sql"]);
    missing.expect(2);
    assert!(missing.stderr.contains("no such file"));
}

// ---------------------------------------------------------------------------------- prove-sql-equivalent

#[test]
fn prove_sql_equivalent_exit_codes() {
    let env = Env::new();
    let left = env.write("left.sql", "SELECT a FROM t WHERE a > 1 AND b = 2\n");
    let right = env.write("right.sql", "SELECT a FROM t WHERE b = 2 AND a > 1\n");
    let proven = env.run(&[
        "prove-sql-equivalent",
        left.to_str().unwrap(),
        right.to_str().unwrap(),
        "--verifier-sql",
        "verify.sql",
    ]);
    proven.expect(0);
    assert!(proven.stdout.starts_with("proven\n"), "{}", proven.stdout);
    assert!(env.read("verify.sql").to_uppercase().contains("SELECT"));

    let refuted = env.run(&[
        "prove-sql-equivalent",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
    ]);
    refuted.expect(2);
    assert!(
        refuted.stdout.starts_with("not_equivalent\n"),
        "{}",
        refuted.stdout
    );

    let conditional = env.run(&[
        "prove-sql-equivalent",
        "SELECT a FROM t WHERE a IS NOT NULL",
        "SELECT a FROM t",
        "--conditional",
    ]);
    conditional.expect(3);
    assert!(conditional.stdout.starts_with("proven_conditionally\n"));
    assert!(conditional.stdout.contains("condition: t.a is NOT NULL"));
    assert!(conditional.stdout.contains("check: SELECT COUNT(*)"));

    let json = env.run(&[
        "prove-sql-equivalent",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        "--json",
    ]);
    json.expect(2);
    assert_eq!(json.json()["status"], "not_equivalent");
}

#[test]
fn prove_sql_equivalent_explains_differences_and_emits_rules() {
    let env = Env::new();
    let run = env.run(&[
        "prove-sql-equivalent",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        "--explain-difference",
    ]);
    run.expect(2);
    assert!(
        run.stdout
            .contains("equivalent except when: a > 1 AND a <= 2"),
        "{}",
        run.stdout
    );

    // the emitted rule is a rules file reconcile and `rules list` read
    let emitted = env.run(&[
        "prove-sql-equivalent",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        "--rule-name",
        "band_1_2",
        "--rule-output",
        "rules.yml",
    ]);
    emitted.expect(2);
    assert!(emitted
        .stdout
        .contains("rule: band_1_2 written to rules.yml"));
    let listed = env.run(&["rules", "list", "--rules", "rules.yml"]);
    listed.expect(0);
    assert_eq!(listed.json()["rules"][0]["name"], "band_1_2");

    env.run(&[
        "prove-sql-equivalent",
        "SELECT 1",
        "SELECT 1",
        "--rule-output",
        "rules.txt",
    ])
    .expect(2);
}

// ---------------------------------------------------------------------------------- prove-sql-smt

#[test]
fn prove_sql_smt_prints_json_with_exit_codes() {
    let env = Env::new();
    let proven = env.run(&[
        "prove-sql-smt",
        "SELECT a FROM t WHERE a > 1 AND b = 2",
        "SELECT a FROM t WHERE b = 2 AND a > 1",
    ]);
    proven.expect(0);
    assert_eq!(proven.json()["status"], "proven");

    let refuted = env.run(&[
        "prove-sql-smt",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        "--explain-difference",
    ]);
    refuted.expect(2);
    let value = refuted.json();
    assert_eq!(value["status"], "not_equivalent");
    assert!(value["counterexample"]["tables"]["t"].is_array());
    assert_eq!(value["except_when"]["predicate_sql"], "a > 1 AND a <= 2");

    let conditional = env.run(&[
        "prove-sql-smt",
        "SELECT o.id FROM o JOIN c ON o.cid = c.id",
        "SELECT o.id FROM o",
        "--conditional",
    ]);
    conditional.expect(3);
    let kinds: Vec<String> = conditional.json()["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["kind"].as_str().unwrap().to_string())
        .collect();
    assert!(kinds.contains(&"foreign_key".to_string()), "{kinds:?}");

    let schema = env.write("schema.json", r#"{"t": {"a": "INT64", "b": "INT64"}}"#);
    env.run(&[
        "prove-sql-smt",
        "SELECT a FROM t",
        "SELECT a FROM t",
        "--schema",
        schema.to_str().unwrap(),
    ])
    .expect(0);
}

const EXACT_ASSUMPTION: &str = "+, - and * are exact (no FLOAT64 rounding or INT64 overflow)";

fn assumptions(run: &common::Run) -> Vec<String> {
    run.json()["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn prove_sql_smt_exact_arithmetic_is_opt_in_and_lists_what_it_assumes() {
    let env = Env::new();
    let (left, right) = (
        "SELECT (a + b) + c AS s FROM t",
        "SELECT a + (b + c) AS s FROM t",
    );
    // the default reads + - * as the arithmetic they are: no reordering, no assumption
    let default = env.run(&["prove-sql-smt", left, right]);
    default.expect(2);
    assert_eq!(default.json()["status"], "unknown");
    assert!(assumptions(&default).is_empty());
    assert!(default.json().get("timed_out").is_none());

    let exact = env.run(&["prove-sql-smt", "--exact-arithmetic", left, right]);
    exact.expect(0);
    assert_eq!(exact.json()["status"], "proven");
    let listed = assumptions(&exact);
    assert!(listed.iter().any(|a| a == EXACT_ASSUMPTION), "{listed:?}");
    assert!(
        listed.iter().any(|a| a.contains("not declared")),
        "{listed:?}"
    );

    // near misses stay as they are: a NULL that cancels, FLOAT64, dates and strings
    for (l, r, code, status) in [
        (
            "SELECT a + b - b AS s FROM t",
            "SELECT a AS s FROM t",
            2,
            "not_equivalent",
        ),
        (
            "SELECT a - a AS s FROM t",
            "SELECT 0 AS s FROM t",
            2,
            "not_equivalent",
        ),
        (
            "SELECT f + 0.1 + 0.2 AS s FROM t",
            "SELECT f + (0.1 + 0.2) AS s FROM t",
            2,
            "unknown",
        ),
        (
            "SELECT a * 1.0 AS s FROM t",
            "SELECT a AS s FROM t",
            2,
            "unknown",
        ),
        (
            "SELECT a / b + c + d AS s FROM t",
            "SELECT a / b + (c + d) AS s FROM t",
            2,
            "unknown",
        ),
        (
            "SELECT 'x' + a + b AS s FROM t",
            "SELECT 'x' + (a + b) AS s FROM t",
            2,
            "unknown",
        ),
    ] {
        let run = env.run(&["prove-sql-smt", "--exact-arithmetic", l, r]);
        run.expect(code);
        assert_eq!(run.json()["status"], status, "{l} / {r}");
    }

    // declared types decide: a DATE or FLOAT64 operand is never read as an exact number
    let schema = env.write(
        "types.json",
        r#"{"t": {"a": "INT64", "b": "FLOAT64", "c": "INT64", "d": "DATE"}}"#,
    );
    let schema = schema.to_str().unwrap();
    env.run(&[
        "prove-sql-smt",
        "--exact-arithmetic",
        "--schema",
        schema,
        left,
        right,
    ])
    .expect(2);
    env.run(&[
        "prove-sql-smt",
        "--exact-arithmetic",
        "--schema",
        schema,
        "SELECT (a + c) + a AS s FROM t",
        "SELECT a + (a + c) AS s FROM t",
    ])
    .expect(0);
    env.run(&[
        "prove-sql-smt",
        "--exact-arithmetic",
        "--schema",
        schema,
        "SELECT (d + 1) + 1 AS s FROM t",
        "SELECT d + 2 AS s FROM t",
    ])
    .expect(2);
}

#[test]
fn prove_sql_smt_exact_arithmetic_works_with_the_other_options() {
    let env = Env::new();
    let run = env.run(&[
        "prove-sql-smt",
        "--exact-arithmetic",
        "--extended-syntax",
        "--timeout-ms",
        "60000",
        "SELECT x + (y + 1) AS s FROM (VALUES (1, 2)) AS v(x, y)",
        "SELECT (1 + y) + x AS s FROM (VALUES (1, 2)) AS v(x, y)",
    ]);
    run.expect(0);
    assert_eq!(run.json()["status"], "proven");
    // without --extended-syntax the VALUES table does not parse, exact arithmetic or not
    env.run(&[
        "prove-sql-smt",
        "--exact-arithmetic",
        "SELECT x + (y + 1) AS s FROM (VALUES (1, 2)) AS v(x, y)",
        "SELECT (1 + y) + x AS s FROM (VALUES (1, 2)) AS v(x, y)",
    ])
    .expect(2);
}

/// A pair the predicate search needs seconds for in a debug build.
fn slow_pair() -> (String, String) {
    let clause: Vec<String> = (1..=14)
        .map(|i| format!("(c{i} < c{n} OR c{n} < c{i} OR c{i} = c{n})", n = i + 1))
        .collect();
    let w = clause.join(" AND ");
    (
        format!("SELECT x FROM t WHERE {w} AND x > 5"),
        format!("SELECT x FROM t WHERE x > 5 AND {w} AND x > 4"),
    )
}

#[test]
fn prove_sql_smt_timeout_ms_bounds_the_work_and_never_decides_for_a_timeout() {
    let env = Env::new();
    let (left, right) = slow_pair();
    // Unbounded, this pair takes ten seconds or more in a debug build; `timed_out` says the limit
    // cut it. (Wall time is not asserted here: it includes starting the process, which a loaded
    // machine can delay. The in-process prover tests assert the bound.)
    let run = env.run(&["prove-sql-smt", "--timeout-ms", "150", &left, &right]);
    run.expect(2);
    let value = run.json();
    assert_eq!(value["status"], "unknown");
    assert_eq!(value["timed_out"], true);
    assert!(
        value["reason"].as_str().unwrap().contains("150 ms"),
        "{value}"
    );
    assert!(value.get("counterexample").is_none() && value.get("conditions").is_none());

    // --conditional and --explain-difference are cut by the same limit
    let run = env.run(&[
        "prove-sql-smt",
        "--timeout-ms",
        "150",
        "--conditional",
        "--explain-difference",
        &left,
        &right,
    ]);
    run.expect(2);
    assert_eq!(run.json()["status"], "unknown");
    assert!(run.json().get("conditions").is_none());

    // a limit that is not reached changes nothing, and neither does the default (5000 ms)
    for args in [
        vec!["--timeout-ms", "60000"],
        vec!["--timeout-ms", "4294967295"],
        vec![],
    ] {
        let mut command = vec!["prove-sql-smt"];
        command.extend(args);
        command.extend([
            "SELECT a FROM t WHERE a > 1 AND b = 2",
            "SELECT a FROM t WHERE b = 2 AND a > 1",
        ]);
        let run = env.run(&command);
        run.expect(0);
        assert_eq!(run.json()["status"], "proven");
        assert!(run.json().get("timed_out").is_none());
    }
    // a refutation found in time keeps its database
    let run = env.run(&[
        "prove-sql-smt",
        "--timeout-ms",
        "60000",
        "SELECT a FROM t WHERE a > 1",
        "SELECT a FROM t WHERE a > 2",
        "--explain-difference",
    ]);
    run.expect(2);
    assert_eq!(run.json()["status"], "not_equivalent");
    assert_eq!(
        run.json()["except_when"]["predicate_sql"],
        "a > 1 AND a <= 2"
    );
}

#[test]
fn prove_sql_smt_rejects_unreasonable_timeouts_before_any_work() {
    let env = Env::new();
    for bad in [
        "0",
        "-5",
        "-0",
        "abc",
        "",
        "1.5",
        "1e3",
        "+5",
        "5ms",
        "4294967296",
        "99999999999999999999999",
    ] {
        let run = env.run(&["prove-sql-smt", "SELECT 1", "SELECT 1", "--timeout-ms", bad]);
        run.expect(2);
        assert!(run.stdout.is_empty(), "{bad:?}: {}", run.stdout);
        assert!(
            run.stderr.contains("--timeout-ms")
                && run
                    .stderr
                    .contains("a whole number of milliseconds from 1 to 4294967295"),
            "{bad:?}: {}",
            run.stderr
        );
    }
    // a value is required, and the equals form is the same flag
    env.run(&["prove-sql-smt", "SELECT 1", "SELECT 1", "--timeout-ms"])
        .expect(2);
    env.run(&["prove-sql-smt", "SELECT 1", "SELECT 1", "--timeout-ms=0"])
        .expect(2);
    env.run(&["prove-sql-smt", "SELECT 1", "SELECT 1", "--timeout-ms=1"])
        .expect(0);
    // both are listed in --help with their limits
    let help = env.run(&["prove-sql-smt", "--help"]);
    help.expect(0);
    assert!(help.stdout.contains("--exact-arithmetic"));
    assert!(help.stdout.contains("--timeout-ms <MS>"));
    assert!(help.stdout.contains("[default: 5000]"));
    assert!(help.stdout.contains("4294967295"));
}

#[test]
fn prover_commands_accept_extended_syntax_only_when_requested() {
    let env = Env::new();
    for command in ["prove-sql-equivalent", "prove-sql-smt"] {
        let left = "SELECT * FROM (VALUES (1)) AS v(x)";
        let right = "SELECT 1 AS x";
        env.run(&[command, left, right]).expect(2);
        env.run(&[command, "--extended-syntax", left, right])
            .expect(0);
    }
}

// ---------------------------------------------------------------------------------- rewrite-sql

#[test]
fn rewrite_sql_writes_proven_output_and_reports_to_stderr() {
    let env = Env::new();
    let input = env.write("query.sql", "SELECT id FROM t WHERE 1 = 1 AND id > 2\n");
    let run = env.run(&[
        "rewrite-sql",
        input.to_str().unwrap(),
        "-r",
        "remove_trivial_predicates",
    ]);
    run.expect(0);
    assert_eq!(run.stdout, "SELECT id FROM t WHERE id > 2\n");
    assert!(run
        .stderr
        .contains("remove_trivial_predicates: changes=2 verification=proven"));
    assert!(run.stderr.contains("verification=proven"));

    env.run(&[
        "rewrite-sql",
        input.to_str().unwrap(),
        "--rule",
        "remove_trivial_predicates",
        "-o",
        "rewritten.sql",
    ])
    .expect(0);
    assert_eq!(env.read("rewritten.sql"), "SELECT id FROM t WHERE id > 2\n");
    // the input file is never edited
    assert_eq!(
        env.read("query.sql"),
        "SELECT id FROM t WHERE 1 = 1 AND id > 2\n"
    );

    let json = env.run(&[
        "rewrite-sql",
        "SELECT id FROM t WHERE TRUE",
        "-r",
        "canonical",
        "--json",
    ]);
    json.expect(0);
    let value = json.json();
    assert_eq!(value["trusted"], true);
    assert_eq!(value["verification"]["status"], "proven");
    assert!(value["steps"].as_array().unwrap().len() > 1);

    let listed = env.run(&["rewrite-sql", "--list-rules"]);
    listed.expect(0);
    assert!(listed.stdout.contains("format_sql\t"));
}

#[test]
fn rewrite_sql_exit_codes_for_unproven_failed_and_unstable_rewrites() {
    let env = Env::new();
    // a volatile call is never proven stable across an inlined CTE: unproven, exit 3
    let volatile = "WITH x AS (SELECT RAND() AS r) SELECT * FROM x";
    let unproven = env.run(&["rewrite-sql", volatile, "-r", "inline_single_use_ctes"]);
    unproven.expect(3);
    assert!(
        unproven.stderr.contains("verification=unproven"),
        "{}",
        unproven.stderr
    );
    assert!(
        !unproven.stdout.is_empty(),
        "unproven output is still shown for review"
    );
    let accepted = env.run(&[
        "rewrite-sql",
        volatile,
        "-r",
        "inline_single_use_ctes",
        "--allow-unproven",
    ]);
    accepted.expect(0);
    assert!(accepted.stderr.contains("accepted by --allow-unproven"));

    // lifting and inlining undo each other: the output changes again, exit 4
    let unstable = env.run(&[
        "rewrite-sql",
        "SELECT a FROM (SELECT a FROM t) AS s",
        "-r",
        "lift_subqueries",
        "-r",
        "inline_single_use_ctes",
        "--check-idempotence",
    ]);
    unstable.expect(4);
    assert!(unstable.stderr.contains("idempotence=failed"));
    let stable = env.run(&[
        "rewrite-sql",
        "SELECT a FROM (SELECT a FROM t) AS s WHERE TRUE",
        "-r",
        "canonical",
        "--check-idempotence",
    ]);
    stable.expect(0);
    assert!(stable.stderr.contains("idempotence=passed"));

    // a rule that cannot parse its input withholds the output
    let failed = env.run(&[
        "rewrite-sql",
        "SELECT FROM WHERE",
        "-r",
        "remove_trivial_predicates",
    ]);
    failed.expect(2);
    assert!(failed.stdout.is_empty());

    let unknown = env.run(&["rewrite-sql", "SELECT 1", "-r", "no_such_rule"]);
    unknown.expect(2);
    assert!(unknown.stderr.contains("unknown rule"));
    // option combinations are checked before any work
    env.run(&[
        "rewrite-sql",
        "SELECT 1",
        "-r",
        "format_sql",
        "--synthetic-check",
    ])
    .expect(2);
    env.run(&[
        "rewrite-sql",
        "SELECT 1",
        "-r",
        "format_sql",
        "--planner-location",
        "US",
    ])
    .expect(2);
}

#[test]
fn rewrite_sql_synthetic_check_is_local_evidence() {
    let env = Env::new();
    let schema = env.write("synthetic.json", r#"{"t": {"id": "INT64"}}"#);
    let run = env.run(&[
        "rewrite-sql",
        "SELECT id FROM t WHERE 1 = 1",
        "-r",
        "remove_trivial_predicates",
        "--synthetic-check",
        "--synthetic-schema",
        schema.to_str().unwrap(),
        "--synthetic-seeds",
        "2",
    ]);
    run.expect(0);
    assert!(
        run.stderr.contains("check synthetic_results=passed"),
        "{}",
        run.stderr
    );
}

// ---------------------------------------------------------------------------------- evidence-summary

#[test]
fn evidence_summary_prints_only_the_aggregate() {
    let env = Env::new();
    env.write("sql/a.sql", "SELECT id FROM secret_table WHERE 1 = 1\n");
    env.write("sql/nested/b.sqlx", "SELECT id FROM t\n");
    env.write("sql/notes.txt", "ignored");
    let run = env.run(&[
        "evidence-summary",
        "sql",
        "-r",
        "remove_trivial_predicates",
        "--min-changed",
        "1",
    ]);
    run.expect(0);
    let value = run.json();
    assert_eq!(value["total"], 2);
    assert_eq!(value["changed"], 1);
    assert_eq!(value["labels"]["proven"], 1);
    assert!(
        !run.stdout.contains("secret_table"),
        "no SQL text is printed"
    );

    let withheld = env.run(&["evidence-summary", "sql", "-r", "remove_trivial_predicates"]);
    withheld.expect(0);
    assert!(withheld.json()["percent_of_changed"]["proof"].is_null());

    env.write("empty/readme.md", "no sql here");
    env.run(&["evidence-summary", "empty", "-r", "format_sql"])
        .expect(2);
}

// ---------------------------------------------------------------------------------- dry-run

#[test]
fn dry_run_needs_an_explicit_project_and_refuses_sqlx_offline() {
    let env = Env::new();
    let missing = env.run(&["dry-run", "SELECT 1"]);
    missing.expect(2);
    assert!(missing.stderr.contains("--project"));

    // SQLX is refused before anything reaches the network
    let sqlx = env.write(
        "model.sqlx",
        "config { type: \"view\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    );
    let run = env.run(&[
        "dry-run",
        sqlx.to_str().unwrap(),
        "--project",
        "example-project",
    ]);
    run.expect(2);
    assert_eq!(
        run.stdout,
        "query_plan=not_run: compile SQLX before planning\n"
    );
    let pair = env.run(&[
        "dry-run",
        sqlx.to_str().unwrap(),
        "--rewritten",
        "SELECT 1",
        "--project",
        "example-project",
    ]);
    pair.expect(2);
    assert!(pair.stdout.starts_with("planner_check=not_run"));
}

// ---------------------------------------------------------------------------------- eval

#[test]
fn eval_runs_queries_on_local_tables() {
    let env = Env::new();
    let (left, _) = env.order_files();
    let table = format!("shop.orders={}", left.display());
    let run = env.run(&[
        "eval",
        "SELECT status, COUNT(*) AS n, SUM(amount) AS total FROM shop.orders GROUP BY status ORDER BY status",
        "--table",
        &table,
    ]);
    run.expect(0);
    assert_eq!(
        run.stdout,
        "status\tn\ttotal\nclosed\t1\tNULL\nopen\t2\t6.5\n"
    );
    assert!(run.stderr.contains("2 rows, ordered"));

    let tables = env.write(
        "tables.json",
        r#"{"d.items": [{"sku": "a", "qty": 2}, {"sku": "b", "qty": 3}]}"#,
    );
    let json = env.run_with_stdin(
        &["eval", "-", "--tables", tables.to_str().unwrap(), "--json"],
        "SELECT SUM(qty) AS units, ARRAY_AGG(sku ORDER BY sku) AS skus FROM d.items",
    );
    json.expect(0);
    let value = json.json();
    assert_eq!(value["columns"][0]["type"], "INT64");
    assert_eq!(value["rows"][0][0], 5);
    assert_eq!(value["rows"][0][1], serde_json::json!(["a", "b"]));
    assert_eq!(value["deterministic"], true);
}

#[test]
fn eval_failures_have_distinct_exit_codes() {
    let env = Env::new();
    let runtime = env.run(&["eval", "SELECT 1 / 0 AS x"]);
    runtime.expect(2);
    assert!(runtime.stderr.contains("runtime_error"));
    let analysis = env.run(&["eval", "SELECT x FROM missing_table", "--json"]);
    analysis.expect(2);
    assert_eq!(analysis.json()["status"], "analysis_error");
    // the evaluator declines what it does not implement: unknown, never a guess
    let unsupported = env.run(&["eval", "SELECT ST_GEOGPOINT(1, 2) AS g"]);
    unsupported.expect(3);
    assert!(unsupported.stderr.contains("unsupported"));
    env.run(&["eval", "SELECT 1", "--table", "t=missing.csv"])
        .expect(2);
}
