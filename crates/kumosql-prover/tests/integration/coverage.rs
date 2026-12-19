//! Constructs the prover reads that refactors commonly keep unchanged: `SELECT * REPLACE`,
//! `FULL JOIN ... USING`, and tie-dependent constructs under the opt-in tie-breaking assumption.
//! Each positive case has the negative cases that keep it honest.

use kumosql_prover::smt::SAME_TIE_BREAKING_ASSUMPTION;
use kumosql_prover::*;

fn prove(a: &str, b: &str) -> EquivalenceResult {
    prove_equivalent(a, b, &ProveOptions::default())
}

fn prove_ties(a: &str, b: &str) -> EquivalenceResult {
    prove_equivalent(
        a,
        b,
        &ProveOptions {
            same_tie_breaking: true,
            ..ProveOptions::default()
        },
    )
}

fn schema() -> ProverSchema {
    ProverSchema::new()
        .with_table("a", TableSchema::new(["id", "k", "x", "y"]))
        .with_table("b", TableSchema::new(["id", "k", "z"]))
}

// ------------------------------------------------------------- SELECT * REPLACE

#[test]
fn star_replace_is_read() {
    let r = prove(
        "SELECT * REPLACE (x + 1 AS x) FROM a WHERE y = 2 AND id > 0",
        "SELECT * REPLACE (x + 1 AS x) FROM a WHERE id > 0 AND y = 2",
    );
    assert!(r.proven(), "{r:#?}");
    // the replacing expression is read like any other: columns and aliases are renamed
    let r = prove(
        "SELECT t.* REPLACE (UPPER(t.y) AS y) FROM a AS t WHERE t.x > 0",
        "SELECT s.* REPLACE (UPPER(s.y) AS y) FROM a AS s WHERE s.x > 0",
    );
    assert!(r.proven(), "{r:#?}");
    // with and without a schema
    let r = prove_equivalent(
        "SELECT * REPLACE (x + 1 AS x) FROM a WHERE y = 2 AND id > 0",
        "SELECT * REPLACE (x + 1 AS x) FROM a WHERE id > 0 AND y = 2",
        &ProveOptions::default().with_schema(schema()),
    );
    assert!(r.proven(), "{r:#?}");
}

#[test]
fn star_replace_differences_are_not_proven() {
    // another replacing expression
    assert!(!prove(
        "SELECT * REPLACE (x + 1 AS x) FROM a",
        "SELECT * REPLACE (x + 2 AS x) FROM a",
    )
    .proven());
    // another replaced column
    assert!(!prove(
        "SELECT * REPLACE (x + 1 AS x) FROM a",
        "SELECT * REPLACE (x + 1 AS y) FROM a",
    )
    .proven());
    // replacing versus not replacing
    assert!(!prove("SELECT * REPLACE (x + 1 AS x) FROM a", "SELECT * FROM a",).proven());
    // a replacing expression reads the FROM column, not another table's
    assert!(!prove(
        "SELECT a.* REPLACE (a.x + 1 AS x) FROM a JOIN b ON a.id = b.id",
        "SELECT a.* REPLACE (b.id + 1 AS x) FROM a JOIN b ON a.id = b.id",
    )
    .proven());
    // a replaced name used by ORDER BY / GROUP BY / HAVING means the replaced value, which is
    // not modelled: the query is refused rather than read as the input column
    for tail in ["ORDER BY x LIMIT 1", "GROUP BY x", "QUALIFY x > 1"] {
        let sql = format!("SELECT * REPLACE (x * x AS x) FROM a {tail}");
        let r = prove(&sql, &format!("{sql} "));
        assert!(!r.proven(), "{sql}\n{r:#?}");
    }
}

// ------------------------------------------------------------- FULL JOIN USING

