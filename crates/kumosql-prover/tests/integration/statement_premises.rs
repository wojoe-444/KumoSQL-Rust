//! Statement and script proofs check the premises their composition needs: the written object's
//! columns (VP-05.O2), determinism of identical statements (VP-06.O1), declared facts that earlier
//! statements of the script may break (VP-07.O2), and fact-free proofs for stored views (VP-05.O1).
//! Each reproducer was proven before these checks existed.

use kumosql_prover::{
    prove_statements, EquivalenceStatus, ProveOptions, ProverSchema, ScopedUniqueKey, TableSchema,
};

fn keyed() -> ProveOptions {
    ProveOptions {
        schema: Some(
            ProverSchema::new().with_table(
                "t",
                TableSchema::new(["k", "a"])
                    .with_types([("k", "INT64"), ("a", "INT64")])
                    .with_unique_key(["k"]),
            ),
        ),
        ..ProveOptions::default()
    }
}

/// The same statement, spelled differently. Byte-identical sources are proven by reflexivity
/// whatever they contain (see `IDENTICAL_SOURCE_PREMISE`), so a gate on a statement is tested on
/// a respelling: the same tree, a different text.
fn spaced(sql: &str) -> String {
    format!("{sql} ")
}

fn assert_unknown(left: &str, right: &str, opts: &ProveOptions, why: &str) {
    for (l, r) in [(left, right), (right, left)] {
        let result = prove_statements(l, r, opts);
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
        assert!(result.reason.contains(why), "{result:#?}");
    }
}

fn assert_proven(left: &str, right: &str, opts: &ProveOptions) {
    let result = prove_statements(left, right, opts);
    assert!(result.proven(), "{result:#?}");
}

// ------------------------------------------------------------------ VP-05.O2

#[test]
fn written_column_names_must_agree_even_when_names_are_not_compared() {
    // With compare_names = false the inner proof ignores names, but the tables differ.
    let opts = ProveOptions {
        compare_names: false,
        ..keyed()
    };
    assert_unknown(
        "CREATE TABLE d.out AS SELECT a AS x FROM t",
        "CREATE TABLE d.out AS SELECT a AS y FROM t",
        &opts,
        "name of output column 1",
    );
    // The inner path compares names case-insensitively; the stored column names differ.
    assert_unknown(
        "CREATE TABLE d.out AS SELECT a AS x FROM t",
        "CREATE TABLE d.out AS SELECT a AS X FROM t",
        &keyed(),
        "name of output column 1",
    );
    // INSERT writes by position: names do not matter, types do.
    assert_proven(
        "INSERT INTO d.out (v) SELECT a AS x FROM t",
        "INSERT INTO d.out (v) SELECT a AS y FROM t",
        &opts,
    );
}

/// The predicate proof rewrites `a` to `1`. Both columns are INT64 when `a` is declared INT64, which
/// only type inference (the `types` feature) shows. Without it the pair is refused, never proven.
#[cfg(feature = "types")]
fn assert_inferred_types_agree(left: &str, right: &str, opts: &ProveOptions) {
    assert_proven(left, right, opts);
}

#[cfg(not(feature = "types"))]
fn assert_inferred_types_agree(left: &str, right: &str, opts: &ProveOptions) {
    assert_unknown(left, right, opts, "type of output column 1");
}

#[test]
fn written_column_types_must_be_known_to_agree() {
    assert_inferred_types_agree(
        "CREATE TABLE d.out AS SELECT a AS x FROM t WHERE a = 1",
        "CREATE TABLE d.out AS SELECT 1 AS x FROM t WHERE a = 1",
        &keyed(),
    );
    assert_inferred_types_agree(
        "INSERT INTO d.x (v) SELECT a + 0 FROM t",
        "INSERT INTO d.x (v) SELECT 0 + a FROM t",
        &keyed(),
    );
    // The same projections over the same sources, or bare references to the same column,
    // need no declared types.
    for (l, r) in [
        (
            "INSERT INTO d.x (a) SELECT a FROM t WHERE a > 1 AND a > 0",
            "INSERT INTO d.x (a) SELECT a FROM t WHERE a > 1",
        ),
        (
            "CREATE TABLE d.x AS SELECT t.a, u.b FROM t JOIN u ON t.k = u.k WHERE t.a > 1 AND t.a > 0",
            "CREATE TABLE d.x AS SELECT t.a, u.b FROM u JOIN t ON t.k = u.k WHERE t.a > 1",
        ),
    ] {
        assert_proven(l, r, &ProveOptions::default());
    }
}

