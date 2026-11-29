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