#[test]
fn full_join_using_is_read() {
    let r = prove(
        "SELECT k, a.x, b.z FROM a FULL JOIN b USING (k) WHERE a.x > 1 AND b.z < 5",
        "SELECT k, a.x, b.z FROM a FULL JOIN b USING (k) WHERE b.z < 5 AND a.x > 1",
    );
    assert!(r.proven(), "{r:#?}");
    // USING is ON plus the merged column COALESCE(l.k, r.k)
    let r = prove(
        "SELECT k, a.x FROM a FULL JOIN b USING (k)",
        "SELECT COALESCE(a.k, b.k) AS k, a.x FROM a FULL JOIN b ON a.k = b.k",
    );
    assert!(r.proven(), "{r:#?}");
    // a chain keeps one merged column
    let r = prove(
        "SELECT k FROM a FULL JOIN b USING (k) FULL JOIN c USING (k)",
        "SELECT COALESCE(a.k, b.k, c.k) AS k FROM a FULL JOIN b ON a.k = b.k FULL JOIN c ON COALESCE(a.k, b.k) = c.k",
    );
    assert!(r.proven(), "{r:#?}");
}

#[test]
fn full_join_using_differences_are_not_proven() {
    // the merged column is not either side's column
    assert!(!prove(
        "SELECT k FROM a FULL JOIN b USING (k)",
        "SELECT a.k AS k FROM a FULL JOIN b ON a.k = b.k",
    )
    .proven());
    assert!(!prove(
        "SELECT k FROM a FULL JOIN b USING (k)",
        "SELECT b.k AS k FROM a FULL JOIN b ON a.k = b.k",
    )
    .proven());
    // the join kind matters
    for other in ["LEFT", "RIGHT", "INNER"] {
        let r = prove(
            "SELECT k, a.x FROM a FULL JOIN b USING (k)",
            &format!("SELECT k, a.x FROM a {other} JOIN b USING (k)"),
        );
        assert!(!r.proven(), "{other}\n{r:#?}");
    }
    // another joined column
    assert!(!prove(
        "SELECT k FROM a FULL JOIN b USING (k)",
        "SELECT k FROM a FULL JOIN b USING (id)",
    )
    .proven());
    // RIGHT JOIN merges the right column, LEFT JOIN the left one
    assert!(!prove(
        "SELECT k FROM a RIGHT JOIN b USING (k)",
        "SELECT k FROM a LEFT JOIN b USING (k)",
    )
    .proven());
    // a filter on a column of the nullable side does not turn a FULL JOIN into an inner join
    // unless it rejects NULLs on both sides
    assert!(!prove(
        "SELECT k FROM a FULL JOIN b USING (k) WHERE a.x > 1",
        "SELECT k FROM a JOIN b USING (k) WHERE a.x > 1",
    )
    .proven());
}

#[test]
fn using_left_side_names_the_remedy() {
    // three tables of unknown columns: the owner of k cannot be told without a schema
    let sql = "SELECT a.x FROM a JOIN b ON a.id = b.id JOIN c USING (k)";
    let r = prove(sql, &format!("{sql} "));
    assert!(!r.proven());
    assert!(r.reason.contains("schema"), "{}", r.reason);
}

// ------------------------------------------------------------- tie-dependent constructs

const TIE_PAIRS: [(&str, &str); 5] = [
    (
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a WHERE x > 1 AND y = 2",
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a WHERE y = 2 AND x > 1",
    ),
    (
        "SELECT id, LAG(x) OVER (PARTITION BY k ORDER BY y) AS prev FROM a WHERE x > 1 AND y = 2",
        "SELECT id, LAG(x) OVER (PARTITION BY k ORDER BY y) AS prev FROM a WHERE y = 2 AND x > 1",
    ),
    (
        "SELECT k, ANY_VALUE(x) AS f FROM a WHERE x > 1 AND y = 2 GROUP BY k",
        "SELECT k, ANY_VALUE(x) AS f FROM a WHERE y = 2 AND x > 1 GROUP BY k",
    ),
    (
        "SELECT k, ARRAY_AGG(x ORDER BY y LIMIT 1)[OFFSET(0)] AS f FROM a WHERE x > 1 AND y = 2 GROUP BY k",
        "SELECT k, ARRAY_AGG(x ORDER BY y LIMIT 1)[OFFSET(0)] AS f FROM a WHERE y = 2 AND x > 1 GROUP BY k",
    ),
    (
        "SELECT t.id FROM (SELECT id FROM a ORDER BY x LIMIT 5) t WHERE t.id > 1 AND t.id < 9",
        "SELECT t.id FROM (SELECT id FROM a ORDER BY x LIMIT 5) t WHERE t.id < 9 AND t.id > 1",
    ),
];