// ------------------------------------------------------------------ VP-06.O1

#[test]
fn identical_volatile_statements_are_not_proven() {
    for sql in [
        "UPDATE t SET a = CAST(RAND() * 10 AS INT64) WHERE TRUE",
        "INSERT INTO t (k, a) VALUES (1, CAST(RAND() * 10 AS INT64))",
        "DELETE FROM t WHERE RAND() < 0.5",
        "INSERT INTO t (k, a) VALUES ((SELECT ANY_VALUE(k) FROM t), 1)",
        "UPDATE t SET a = 1 WHERE k IN (SELECT k FROM t LIMIT 1)",
        "UPDATE t SET a = 1 WHERE k IN (SELECT k FROM t ORDER BY a LIMIT 1)",
        "DELETE FROM t WHERE a = (SELECT a FROM t ORDER BY a + 0 LIMIT 1 OFFSET 1)",
        "BEGIN DELETE FROM t WHERE RAND() < 0.5; END",
        "EXECUTE IMMEDIATE 'DELETE FROM t WHERE RAND() < 0.5'",
    ] {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
        assert!(result.reason.contains("deterministic"), "{result:#?}");
        let script = format!("SELECT 1 AS one; {sql}");
        let result = prove_statements(&script, &spaced(&script), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
    }
    // Deterministic identical statements stay proven; stable calls and routines are disclosed.
    for sql in [
        "UPDATE t SET a = a + 1 WHERE k > 1",
        "INSERT INTO t (k, a) VALUES (1, 2)",
        "DELETE FROM t WHERE k = 1",
        "TRUNCATE TABLE t",
        "DROP TABLE IF EXISTS d.old",
    ] {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert!(result.proven(), "{sql}: {result:#?}");
        assert!(result.assumptions.is_empty(), "{result:#?}");
    }
    let result = prove_statements(
        "UPDATE t SET a = 1 WHERE CURRENT_DATE() > '2020-01-01'",
        "UPDATE t SET a = 1 WHERE CURRENT_DATE() > '2020-01-01'",
        &keyed(),
    );
    assert!(result.proven(), "{result:#?}");
    assert!(result
        .assumptions
        .iter()
        .any(|a| a.contains("CURRENT_DATE")));
    let result = prove_statements("CALL d.p()", "CALL d.p()", &keyed());
    assert!(result.proven(), "{result:#?}");
    assert!(result
        .assumptions
        .iter()
        .any(|a| a == kumosql_prover::canonical::ROUTINE_ASSUMPTION));
}

#[test]
fn an_ordered_limit_in_a_statement_must_pick_a_unique_row() {
    // The key makes the row ordered first unique; without it, tied rows may be picked differently.
    let keyed_pick = "UPDATE t SET a = 1 WHERE k IN (SELECT k FROM t ORDER BY k LIMIT 1)";
    assert_proven(keyed_pick, keyed_pick, &keyed());
    let sql = "UPDATE t SET a = 1 WHERE a IN (SELECT a FROM t ORDER BY k LIMIT 1)";
    let result = prove_statements(sql, &spaced(sql), &ProveOptions::default());
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    assert!(result.reason.contains("deterministic"), "{result:#?}");
    let alike = ProveOptions {
        same_tie_breaking: true,
        ..ProveOptions::default()
    };
    let result = prove_statements(sql, &spaced(sql), &alike);
    assert!(result.proven(), "{result:#?}");
    assert!(
        result.assumptions.iter().any(|a| a.contains("LIMIT")),
        "{result:#?}"
    );
}

#[test]
fn rows_a_statement_reads_in_order_or_picks_must_not_depend_on_the_run() {
    // Each was proven with no assumption: a pipe LIMIT at the top of a statement's query, an
    // ARRAY outside queries and a FOR ... IN loop read rows in an order ties can change, and
    // system variables such as @@current_job_id differ between runs.
    for sql in [
        "UPDATE t SET a = 1 WHERE k IN (FROM t |> SELECT k |> LIMIT 1)",
        "UPDATE t SET a = 1 WHERE k IN (FROM t |> ORDER BY a |> SELECT k |> LIMIT 1)",
        "INSERT INTO t (k, a) VALUES (1, ARRAY(SELECT k FROM t)[OFFSET(0)])",
        "UPDATE t SET a = ARRAY(SELECT k FROM t AS s ORDER BY a)[OFFSET(0)] WHERE TRUE",
        "SET x = ARRAY(SELECT k FROM t)",
        "BEGIN DECLARE x INT64; FOR r IN (SELECT k FROM t ORDER BY a) DO SET x = r.k; END FOR; \
         INSERT INTO t (k, a) VALUES (x, 0); END",
        "INSERT INTO t (k, a) VALUES (1, @@current_job_id)",
        "UPDATE t SET a = (SELECT @@script.job_id) WHERE TRUE",
    ] {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
        assert!(result.reason.contains("deterministic"), "{result:#?}");
    }
    // An order on a unique key decides the rows' order; assigning a system variable reads none.
    for sql in [
        "UPDATE t SET a = ARRAY(SELECT k FROM t AS s ORDER BY k)[OFFSET(0)] WHERE TRUE",
        "FOR r IN (SELECT k FROM t ORDER BY k) DO INSERT INTO u (a) VALUES (r.k); END FOR",
        "SET @@dataset_id = 'x'",
    ] {
        assert_proven(sql, sql, &keyed());
    }
    // Ties broken alike in both runs are a recorded assumption.
    let alike = ProveOptions {
        same_tie_breaking: true,
        ..keyed()
    };
    let sql = "SET x = ARRAY(SELECT k FROM t ORDER BY a)";
    let result = prove_statements(sql, &spaced(sql), &alike);
    assert!(result.proven(), "{result:#?}");
    assert!(
        result.assumptions.iter().any(|a| a.contains("FOR ... IN")),
        "{result:#?}"
    );
}

#[test]
fn queries_a_statement_writes_must_be_deterministic() {
    // Each was proven with no assumption through the header route (VP-05) or the query gate
    // (VP-03.O1): a system variable differs between runs, an ARRAY(SELECT ...) without ORDER BY
    // builds its elements in an unspecified order, and an ORDER BY ... LIMIT over a column that
    // is not unique picks among tied rows the statement then writes.
    for sql in [
        "INSERT INTO u (a) SELECT @@current_job_id",
        "INSERT INTO u (a) SELECT k FROM t WHERE a = @@current_job_id",
        "INSERT INTO u (a) SELECT ARRAY(SELECT k FROM t)[OFFSET(0)]",
        "CREATE TABLE d.x AS SELECT TO_JSON_STRING(ARRAY(SELECT k FROM t)) AS j",
        "INSERT INTO u (a) SELECT k FROM t ORDER BY a LIMIT 1",
        "CREATE TABLE d.x AS SELECT k FROM t ORDER BY a LIMIT 1",
    ] {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
    }
    // The query gate refuses the same reads in a plain query comparison.
    for sql in [
        "SELECT @@current_job_id",
        "SELECT k FROM t WHERE a = (SELECT @@row_count)",
        "SELECT ARRAY(SELECT k FROM t)[OFFSET(0)]",
    ] {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
    }
    // An order on a unique key decides the pick and the elements' order.
    for sql in [
        "INSERT INTO u (a) SELECT ARRAY(SELECT k FROM t ORDER BY k)[OFFSET(0)]",
        "INSERT INTO u (a) SELECT k FROM t ORDER BY k LIMIT 1",
    ] {
        assert_proven(sql, sql, &keyed());
    }
    // Ties broken alike in both runs are a recorded assumption.
    let alike = ProveOptions {
        same_tie_breaking: true,
        ..keyed()
    };
    for (sql, site) in [
        (
            "INSERT INTO u (a) SELECT k FROM t ORDER BY a LIMIT 1",
            "LIMIT",
        ),
        (
            "INSERT INTO u (a) SELECT ARRAY(SELECT k FROM t)[OFFSET(0)]",
            "array order",
        ),
    ] {
        let result = prove_statements(sql, &spaced(sql), &alike);
        assert!(result.proven(), "{result:#?}");
        assert!(
            result
                .assumptions
                .iter()
                .any(|a| a.starts_with("rows that tie") && a.contains(site)),
            "{result:#?}"
        );
    }
}

#[test]
fn column_defaults_a_statement_writes_must_be_deterministic() {
    let with_defaults = |defaults: &[(&str, &str)]| ProveOptions {
        schema: Some(
            ProverSchema::new().with_table(
                "t",
                TableSchema::new(["k", "a"])
                    .with_types([("k", "INT64"), ("a", "STRING")])
                    .with_unique_key(["k"])
                    .with_defaults(defaults.iter().copied()),
            ),
        ),
        ..ProveOptions::default()
    };
    let omitting = [
        "INSERT INTO t (k) VALUES (1)",
        "INSERT INTO t (k) SELECT 1",
        "INSERT INTO t (k, a) VALUES (1, DEFAULT)",
        "INSERT INTO t VALUES (1, DEFAULT)",
        "UPDATE t SET a = DEFAULT WHERE TRUE",
        "MERGE t USING u ON t.k = u.k WHEN NOT MATCHED THEN INSERT (k) VALUES (u.k)",
        "BEGIN INSERT INTO t (k) VALUES (1); END",
    ];
    // A volatile default gives the omitted column a fresh value on each run. Each was proven
    // with no assumption.
    let volatile = with_defaults(&[("a", "GENERATE_UUID()")]);
    for sql in omitting {
        let result = prove_statements(sql, &spaced(sql), &volatile);
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.contains("GENERATE_UUID")),
            "{sql}: {result:#?}"
        );
    }
    // Defaults read from a JSON schema are judged the same way.
    let json = ProveOptions {
        schema: Some(
            ProverSchema::from_json(
                r#"{"tables": {"t": {"columns": ["K", "A"], "defaults": {"A": "RAND()"}}}}"#,
            )
            .unwrap(),
        ),
        ..ProveOptions::default()
    };
    let result = prove_statements(omitting[0], &spaced(omitting[0]), &json);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    // A statement that writes every column reads no default.
    assert_proven(
        "INSERT INTO t (k, a) VALUES (1, 'x')",
        "INSERT INTO t (k, a) VALUES (1, 'x')",
        &volatile,
    );
    // A stable default is disclosed like a stable call; known absent defaults need nothing.
    let stable = with_defaults(&[("a", "CAST(CURRENT_DATE() AS STRING)")]);
    let none = with_defaults(&[]);
    for sql in omitting {
        let result = prove_statements(sql, &spaced(sql), &stable);
        assert!(result.proven(), "{sql}: {result:#?}");
        assert!(
            result
                .assumptions
                .iter()
                .any(|a| a.contains("CURRENT_DATE")),
            "{sql}: {result:#?}"
        );
        let result = prove_statements(sql, &spaced(sql), &none);
        assert!(result.proven(), "{sql}: {result:#?}");
        assert!(
            !result.assumptions.iter().any(|a| a.contains("DEFAULT")),
            "{sql}: {result:#?}"
        );
    }
    // Unrecorded defaults are a disclosed premise.
    for sql in omitting {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert!(result.proven(), "{sql}: {result:#?}");
        assert!(
            result
                .assumptions
                .iter()
                .any(|a| a.contains("DEFAULT expressions")),
            "{sql}: {result:#?}"
        );
    }
    let result = prove_statements(
        "INSERT INTO t (a, k) VALUES ('x', 1)",
        "INSERT INTO t (a, k) VALUES ('x', 1)",
        &keyed(),
    );
    assert!(result.proven(), "{result:#?}");
    assert!(result.assumptions.is_empty(), "{result:#?}");
}