#[test]
fn tie_dependent_constructs_stay_unproven_by_default() {
    for (l, r) in TIE_PAIRS {
        let result = prove(l, r);
        assert!(!result.proven(), "{l}\n{result:#?}");
        // and say what would settle them
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.contains("same_tie_breaking")),
            "{l}\n{result:#?}"
        );
    }
}

#[test]
fn tie_dependent_constructs_prove_under_the_tie_assumption() {
    for (l, r) in TIE_PAIRS {
        let result = prove_ties(l, r);
        assert!(result.proven(), "{l}\n{result:#?}");
        assert!(
            result
                .assumptions
                .iter()
                .any(|a| a.starts_with(SAME_TIE_BREAKING_ASSUMPTION)),
            "{l}\n{result:#?}"
        );
    }
}

#[test]
fn the_tie_assumption_never_proves_a_difference() {
    // another ordering, partition, filter, function, frame or aggregated value
    let cases = [
        (
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a",
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY y) AS rn FROM a",
        ),
        (
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a",
            "SELECT id, ROW_NUMBER() OVER (ORDER BY x) AS rn FROM a",
        ),
        (
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a",
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC) AS rn FROM a",
        ),
        (
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a WHERE x > 1",
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a WHERE x > 2",
        ),
        (
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn FROM a",
            "SELECT id, RANK() OVER (PARTITION BY k ORDER BY x) AS rn FROM a",
        ),
        (
            "SELECT k, ANY_VALUE(x) AS f FROM a GROUP BY k",
            "SELECT k, ANY_VALUE(y) AS f FROM a GROUP BY k",
        ),
        (
            "SELECT t.id FROM (SELECT id FROM a ORDER BY x LIMIT 5) t",
            "SELECT t.id FROM (SELECT id FROM a ORDER BY x LIMIT 6) t",
        ),
        (
            "SELECT t.id FROM (SELECT id FROM a ORDER BY x LIMIT 5) t",
            "SELECT t.id FROM (SELECT id FROM a ORDER BY y LIMIT 5) t",
        ),
        // a filter above the window is not a filter below it
        (
            "SELECT * FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY x) AS rn FROM a) WHERE id > 5",
            "SELECT id, ROW_NUMBER() OVER (ORDER BY x) AS rn FROM a WHERE id > 5",
        ),
        (
            "SELECT * FROM (SELECT id FROM a ORDER BY x LIMIT 5) WHERE id > 5",
            "SELECT id FROM (SELECT id FROM a WHERE id > 5 ORDER BY x LIMIT 5)",
        ),
    ];
    for (l, r) in cases {
        let result = prove_ties(l, r);
        assert!(!result.proven(), "{l}\n{r}\n{result:#?}");
    }
}

#[test]
fn the_tie_assumption_does_not_reach_volatile_calls() {
    for sql in [
        "SELECT id, RAND() AS r FROM a",
        "SELECT id, ROW_NUMBER() OVER (ORDER BY RAND()) AS rn FROM a",
        "SELECT APPROX_COUNT_DISTINCT(x) AS n FROM a",
        "SELECT id FROM a LIMIT 3",
    ] {
        let result = prove_ties(sql, &format!("{sql} "));
        assert!(!result.proven(), "{sql}\n{result:#?}");
    }
}

#[test]
fn a_declared_key_still_decides_without_the_assumption() {
    let schema = ProverSchema::new().with_table(
        "a",
        TableSchema::new(["id", "k", "x", "y"]).with_unique_key(["id"]),
    );
    let r = prove_equivalent(
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY id) AS rn FROM a WHERE x > 1 AND y = 2",
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY id) AS rn FROM a WHERE y = 2 AND x > 1",
        &ProveOptions::default().with_schema(schema),
    );
    assert!(r.proven(), "{r:#?}");
    assert!(
        !r.assumptions
            .iter()
            .any(|a| a.starts_with(SAME_TIE_BREAKING_ASSUMPTION)),
        "{r:#?}"
    );
}