#[test]
fn views_a_statement_reads_must_be_deterministic() {
    let reading = [
        "INSERT INTO t (k, a) SELECT k, a FROM v",
        "DELETE FROM t WHERE k IN (SELECT k FROM v)",
        "UPDATE t SET a = v.a FROM v WHERE t.k = v.k",
        "MERGE t USING v ON t.k = v.k WHEN MATCHED THEN UPDATE SET a = v.a",
        "BEGIN DELETE FROM t WHERE k IN (SELECT k FROM v); END",
    ];
    // A view's body runs each time a statement reads it. Each was proven with no assumption,
    // although `v` may be a view whose body calls RAND(): the gate did not read view bodies.
    for sql in reading {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert!(result.proven(), "{sql}: {result:#?}");
        assert!(
            result.assumptions.iter().any(|a| a.contains("views")),
            "{sql}: {result:#?}"
        );
    }
    let with = |v: TableSchema| ProveOptions {
        schema: Some(
            ProverSchema::new()
                .with_table(
                    "t",
                    TableSchema::new(["k", "a"])
                        .with_types([("k", "INT64"), ("a", "INT64")])
                        .with_unique_key(["k"])
                        .with_base_table(),
                )
                .with_table("v", v)
                .with_table(
                    "w",
                    TableSchema::new(["k", "a"]).with_view_query("SELECT k, a FROM v"),
                ),
        ),
        ..ProveOptions::default()
    };
    // A recorded view body is judged like a query the statement holds, through other views.
    let volatile = with(
        TableSchema::new(["k", "a"])
            .with_view_query("SELECT k, CAST(RAND() * 10 AS INT64) AS a FROM t"),
    );
    for sql in reading.iter().map(|s| s.to_string()).chain(
        reading
            .iter()
            .map(|s| s.replace(" v", " w").replace("v.", "w.")),
    ) {
        let result = prove_statements(&sql, &spaced(&sql), &volatile);
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
        assert!(
            result.reason.contains("deterministic"),
            "{sql}: {result:#?}"
        );
    }
    let picked =
        with(TableSchema::new(["k", "a"]).with_view_query("SELECT k, a FROM t ORDER BY a LIMIT 1"));
    let result = prove_statements(reading[1], &spaced(reading[1]), &picked);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    let unreadable = with(TableSchema::new(["k", "a"]).with_view_query("SELECT FROM WHERE"));
    let result = prove_statements(reading[1], &spaced(reading[1]), &unreadable);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    let cyclic = with(TableSchema::new(["k", "a"]).with_view_query("SELECT k, a FROM w"));
    let result = prove_statements(reading[1], &spaced(reading[1]), &cyclic);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    // A deterministic view body, or a recorded table, needs no premise.
    for v in [
        TableSchema::new(["k", "a"]).with_view_query("SELECT k, a + 1 AS a FROM t"),
        TableSchema::new(["k", "a"]).with_base_table(),
    ] {
        for sql in reading {
            let result = prove_statements(sql, &spaced(sql), &with(v.clone()));
            assert!(result.proven(), "{sql}: {result:#?}");
            assert!(
                !result.assumptions.iter().any(|a| a.contains("views")),
                "{sql}: {result:#?}"
            );
        }
    }
    // Relation kinds read from a JSON schema are judged the same way.
    let json = ProveOptions {
        schema: Some(
            ProverSchema::from_json(
                r#"{"tables": {"t": {"columns": ["k", "a"], "kind": "table"},
                               "v": {"columns": ["k", "a"], "kind": {"view": "SELECT RAND() AS k, 1 AS a"}}}}"#,
            )
            .unwrap(),
        ),
        ..ProveOptions::default()
    };
    let result = prove_statements(reading[1], &spaced(reading[1]), &json);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
    // The relation a DML statement writes is a table: reading it needs no premise.
    let sql = "UPDATE t SET a = 1 WHERE k IN (SELECT k FROM t WHERE a > 0)";
    let result = prove_statements(sql, &spaced(sql), &keyed());
    assert!(result.proven(), "{result:#?}");
    assert!(result.assumptions.is_empty(), "{result:#?}");
}

#[test]
fn table_functions_in_identical_statements_are_not_proven() {
    // Each was proven with no assumption: the query paths refuse table functions, but the
    // statement gate did not read them, and ML.GENERATE_TEXT or VECTOR_SEARCH are not
    // deterministic.
    for sql in [
        "DELETE FROM t WHERE k IN (SELECT k FROM ML.GENERATE_TEXT(MODEL d.m, TABLE t))",
        "DELETE FROM t WHERE k IN (SELECT base.k FROM VECTOR_SEARCH(TABLE t, 'a', TABLE t, top_k => 1))",
        "UPDATE t SET a = 1 WHERE k IN (SELECT k FROM d.tvf(1))",
    ] {
        let result = prove_statements(sql, &spaced(sql), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
        assert!(result.reason.contains("deterministic"), "{result:#?}");
    }
}

#[test]
fn a_compound_statement_judges_ties_without_facts_its_own_statements_break() {
    // Alone, the declared key makes the window's order on `k` total.
    let first = "UPDATE t SET a = 1 WHERE a IN \
        (SELECT a FROM (SELECT a, ROW_NUMBER() OVER (ORDER BY k) AS rn FROM t) WHERE rn = 1)";
    assert_proven(first, first, &keyed());
    // An earlier statement of the block, or an earlier iteration of the loop, may duplicate `k`,
    // so two runs of the identical block may update different rows.
    for sql in [
        format!("BEGIN INSERT INTO t (k, a) VALUES (1, 2); {first}; END"),
        format!("LOOP {first}; INSERT INTO t (k, a) VALUES (1, 2); END LOOP"),
        format!("WHILE TRUE DO {first}; INSERT INTO t (k, a) VALUES (1, 2); END WHILE"),
        format!("IF TRUE THEN INSERT INTO t (k, a) VALUES (1, 2); {first}; END IF"),
    ] {
        let result = prove_statements(&sql, &spaced(&sql), &keyed());
        assert_eq!(
            result.status,
            EquivalenceStatus::Unknown,
            "{sql}: {result:#?}"
        );
    }
    // A statement's own write, and a write that only follows it, leave the key in place.
    for sql in [
        format!("BEGIN {first}; END"),
        format!(
            "BEGIN INSERT INTO u (k) VALUES (1); {first}; INSERT INTO t (k, a) VALUES (1, 2); END"
        ),
        format!("IF TRUE THEN {first}; ELSE INSERT INTO t (k, a) VALUES (1, 2); END IF"),
        format!("BEGIN {first}; EXCEPTION WHEN ERROR THEN SELECT 1; END"),
    ] {
        assert_proven(&sql, &sql, &keyed());
    }
    let handler =
        format!("BEGIN INSERT INTO t (k, a) VALUES (1, 2); EXCEPTION WHEN ERROR THEN {first}; END");
    let result = prove_statements(&handler, &spaced(&handler), &keyed());
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
}

// ------------------------------------------------------------------ VP-07.O2

#[test]
fn facts_broken_by_earlier_statements_are_not_used() {
    // The INSERT can duplicate `k`, so the later DISTINCT may no longer be redundant.
    let left = "INSERT INTO t (k, a) VALUES (1, 1); CREATE TABLE d.out AS SELECT DISTINCT k FROM t";
    let right = "INSERT INTO t (k, a) VALUES (1, 1); CREATE TABLE d.out AS SELECT k FROM t";
    for (l, r) in [(left, right), (right, left)] {
        let result = prove_statements(l, r, &keyed());
        assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:#?}");
        assert!(result.reason.starts_with("statement 2"), "{result:#?}");
        assert!(
            result.diagnostics.iter().any(|d| d.contains("(t)")),
            "{result:#?}"
        );
    }
    // Alone, or after statements that write other relations, the key is used.
    assert_proven(
        "CREATE TABLE d.out AS SELECT DISTINCT k FROM t",
        "CREATE TABLE d.out AS SELECT k FROM t",
        &keyed(),
    );
    assert_proven(
        "INSERT INTO u (k) VALUES (1); CREATE TABLE d.out AS SELECT DISTINCT k FROM t",
        "INSERT INTO u (k) VALUES (1); CREATE TABLE d.out AS SELECT k FROM t",
        &keyed(),
    );
    // A statement that may write anything drops every fact.
    assert_unknown(
        "CALL d.p(); CREATE TABLE d.out AS SELECT DISTINCT k FROM t",
        "CALL d.p(); CREATE TABLE d.out AS SELECT k FROM t",
        &keyed(),
        "statement 2",
    );
    // Column types survive an INSERT: the CTAS columns are still typed.
    assert_inferred_types_agree(
        "INSERT INTO t (k, a) VALUES (1, 1); CREATE TABLE d.out AS SELECT a AS x FROM t WHERE a = 1",
        "INSERT INTO t (k, a) VALUES (1, 1); CREATE TABLE d.out AS SELECT 1 AS x FROM t WHERE a = 1",
        &keyed(),
    );
}

#[test]
fn a_foreign_key_to_a_written_parent_is_dropped_however_the_parent_is_spelled() {
    // `ForeignKey` is public: a caller can spell the parent with backticks. Proofs resolve it
    // through `normalize_table_key`, so dropping the key must read the parent the same way.
    let schema = |parent: &str| ProveOptions {
        schema: Some(
            ProverSchema::new()
                .with_table(
                    "shop.orders",
                    TableSchema {
                        foreign_keys: vec![kumosql_prover::schema::ForeignKey {
                            columns: vec!["customer_id".into()],
                            parent: parent.into(),
                            parent_columns: vec!["id".into()],
                        }],
                        ..TableSchema::new(["id", "customer_id"])
                            .with_types([("id", "INT64"), ("customer_id", "INT64")])
                            .with_not_null(["id", "customer_id"])
                    },
                )
                .with_table(
                    "shop.customers",
                    TableSchema::new(["id", "name"])
                        .with_types([("id", "INT64")])
                        .with_not_null(["id"])
                        .with_unique_key(["id"]),
                ),
        ),
        ..ProveOptions::default()
    };
    let left =
        "SELECT o.id, c.name FROM shop.orders o LEFT JOIN shop.customers c ON o.customer_id = c.id";
    let right =
        "SELECT o.id, c.name FROM shop.orders o JOIN shop.customers c ON o.customer_id = c.id";
    for parent in ["shop.customers", "`shop.customers`", "`shop`.customers"] {
        // Alone, the foreign key proves the LEFT JOIN inner.
        assert_proven(left, right, &schema(parent));
        // After the parent's rows may change, it does not.
        let delete = "DELETE FROM shop.customers WHERE id = 1; ";
        for (l, r) in [(left, right), (right, left)] {
            let result = prove_statements(
                &format!("{delete}{l}"),
                &format!("{delete}{r}"),
                &schema(parent),
            );
            assert!(!result.proven(), "{parent}: {result:#?}");
        }
    }
}

// ------------------------------------------------------------------ VP-05.O1

#[test]
fn stored_views_need_proofs_without_declared_facts() {
    let result = prove_statements(
        "CREATE VIEW d.v AS SELECT DISTINCT k FROM t",
        "CREATE VIEW d.v AS SELECT k FROM t",
        &keyed(),
    );
    // Without the key the views differ on some database: a refutation of the stored definitions.
    assert_ne!(result.status, EquivalenceStatus::Proven, "{result:#?}");
    assert!(result
        .diagnostics
        .iter()
        .any(|d| d == kumosql_prover::equivalence::VIEW_FACTS_NOTE));
    // The same pair as a table is a snapshot of today's data, where the key holds.
    assert_proven(
        "CREATE TABLE d.v AS SELECT DISTINCT k FROM t",
        "CREATE TABLE d.v AS SELECT k FROM t",
        &keyed(),
    );
    // A view proof that needs no fact stays proven.
    assert_proven(
        "CREATE OR REPLACE VIEW d.v AS SELECT a FROM t WHERE NOT (a = 1 OR a = 2)",
        "CREATE OR REPLACE VIEW d.v AS SELECT a FROM t WHERE a NOT IN (1, 2)",
        &keyed(),
    );
}

fn qualified_orders() -> ProveOptions {
    ProveOptions {
        schema: Some(
            ProverSchema::new().with_table(
                "shop.orders",
                TableSchema::new(["k", "a"])
                    .with_types([("k", "INT64"), ("a", "INT64")])
                    .with_unique_key(["k"]),
            ),
        ),
        ..ProveOptions::default()
    }
}

/// `${ref("shop", "orders")}` and `shop.orders` name the same stored table. The reference is
/// masked to a sentinel name whose schema entry copies `shop.orders`; a write through the literal
/// name must drop the copy's facts too.
#[test]
fn a_literal_write_breaks_the_facts_of_a_reference_to_the_same_table() {
    let left = "INSERT INTO shop.orders (k, a) VALUES (1, 1); \
                CREATE TABLE shop.out AS SELECT DISTINCT k FROM ${ref(\"shop\", \"orders\")}";
    let right = "INSERT INTO shop.orders (k, a) VALUES (1, 1); \
                 CREATE TABLE shop.out AS SELECT k FROM ${ref(\"shop\", \"orders\")}";
    for (l, r) in [(left, right), (right, left)] {
        let result = prove_statements(l, r, &qualified_orders());
        assert!(!result.proven(), "{result:#?}");
    }
    // Control: with no earlier write the key is used.
    let alone = prove_statements(
        "CREATE TABLE shop.out AS SELECT DISTINCT k FROM ${ref(\"shop\", \"orders\")}",
        "CREATE TABLE shop.out AS SELECT k FROM ${ref(\"shop\", \"orders\")}",
        &qualified_orders(),
    );
    assert!(alone.proven(), "{alone:#?}");
}

/// A scoped key whose scope calls a persistent UDF is a fact about the table and the UDF. An
/// earlier `CREATE OR REPLACE FUNCTION` replaces the UDF, so the key may no longer hold: with the
/// new body `TRUE`, two customers rows with `customer_id = 1` that the old body excluded now
/// both match and duplicate the order.
#[test]
fn a_scope_that_calls_a_replaced_routine_is_not_used() {
    let customers = TableSchema::new(["customer_id", "status"])
        .with_types([("customer_id", "INT64"), ("status", "STRING")])
        .with_scoped_unique_key(
            ScopedUniqueKey::new(["customer_id"], ["d.is_active(status)"]).unwrap(),
        );
    let opts = ProveOptions::default().with_schema(
        ProverSchema::new()
            .with_table(
                "orders",
                TableSchema::new(["order_id", "customer_id"])
                    .with_types([("order_id", "INT64"), ("customer_id", "INT64")])
                    .with_not_null(["order_id", "customer_id"]),
            )
            .with_table("customers", customers),
    );
    let joined = "SELECT o.order_id FROM orders o \
                  LEFT JOIN customers c ON o.customer_id = c.customer_id AND d.is_active(c.status)";
    // Same routine calls per statement, as `script_routine_calls_match` requires.
    let base = "SELECT o.order_id FROM orders o WHERE d.is_active('x') OR TRUE";
    let redefine = "CREATE OR REPLACE FUNCTION d.is_active(s STRING) AS (TRUE); ";
    for (l, r) in [(joined, base), (base, joined)] {
        let result = prove_statements(&format!("{redefine}{l}"), &format!("{redefine}{r}"), &opts);
        assert!(!result.proven(), "{result:#?}");
    }
}
