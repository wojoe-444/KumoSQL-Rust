//! Assertion mining (#59): each recognized shape with its near-misses, which must not yield a
//! stronger fact. Semantics are checked by replaying the mined facts on small in-memory tables.

use std::collections::BTreeMap;

use kumosql_analysis::assertion_facts::*;
use kumosql_facts::{
    admit, col, lit, row, AdmissionContext, Fact, Instance, Matching, Predicate, SelectionPolicy,
    Status, UnknownHandling, Value,
};
use kumosql_pipeline::{load_from_files, DisabledState};

fn resolve(t: &str) -> Option<String> {
    Some(t.to_lowercase())
}

fn mine(sql: &str) -> SqlMining {
    mine_violation_sql(sql, &resolve)
}

fn facts(sql: &str) -> Vec<Fact> {
    mine(sql).recognized.into_iter().map(|r| r.fact).collect()
}

fn codes(sql: &str) -> Vec<UnminedCode> {
    mine(sql).declined.iter().map(|d| d.code).collect()
}

/// Nothing was mined and exactly `code` was declined.
fn declined(sql: &str, code: UnminedCode) {
    let m = mine(sql);
    assert!(
        m.recognized.is_empty(),
        "must not yield a fact: {sql}\n{:?}",
        m.recognized
    );
    assert_eq!(
        m.declined.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![code],
        "{sql}"
    );
}

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

// ------------------------------------------------------------------------ duplicate keys

#[test]
fn duplicate_key_group_by_having() {
    for having in [
        "COUNT(*) > 1",
        "COUNT(1) > 1",
        "COUNT(*) >= 2",
        "1 < COUNT(*)",
        "(COUNT(*) > 1)",
    ] {
        let sql = format!("SELECT k, COUNT(*) AS n FROM p.d.t GROUP BY k HAVING {having}");
        assert_eq!(facts(&sql), vec![unique("p.d.t", &["k"])], "{sql}");
    }
    let m = mine("SELECT a, b FROM p.d.t AS x GROUP BY x.a, b, a HAVING COUNT(*) > 1");
    assert_eq!(m.recognized[0].fact, unique("p.d.t", &["a", "b"]));
    assert_eq!(m.recognized[0].shape, Shape::DuplicateKey);
}

#[test]
fn duplicate_key_is_null_safe_like_group_by() {
    let f = &facts("SELECT k FROM t GROUP BY k HAVING COUNT(*) > 1")[0];
    let two_nulls = Instance::new().with_rows(
        "t",
        vec![
            row([("k", kumosql_facts::Value::Null)]),
            row([("k", kumosql_facts::Value::Null)]),
        ],
    );
    // GROUP BY puts both NULLs in one group, so the check lists them: the fact must too.
    assert!(!f.holds_in(&two_nulls).unwrap());
    match f {
        Fact::Unique(u) => assert_eq!(u.matching, Matching::NullSafe),
        other => panic!("{other:?}"),
    }
}

#[test]
fn duplicate_key_derived_table_form_dataform_generates() {
    let sql = "SELECT * FROM (SELECT a, b, COUNT(1) AS index_row_count FROM `p.d.t` GROUP BY a, b) WHERE index_row_count > 1";
    assert_eq!(facts(sql), vec![unique("p.d.t", &["a", "b"])]);
}

#[test]
fn duplicate_key_wrapped_requires_an_unambiguous_count_reference() {
    // With two rows for k = 1, fake.n is still zero and the assertion passes.
    let inner = "SELECT k, STRUCT(0 AS n) AS fake, COUNT(*) AS n FROM t GROUP BY k";
    for reference in ["n", "g.n", "G.N"] {
        let sql = format!("SELECT * FROM ({inner}) AS g WHERE {reference} > 1");
        assert_eq!(facts(&sql), vec![unique("t", &["k"])], "{sql}");
    }
    for reference in ["fake.n", "wrong.n", "g.fake.n"] {
        let sql = format!("SELECT * FROM ({inner}) AS g WHERE {reference} > 1");
        declined(&sql, UnminedCode::UnsupportedHaving);
    }
    declined(
        &format!("SELECT * FROM ({inner}) WHERE fake.n > 1"),
        UnminedCode::UnsupportedHaving,
    );
    declined(
        &format!("SELECT * FROM ({inner}) AS fake WHERE fake.n > 1"),
        UnminedCode::UnsupportedHaving,
    );
    declined(
        "SELECT * FROM (SELECT k, COUNT(*) AS n, 0 AS N FROM t GROUP BY k) AS g WHERE g.n > 1",
        UnminedCode::UnsupportedHaving,
    );
    declined(
        "SELECT * FROM (SELECT COUNT(*) AS n, * FROM t GROUP BY k) AS g WHERE n > 1",
        UnminedCode::UnsupportedHaving,
    );
}

#[test]
fn duplicate_key_with_where_is_scoped_not_whole_table() {
    let m = mine("SELECT k FROM t WHERE status = 'open' GROUP BY k HAVING COUNT(*) > 1");
    let f = &m.recognized[0].fact;
    let whole = unique("t", &["k"]);
    assert_ne!(f, &whole, "a filtered check is not the whole-table key");
    let scoped = Fact::unique("t")
        .columns(["k"])
        .filter(Predicate::eq(col("status"), lit("open")))
        .build()
        .unwrap();
    assert_eq!(f, &scoped);
    // closed rows may repeat the key; two open rows may not
    let rows = |a: &str, b: &str| {
        Instance::new().with_rows(
            "t",
            vec![
                row([("k", Value::from(1)), ("status", Value::from(a))]),
                row([("k", Value::from(1)), ("status", Value::from(b))]),
            ],
        )
    };
    assert!(f.holds_in(&rows("closed", "closed")).unwrap());
    assert!(f.holds_in(&rows("open", "closed")).unwrap());
    assert!(!f.holds_in(&rows("open", "open")).unwrap());
}

#[test]
fn duplicate_key_near_misses() {
    let base = "SELECT k FROM t GROUP BY k HAVING COUNT(*) > 1";
    declined(&format!("{base} LIMIT 10"), UnminedCode::Limit);
    declined(
        "SELECT DISTINCT k FROM t GROUP BY k HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedSelect,
    );
    // DISTINCT underneath hides the duplicates this check is about
    declined(
        "SELECT k FROM (SELECT DISTINCT k FROM t) GROUP BY k HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedSource,
    );
    declined(
        "SELECT k FROM t GROUP BY k HAVING COUNT(*) > 2",
        UnminedCode::UnsupportedHaving,
    );
    // "the group has a row" is not a duplicate test; it is read as a wrapper, and with no WHERE it
    // lists every row
    declined(
        "SELECT k FROM t GROUP BY k HAVING COUNT(*) > 0",
        UnminedCode::NoWhere,
    );
    declined("SELECT k FROM t GROUP BY k", UnminedCode::NoWhere);
    declined(
        "SELECT k FROM t GROUP BY k HAVING COUNT(*) > 1 AND k > 3",
        UnminedCode::UnsupportedHaving,
    );
    declined(
        "SELECT UPPER(k) FROM t GROUP BY UPPER(k) HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedGrouping,
    );
    declined(
        "SELECT k FROM t GROUP BY 1 HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedGrouping,
    );
    declined(
        "SELECT UPPER(k) AS k FROM t GROUP BY k HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedGrouping,
    );
    declined(
        "SELECT k FROM t GROUP BY ALL HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedGrouping,
    );
    declined(
        "SELECT k FROM t JOIN u ON t.k = u.k GROUP BY k HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedSource,
    );
    // a filter that cannot be stated exactly is not dropped
    declined(
        "SELECT k FROM t WHERE LOWER(s) = 'x' GROUP BY k HAVING COUNT(*) > 1",
        UnminedCode::UnsupportedPredicate,
    );
    // a further condition on the grouped rows is a partial check
    declined(
        "SELECT * FROM (SELECT k, COUNT(*) AS n FROM t GROUP BY k) WHERE n > 1 AND k > 5",
        UnminedCode::UnrecognizedShape,
    );
    declined(
        "SELECT * FROM (SELECT k, COUNT(*) AS n FROM t GROUP BY k HAVING k > 5) WHERE n > 1",
        UnminedCode::UnsupportedHaving,
    );
}

#[test]
fn count_of_a_column_skips_null_keys() {
    // COUNT(k) is 0 for the NULL group, so NULL keys may repeat: SQL matching, not null-safe.
    let f = &facts("SELECT k FROM t GROUP BY k HAVING COUNT(k) > 1")[0];
    match f {
        Fact::Unique(u) => assert_eq!(u.matching, Matching::Sql),
        other => panic!("{other:?}"),
    }
    let nulls = Instance::new().with_rows(
        "t",
        vec![
            row([("k", kumosql_facts::Value::Null)]),
            row([("k", kumosql_facts::Value::Null)]),
        ],
    );
    assert!(f.holds_in(&nulls).unwrap());
    // for several columns no matching expresses it
    declined(
        "SELECT a, b FROM t GROUP BY a, b HAVING COUNT(a) > 1",
        UnminedCode::CountOfColumn,
    );
}

#[test]
fn count_distinct_is_not_a_functional_dependency() {
    declined(
        "SELECT k FROM t GROUP BY k HAVING COUNT(DISTINCT v) > 1",
        UnminedCode::FunctionalDependencyNullMix,
    );
}

// ------------------------------------------------------------------------ null checks

#[test]
fn null_check_single_and_or() {
    assert_eq!(
        facts("SELECT * FROM t WHERE c IS NULL"),
        vec![not_null("t", "c")]
    );
    // either column NULL lists the row, so both must be non-null
    assert_eq!(
        facts("SELECT * FROM t WHERE a IS NULL OR b IS NULL"),
        vec![not_null("t", "a"), not_null("t", "b")]
    );
}

#[test]
fn null_check_union_all_as_dataform_writes_it() {
    let sql = "SELECT 'a' AS failing_row_condition, * FROM `p.d.t` WHERE a IS NULL \
               UNION ALL SELECT 'b' AS failing_row_condition, * FROM `p.d.t` WHERE b IS NULL";
    assert_eq!(
        facts(sql),
        vec![not_null("p.d.t", "a"), not_null("p.d.t", "b")]
    );
}

#[test]
fn union_branches_are_read_one_by_one() {
    let m =
        mine("SELECT * FROM t WHERE a IS NULL UNION ALL SELECT * FROM t WHERE b IS NULL LIMIT 5");
    assert!(m.recognized.is_empty());
    // a branch that is not understood does not take the others with it
    let m = mine("SELECT * FROM t WHERE a IS NULL UNION ALL SELECT * FROM t WHERE LOWER(b) = 'x'");
    assert_eq!(m.recognized.len(), 1);
    assert_eq!(m.recognized[0].fact, not_null("t", "a"));
    assert_eq!(m.declined.len(), 1);
}

#[test]
fn null_check_with_filter_keeps_the_scope() {
    let f = &facts("SELECT * FROM t WHERE c IS NULL AND status = 'paid'")[0];
    assert_ne!(f, &not_null("t", "c"), "the check covers paid rows only");
    let scoped = Fact::not_null("t", "c")
        .filter(Predicate::eq(col("status"), lit("paid")))
        .build()
        .unwrap();
    assert_eq!(f, &scoped);
    let pending_null = Instance::new().with_rows(
        "t",
        vec![row([
            ("c", kumosql_facts::Value::Null),
            ("status", kumosql_facts::Value::from("pending")),
        ])],
    );
    assert!(f.holds_in(&pending_null).unwrap());
    // a filter that cannot be stated is not dropped
    declined(
        "SELECT * FROM t WHERE c IS NULL AND LOWER(status) = 'paid'",
        UnminedCode::UnsupportedPredicate,
    );
}

#[test]
fn null_check_near_misses() {
    declined(
        "SELECT * FROM t WHERE c IS NULL LIMIT 1",
        UnminedCode::Limit,
    );
    declined(
        "SELECT * FROM t WHERE c IS NULL LIMIT 1 OFFSET 1",
        UnminedCode::Limit,
    );
}

#[test]
fn both_null_is_not_two_not_nulls() {
    // `a IS NULL AND b IS NULL` lists rows with both NULL: a may be NULL if b is not.
    let fs = facts("SELECT * FROM t WHERE a IS NULL AND b IS NULL");
    assert_eq!(fs.len(), 1);
    assert!(!fs.contains(&not_null("t", "a")) && !fs.contains(&not_null("t", "b")));
    let a_null = Instance::new().with_rows(
        "t",
        vec![row([
            ("a", kumosql_facts::Value::Null),
            ("b", kumosql_facts::Value::from(1)),
        ])],
    );
    assert!(fs[0].holds_in(&a_null).unwrap());
}

#[test]
fn nullable_sentinel_check_states_both_halves() {
    // `c IS NULL OR c = ''` lists NULLs and empty strings: non-null, and not the empty string.
    let fs = facts("SELECT * FROM t WHERE c IS NULL OR c = ''");
    assert_eq!(fs.len(), 2);
    assert!(fs.contains(&not_null("t", "c")));
    let other = fs.iter().find(|f| **f != not_null("t", "c")).unwrap();
    for (v, ok) in [("x", true), ("", false)] {
        let inst = Instance::new().with_rows("t", vec![row([("c", v)])]);
        assert_eq!(other.holds_in(&inst).unwrap(), ok, "{v:?}");
    }
}

// ------------------------------------------------------------------ row conditions

#[test]
fn row_violation_is_not_the_condition_with_unknown_permitted() {
    let m = mine("SELECT * FROM t WHERE amount < 0");
    assert_eq!(m.recognized[0].shape, Shape::RowViolation);
    let f = &m.recognized[0].fact;
    match f {
        Fact::RowPredicate(p) => assert_eq!(p.unknown, UnknownHandling::Permitted),
        other => panic!("{other:?}"),
    }
    for (amount, ok) in [(5, true), (0, true), (-1, false)] {
        let inst = Instance::new().with_rows("t", vec![row([("amount", amount)])]);
        assert_eq!(f.holds_in(&inst).unwrap(), ok, "{amount}");
    }
    // a NULL amount is not listed by `WHERE amount < 0`, so the fact does not forbid it
    let null = Instance::new().with_rows("t", vec![row([("amount", kumosql_facts::Value::Null)])]);
    assert!(f.holds_in(&null).unwrap());
}

#[test]
fn row_violation_not_condition_is_the_condition() {
    // what Dataform writes for rowConditions
    let f =
        &facts("SELECT 'amount >= 0' AS failing_row_condition, * FROM t WHERE NOT (amount >= 0)")
            [0];
    let want = Fact::row_predicate("t", Predicate::ge(col("amount"), lit(0)))
        .unknown_permitted()
        .build()
        .unwrap();
    assert_eq!(f, &want);
}

#[test]
fn row_violation_near_misses() {
    declined("SELECT * FROM t", UnminedCode::NoWhere);
    declined(
        "SELECT * FROM t WHERE amount < 0 LIMIT 3",
        UnminedCode::Limit,
    );
    declined(
        "SELECT * FROM t WHERE LOWER(name) = 'x'",
        UnminedCode::UnsupportedPredicate,
    );
    declined(
        "SELECT * FROM t WHERE name LIKE 'a%'",
        UnminedCode::UnsupportedPredicate,
    );
    declined(
        "SELECT * FROM t WHERE amount > 1.5",
        UnminedCode::UnsupportedPredicate,
    );
    declined(
        "SELECT * FROM t WHERE created < DATE '2020-01-01'",
        UnminedCode::UnsupportedPredicate,
    );
    declined(
        "SELECT * FROM t WHERE amount < (SELECT MAX(x) FROM u)",
        UnminedCode::UnsupportedPredicate,
    );
    declined(
        "SELECT * FROM t FOR SYSTEM_TIME AS OF TIMESTAMP '2020-01-01' WHERE c IS NULL",
        UnminedCode::TimeTravelOrSample,
    );
    declined(
        "WITH t AS (SELECT 1 AS c) SELECT * FROM t WHERE c IS NULL",
        UnminedCode::WithClause,
    );
    // an aggregate with no GROUP BY always returns one row: not a violation list
    declined(
        "SELECT COUNT(*) FROM t WHERE c IS NULL",
        UnminedCode::UnsupportedGrouping,
    );
}

#[test]
fn text_and_literals_never_appear_in_reasons() {
    let m = mine("SELECT * FROM t WHERE secret_name = 'hunter2' AND LOWER(x) = 'hunter2'");
    for d in &m.declined {
        assert!(!d.detail.contains("hunter2"), "{d:?}");
    }
}

// ---------------------------------------------------------------------- anti-join

fn inclusion_of(f: &Fact) -> &kumosql_facts::InclusionFact {
    match f {
        Fact::Inclusion(i) => i,
        other => panic!("{other:?}"),
    }
}

#[test]
fn left_join_anti_join_is_inclusion_and_not_null() {
    let m = mine(
        "SELECT c.* FROM p.d.child AS c LEFT JOIN p.d.parent AS p ON c.pid = p.id WHERE p.id IS NULL",
    );
    assert!(m.declined.is_empty());
    assert!(m.recognized.iter().all(|r| r.shape == Shape::AntiJoin));
    let fs: Vec<&Fact> = m.recognized.iter().map(|r| &r.fact).collect();
    let inc = inclusion_of(fs[0]);
    assert_eq!(inc.matching, Matching::Sql);
    assert_eq!(inc.child.relation.as_str(), "p.d.child");
    assert_eq!(inc.parent.relation.as_str(), "p.d.parent");
    assert_eq!(*fs[1], not_null("p.d.child", "pid"));
    assert_eq!(fs.len(), 2);
}

#[test]
fn anti_join_lists_null_child_keys_so_the_key_is_not_null() {
    let fs = facts("SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE p.id IS NULL");
    let orphan_null = Instance::new()
        .with_rows("child", vec![row([("pid", kumosql_facts::Value::Null)])])
        .with_rows("parent", vec![row([("id", 1)])]);
    // the query returns the NULL-key row, so the assertion fails, so the facts must reject it
    assert!(fs.iter().any(|f| !f.holds_in(&orphan_null).unwrap()));
    let clean = Instance::new()
        .with_rows("child", vec![row([("pid", 1)])])
        .with_rows("parent", vec![row([("id", 1)])]);
    assert!(fs.iter().all(|f| f.holds_in(&clean).unwrap()));
    let orphan = Instance::new()
        .with_rows("child", vec![row([("pid", 2)])])
        .with_rows("parent", vec![row([("id", 1)])]);
    assert!(fs.iter().any(|f| !f.holds_in(&orphan).unwrap()));
}

#[test]
fn anti_join_using_and_composite_keys() {
    let fs = facts("SELECT c.* FROM child c LEFT JOIN parent p USING (a, b) WHERE p.a IS NULL");
    assert_eq!(fs.len(), 3);
    let inc = inclusion_of(&fs[0]);
    assert_eq!(inc.child_columns.len(), 2);
    assert!(fs.contains(&not_null("child", "a")) && fs.contains(&not_null("child", "b")));
    // any key column's IS NULL marks the null-extended row
    assert_eq!(
        facts("SELECT c.* FROM child c LEFT JOIN parent p ON c.a = p.x AND c.b = p.y WHERE p.y IS NULL").len(),
        3
    );
}

#[test]
fn anti_join_keeps_both_scopes() {
    let fs = facts(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id AND p.active WHERE p.id IS NULL AND c.kind = 'x'",
    );
    let inc = inclusion_of(&fs[0]);
    assert_eq!(
        inc.child.filter,
        Predicate::eq(col("kind"), lit("x")).normalized()
    );
    assert_eq!(
        inc.parent.filter,
        Predicate::eq(col("active"), lit(true)).normalized()
    );
    // the non-null half is about the same child rows only
    match &fs[1] {
        Fact::NotNull(n) => assert_eq!(n.scope.filter, inc.child.filter),
        other => panic!("{other:?}"),
    }
    // an inactive parent does not match: a child of kind x pointing at it is listed
    let inst = |kind: &str| {
        Instance::new()
            .with_rows(
                "child",
                vec![row([("pid", Value::from(1)), ("kind", Value::from(kind))])],
            )
            .with_rows(
                "parent",
                vec![row([
                    ("id", Value::from(1)),
                    ("active", Value::from(false)),
                ])],
            )
    };
    assert!(!fs.iter().all(|f| f.holds_in(&inst("x")).unwrap()));
    assert!(fs.iter().all(|f| f.holds_in(&inst("y")).unwrap()));
}

#[test]
fn anti_join_near_misses() {
    let ok = "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE p.id IS NULL";
    assert!(!facts(ok).is_empty());
    declined(
        "SELECT c.* FROM child c INNER JOIN parent p ON c.pid = p.id WHERE p.id IS NULL",
        UnminedCode::UnsupportedSource,
    );
    declined(
        "SELECT c.* FROM child c RIGHT JOIN parent p ON c.pid = p.id WHERE p.id IS NULL",
        UnminedCode::UnsupportedSource,
    );
    // a nullable payload column cannot tell "no match" from "matched a NULL"
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE p.name IS NULL",
        UnminedCode::ParentColumnNotJoinKey,
    );
    // no NULL test: matched rows are listed too
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE c.x > 0",
        UnminedCode::UnrecognizedShape,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id",
        UnminedCode::NoWhere,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid > p.id WHERE p.id IS NULL",
        UnminedCode::NonKeyJoinCondition,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON LOWER(c.pid) = p.id WHERE p.id IS NULL",
        UnminedCode::NonKeyJoinCondition,
    );
    // a child-side condition in ON changes which child rows match
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id AND c.live WHERE p.id IS NULL",
        UnminedCode::NonKeyJoinCondition,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON pid = p.id WHERE p.id IS NULL",
        UnminedCode::UnqualifiedColumn,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE p.id IS NULL AND flag",
        UnminedCode::UnqualifiedColumn,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE p.id IS NULL AND p.x = 1",
        UnminedCode::UnsupportedPredicate,
    );
    declined(&format!("{ok} LIMIT 5"), UnminedCode::Limit);
    declined(
        "SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id LEFT JOIN o ON o.k = c.k WHERE p.id IS NULL",
        UnminedCode::UnsupportedSource,
    );
    declined(
        "SELECT c.* FROM child c LEFT JOIN (SELECT id FROM parent LIMIT 10) p ON c.pid = p.id WHERE p.id IS NULL",
        UnminedCode::UnsupportedSource,
    );
    declined(
        "SELECT c.* FROM child LEFT JOIN child ON child.pid = child.id WHERE child.id IS NULL",
        UnminedCode::UnsupportedSource,
    );
}

// ------------------------------------------------------------------------ NOT EXISTS

#[test]
fn not_exists_projection_must_preserve_empty_input() {
    // With child = [1] and parent = [], a global aggregate still returns one row.
    // NOT EXISTS then hides the orphan, even inside a grouped violation check.
    let mut db = Database::new();
    for (name, rows) in [("child", vec![vec![Sv::Int(1)]]), ("parent", vec![])] {
        db.insert(
            name,
            Table {
                columns: vec!["k".to_owned()],
                rows,
            },
        );
    }
    for op in ["IS NOT DISTINCT FROM", "="] {
        let query = |projection: &str| {
            format!("SELECT c.k, COUNT(*) FROM child AS c WHERE NOT EXISTS (SELECT {projection} FROM parent AS p WHERE p.k {op} c.k) GROUP BY c.k")
        };
        // The evaluator supports the scalar COUNT form, but not computed .*.
        assert!(evaluate_sql(&query("COUNT(*)"), &db)
            .unwrap()
            .rows
            .is_empty());
        assert_eq!(evaluate_sql(&query("1"), &db).unwrap().rows.len(), 1);
        for projection in [
            "(STRUCT(COUNT(*) AS n)).*",
            "* REPLACE (COUNT(*) AS k)",
            "p.* REPLACE (COUNT(*) AS k)",
            "COUNT(*)",
            "custom_aggregate(p.k)",
        ] {
            declined(&query(projection), UnminedCode::UnsupportedProjection);
        }
        declined(
            &format!("SELECT * FROM child c WHERE NOT EXISTS (SELECT 1 FROM parent p WHERE p.k {op} c.k ORDER BY COUNT(*))"),
            UnminedCode::UnsupportedProjection,
        );
        let expected = facts(&query("1"));
        assert!(!expected.is_empty());
        for projection in ["*", "p.*", "p.k", "(1) AS n", "p.* REPLACE (1 AS k)"] {
            assert_eq!(facts(&query(projection)), expected, "{projection}");
        }
    }
}

#[test]
fn not_exists_matches_anti_join_semantics() {
    let sql =
        "SELECT * FROM child AS c WHERE NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.id = c.pid)";
    let m = mine(sql);
    assert!(m.recognized.iter().all(|r| r.shape == Shape::NotExists));
    let anti =
        facts("SELECT c.* FROM child c LEFT JOIN parent p ON c.pid = p.id WHERE p.id IS NULL");
    let got: Vec<Fact> = m.recognized.into_iter().map(|r| r.fact).collect();
    assert_eq!(got, anti, "the same facts as the anti-join form");
}

#[test]
fn not_exists_with_scopes() {
    let fs = facts(
        "SELECT * FROM child c WHERE c.kind = 'x' AND NOT EXISTS (SELECT 1 FROM parent p WHERE p.id = c.pid AND p.active = TRUE AND p.region IN ('eu', 'us'))",
    );
    let inc = inclusion_of(&fs[0]);
    assert_eq!(
        inc.child.filter,
        Predicate::eq(col("kind"), lit("x")).normalized()
    );
    assert!(!inc.parent.filter.is_always());
    assert_eq!(inc.matching, Matching::Sql);
}

#[test]
fn not_exists_near_misses() {
    let head = "SELECT * FROM child c WHERE NOT EXISTS";
    // uncorrelated: lists everything when the parent is empty, says nothing about keys
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.active)"),
        UnminedCode::NonKeyJoinCondition,
    );
    declined(
        &format!("{head} (SELECT 1 FROM parent p)"),
        UnminedCode::NonKeyJoinCondition,
    );
    // correlated by a range, not a key
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.id = c.pid AND p.start <= c.ts)"),
        UnminedCode::NonKeyJoinCondition,
    );
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.id < c.pid)"),
        UnminedCode::NonKeyJoinCondition,
    );
    // unqualified names in a subquery may belong to either table
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.id = c.pid AND active)"),
        UnminedCode::UnqualifiedColumn,
    );
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE id = pid)"),
        UnminedCode::NonKeyJoinCondition,
    );
    // limits or grouping inside the subquery change what is "found"
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.id = c.pid LIMIT 1)"),
        UnminedCode::Limit,
    );
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.id = c.pid GROUP BY p.id)"),
        UnminedCode::UnsupportedSelect,
    );
    declined(
        &format!("{head} (SELECT DISTINCT p.id FROM parent p WHERE p.id = c.pid)"),
        UnminedCode::UnsupportedSelect,
    );
    declined(
        &format!("{head} (SELECT 1 FROM parent p JOIN o ON o.k = p.k WHERE p.id = c.pid)"),
        UnminedCode::UnsupportedSource,
    );
    declined(
        &format!("{head} (SELECT 1 FROM parent p WHERE p.id = c.pid) AND NOT EXISTS (SELECT 1 FROM other o WHERE o.id = c.oid)"),
        UnminedCode::UnrecognizedShape,
    );
    // EXISTS (not NOT EXISTS) lists the rows that do have a parent
    declined(
        "SELECT * FROM child c WHERE EXISTS (SELECT 1 FROM parent p WHERE p.id = c.pid)",
        UnminedCode::UnsupportedPredicate,
    );
    // Inside an OR the NOT EXISTS is not a shape: no inclusion. The other disjunct is its own
    // exact fact (no row may make `x = 1` TRUE) and the NOT EXISTS part is declined.
    let m = mine(
        "SELECT * FROM child c WHERE c.x = 1 OR NOT EXISTS (SELECT 1 FROM parent p WHERE p.id = c.pid)",
    );
    assert!(m
        .recognized
        .iter()
        .all(|r| !matches!(r.fact, Fact::Inclusion(_))));
    assert_eq!(m.recognized.len(), 1);
    assert_eq!(
        m.declined.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![UnminedCode::UnsupportedPredicate]
    );
}

#[test]
fn not_in_is_declined_because_a_null_makes_it_pass() {
    for sql in [
        "SELECT * FROM child c WHERE c.pid NOT IN (SELECT id FROM parent)",
        "SELECT * FROM child c WHERE NOT (c.pid IN (SELECT id FROM parent))",
        "SELECT c.* FROM child c LEFT JOIN o ON o.k = c.k WHERE c.pid NOT IN (SELECT id FROM parent) AND o.k IS NULL",
    ] {
        let c = codes(sql);
        assert_eq!(c.first(), Some(&UnminedCode::NotInNullSemantics), "{sql}");
        assert!(mine(sql).recognized.is_empty(), "{sql}");
    }
}

// -------------------------------------------------------------------------- EXCEPT

#[test]
fn except_distinct_is_null_safe_inclusion_without_a_not_null() {
    let m = mine("SELECT pid FROM p.d.child EXCEPT DISTINCT SELECT id FROM p.d.parent");
    assert_eq!(m.recognized.len(), 1, "{:?}", m.declined);
    assert_eq!(m.recognized[0].shape, Shape::ExceptDistinct);
    let f = &m.recognized[0].fact;
    let inc = inclusion_of(f);
    assert_eq!(inc.matching, Matching::NullSafe);
    // EXCEPT treats NULLs as equal: a NULL child needs a NULL parent, and finds one
    let null_both = Instance::new()
        .with_rows(
            "p.d.child",
            vec![row([("pid", kumosql_facts::Value::Null)])],
        )
        .with_rows(
            "p.d.parent",
            vec![row([("id", kumosql_facts::Value::Null)])],
        );
    assert!(f.holds_in(&null_both).unwrap());
    // ... where the anti-join assertion over the same tables fails
    let anti = facts(
        "SELECT c.* FROM p.d.child c LEFT JOIN p.d.parent p ON c.pid = p.id WHERE p.id IS NULL",
    );
    assert!(anti.iter().any(|f| !f.holds_in(&null_both).unwrap()));
    // a NULL child with no NULL parent is listed
    let null_child = Instance::new()
        .with_rows(
            "p.d.child",
            vec![row([("pid", kumosql_facts::Value::Null)])],
        )
        .with_rows("p.d.parent", vec![row([("id", 1)])]);
    assert!(!f.holds_in(&null_child).unwrap());
}

#[test]
fn except_distinct_keeps_both_filters_and_composite_columns() {
    let fs = facts(
        "SELECT a, b FROM child WHERE kind = 'x' EXCEPT DISTINCT SELECT x, y FROM parent WHERE live",
    );
    let inc = inclusion_of(&fs[0]);
    assert_eq!(inc.child_columns.len(), 2);
    assert!(!inc.child.filter.is_always() && !inc.parent.filter.is_always());
}

#[test]
fn except_all_is_bag_containment() {
    let m = mine("SELECT pid FROM child EXCEPT ALL SELECT id FROM parent");
    assert!(m.declined.is_empty());
    assert_eq!(m.recognized[0].shape, Shape::ExceptAll);
    let inc = inclusion_of(&m.recognized[0].fact);
    assert_eq!(inc.multiplicity, kumosql_facts::InclusionMultiplicity::Bag);
    let twice = Instance::new()
        .with_rows("child", vec![row([("pid", 1)]), row([("pid", 1)])])
        .with_rows("parent", vec![row([("id", 1)])]);
    assert!(!m.recognized[0].fact.holds_in(&twice).unwrap());
}

#[test]
fn except_near_misses() {
    let ok = "SELECT pid FROM child EXCEPT DISTINCT SELECT id FROM parent";
    assert_eq!(facts(ok).len(), 1);
    declined(&format!("{ok} LIMIT 3"), UnminedCode::Limit);
    declined(
        "SELECT * FROM child EXCEPT DISTINCT SELECT * FROM parent",
        UnminedCode::UnsupportedProjection,
    );
    declined(
        "SELECT UPPER(pid) FROM child EXCEPT DISTINCT SELECT id FROM parent",
        UnminedCode::UnsupportedProjection,
    );
    declined(
        "SELECT a, b FROM child EXCEPT DISTINCT SELECT id FROM parent",
        UnminedCode::UnsupportedSetOperation,
    );
    // a limited parent side is not the parent table
    declined(
        "SELECT pid FROM child EXCEPT DISTINCT (SELECT id FROM parent LIMIT 10)",
        UnminedCode::Limit,
    );
    declined(
        "SELECT pid FROM child EXCEPT DISTINCT SELECT DISTINCT id FROM parent",
        UnminedCode::UnsupportedSelect,
    );
    declined(
        "SELECT pid FROM child EXCEPT DISTINCT SELECT id FROM parent WHERE LOWER(k) = 'x'",
        UnminedCode::UnsupportedPredicate,
    );
    declined(
        "SELECT pid FROM child INTERSECT DISTINCT SELECT id FROM parent",
        UnminedCode::UnsupportedSetOperation,
    );
    declined(
        "SELECT pid FROM child EXCEPT DISTINCT SELECT id FROM parent EXCEPT DISTINCT SELECT id FROM other",
        UnminedCode::UnsupportedSetOperation,
    );
    declined(
        "SELECT pid FROM child GROUP BY pid EXCEPT DISTINCT SELECT id FROM parent",
        UnminedCode::UnsupportedSelect,
    );
}

#[test]
fn unparsable_and_multi_statement_sql_is_declined() {
    declined("SELECT FROM WHERE", UnminedCode::UnparsableSql);
    declined(
        "SELECT * FROM t WHERE c IS NULL; SELECT * FROM u WHERE d IS NULL",
        UnminedCode::NotOneQuery,
    );
}

// ---------------------------------------------------------------- project loading

fn load(pairs: &[(&str, &str)]) -> kumosql_pipeline::Pipeline {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: p\ndefaultDataset: d\n".into(),
    );
    for (k, v) in pairs {
        files.insert(k.to_string(), v.to_string());
    }
    load_from_files(&files, None).unwrap()
}

const ORDERS: &str = r#"config {
  type: "table",
  assertions: {
    nonNull: ["Order_ID"],
    uniqueKey: ["order_id"],
    uniqueKeys: [["customer_id", "order_date"]],
    rowConditions: ["amount >= 0", "status IN ('open', 'closed')", "LOWER(status) = status"],
  },
}
SELECT 1 AS order_id"#;

#[test]
fn inline_claims_become_facts_with_place_and_unknowns_stay_unmined() {
    let p = load(&[("definitions/orders.sqlx", ORDERS)]);
    let report = mine_pipeline(&p);
    let facts: Vec<&Fact> = report.facts();
    assert!(facts.contains(&&not_null("p.d.orders", "order_id")));
    assert!(facts.contains(&&unique("p.d.orders", &["order_id"])));
    assert!(facts.contains(&&unique("p.d.orders", &["customer_id", "order_date"])));
    let amount = Fact::row_predicate("p.d.orders", Predicate::ge(col("amount"), lit(0)))
        .unknown_permitted()
        .build()
        .unwrap();
    assert!(facts.contains(&&amount));
    let status = Fact::row_predicate(
        "p.d.orders",
        Predicate::in_list(col("status"), ["open", "closed"]),
    )
    .unknown_permitted()
    .build()
    .unwrap();
    assert!(facts.contains(&&status));
    // LOWER() cannot be a fact predicate: unmined, with the reason and the place
    let u: Vec<_> = report
        .unmined_with(UnminedCode::UnsupportedPredicate)
        .collect();
    assert_eq!(u.len(), 1);
    assert_eq!(u[0].config_key.as_deref(), Some("assertions.rowConditions"));
    assert_eq!(u[0].span.as_ref().unwrap().line, 7);
    assert_eq!(report.mined.len(), 5);
    for m in &report.mined {
        assert_eq!(m.status, DisabledState::Enabled);
        assert_eq!(m.origin.source, SourceKind::InlineClaim);
        assert_eq!(m.origin.model, "p.d.orders");
        let span = m.origin.span.as_ref().expect("a place");
        assert_eq!(span.path, "definitions/orders.sqlx");
        assert!(m.origin.label().starts_with("definitions/orders.sqlx:"));
    }
    // a row condition lets NULL through, so a NULL amount is fine
    let null_amount = Instance::new().with_rows(
        "p.d.orders",
        vec![row([("amount", kumosql_facts::Value::Null)])],
    );
    assert!(amount.holds_in(&null_amount).unwrap());
}

#[test]
fn computed_and_merge_keys_are_unmined() {
    let file = r#"config {
  type: "incremental",
  uniqueKey: ["id"],
  assertions: {
    nonNull: ["id", vars.second],
    uniqueKey: keys.grain,
  },
}
SELECT 1 AS id"#;
    let p = load(&[("definitions/inc.sqlx", file)]);
    let report = mine_pipeline(&p);
    assert_eq!(report.mined.len(), 1);
    assert_eq!(report.mined[0].fact, not_null("p.d.inc", "id"));
    assert_eq!(report.unmined_with(UnminedCode::UnresolvedClaim).count(), 2);
    assert_eq!(report.unmined_with(UnminedCode::MergeKey).count(), 1);
    // Dataform does not check the merge key, so no key fact comes from it
    assert!(!report.facts().contains(&&unique("p.d.inc", &["id"])));
}

#[test]
fn an_unreadable_assertions_block_is_unmined() {
    let file = "config {\n  type: \"table\",\n  assertions: baseAssertions,\n}\nSELECT 1 AS id";
    let p = load(&[("definitions/x.sqlx", file)]);
    let report = mine_pipeline(&p);
    assert!(report.mined.is_empty());
    assert_eq!(
        report.unmined_with(UnminedCode::UnreadableConfig).count(),
        1
    );
}

#[test]
fn standalone_assertion_files_are_mined_with_resolved_refs() {
    let files = [
        (
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id, 2 AS customer_id",
        ),
        (
            "definitions/customers.sqlx",
            "config { type: \"table\" }\nSELECT 2 AS id",
        ),
        (
            "definitions/assert_orphans.sqlx",
            "config { type: \"assertion\" }\nSELECT o.* FROM ${ref(\"orders\")} o LEFT JOIN ${ref(\"customers\")} c ON o.customer_id = c.id WHERE c.id IS NULL",
        ),
        (
            "definitions/assert_dups.sqlx",
            "config { type: \"assertion\" }\nSELECT id, COUNT(*) FROM ${ref(\"orders\")} GROUP BY id HAVING COUNT(*) > 1",
        ),
        (
            "definitions/assert_limit.sqlx",
            "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL LIMIT 5",
        ),
    ];
    let p = load(&files);
    let report = mine_pipeline(&p);
    let facts = report.facts();
    assert!(facts.contains(&&unique("p.d.orders", &["id"])));
    assert!(facts.contains(&&not_null("p.d.orders", "customer_id")));
    let inc = facts
        .iter()
        .find_map(|f| match f {
            Fact::Inclusion(i) => Some(i),
            _ => None,
        })
        .unwrap();
    assert_eq!(inc.child.relation.as_str(), "p.d.orders");
    assert_eq!(inc.parent.relation.as_str(), "p.d.customers");
    // the limited check is declined, and says where
    let limit: Vec<_> = report.unmined_with(UnminedCode::Limit).collect();
    assert_eq!(limit.len(), 1);
    assert_eq!(limit[0].model, "p.d.assert_limit");
    assert_eq!(
        limit[0].path.as_deref(),
        Some("definitions/assert_limit.sqlx")
    );
    for m in &report.mined {
        assert_eq!(m.origin.source, SourceKind::StandaloneAssertion);
        assert_eq!(m.status, DisabledState::Enabled);
    }
}

#[test]
fn unresolved_dataform_expressions_decline_the_whole_assertion() {
    let file = "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"orders\")} WHERE ${vars.col} IS NULL";
    let p = load(&[
        (
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
        ("definitions/assert_x.sqlx", file),
    ]);
    let report = mine_pipeline(&p);
    assert!(report.mined.is_empty());
    assert_eq!(
        report
            .unmined_with(UnminedCode::UnresolvedExpression)
            .count(),
        1
    );
}

// --------------------------------------------------------------- disabled and admission

#[test]
fn disabled_assertions_keep_their_fact_but_lose_their_evidence() {
    let files = [
        (
            "definitions/t.sqlx",
            "config { type: \"table\", assertions: { nonNull: [\"a\"] } }\nSELECT 1 AS a",
        ),
        (
            "definitions/off.sqlx",
            "config { type: \"table\", disabled: true, assertions: { nonNull: [\"b\"] } }\nSELECT 1 AS b",
        ),
        (
            "definitions/maybe.sqlx",
            "config { type: \"table\", disabled: vars.off, assertions: { nonNull: [\"c\"] } }\nSELECT 1 AS c",
        ),
        (
            "definitions/assert_off.sqlx",
            "config { type: \"assertion\", disabled: true }\nSELECT * FROM ${ref(\"t\")} WHERE a IS NULL AND a IS NOT NULL OR z IS NULL",
        ),
    ];
    let p = load(&files);
    let report = mine_pipeline(&p);
    let status_of = |rel: &str, c: &str| {
        let id = not_null(rel, c).id();
        report.of(&id).map(|m| m.status).collect::<Vec<_>>()
    };
    assert_eq!(status_of("p.d.t", "a"), vec![DisabledState::Enabled]);
    assert_eq!(status_of("p.d.off", "b"), vec![DisabledState::Disabled]);
    assert_eq!(status_of("p.d.maybe", "c"), vec![DisabledState::Unknown]);
    assert!(report
        .mined
        .iter()
        .filter(|m| m.origin.source == SourceKind::StandaloneAssertion)
        .all(|m| m.status == DisabledState::Disabled));

    let (graph, evidence) = report.graph().unwrap();
    let ctx = AdmissionContext::new();
    let admitted = admit(&graph, &evidence, SelectionPolicy::contractual(), &ctx);
    let decision = |rel: &str, c: &str| admitted.decision(&not_null(rel, c).id()).unwrap().status;
    assert_eq!(decision("p.d.t", "a"), Status::Admitted);
    // switched off, or possibly switched off: not a live claim
    assert_eq!(decision("p.d.off", "b"), Status::Excluded);
    assert_eq!(decision("p.d.maybe", "c"), Status::Excluded);
    // a detective assertion is not verification, so the strict policy admits nothing
    let strict = admit(&graph, &evidence, SelectionPolicy::strict(), &ctx);
    assert_eq!(
        strict
            .decision(&not_null("p.d.t", "a").id())
            .unwrap()
            .status,
        Status::Excluded
    );
}

#[test]
fn the_same_fact_from_two_places_keeps_both_origins() {
    let files = [
        (
            "definitions/t.sqlx",
            "config { type: \"table\", assertions: { nonNull: [\"a\"] } }\nSELECT 1 AS a",
        ),
        (
            "definitions/assert_a.sqlx",
            "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"t\")} WHERE a IS NULL",
        ),
    ];
    let report = mine_pipeline(&load(&files));
    let id = not_null("p.d.t", "a").id();
    assert_eq!(report.of(&id).count(), 2);
    assert_eq!(report.facts().len(), 1);
    let (graph, evidence) = report.graph().unwrap();
    assert_eq!(graph.len(), 1);
    assert_eq!(evidence.records(&id).len(), 2);
    let labels: Vec<&str> = evidence
        .records(&id)
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert_ne!(labels[0], labels[1]);
}

#[test]
fn reports_serialize() {
    let report = mine_pipeline(&load(&[("definitions/orders.sqlx", ORDERS)]));
    let json = serde_json::to_string(&report).unwrap();
    let back: MiningReport = serde_json::from_str(&json).unwrap();
    assert_eq!(back, report);
}

// ------------------------------------------------- generated check shapes (#66 follow-up)
//
// The checks `kumosql-checks` writes wrap what they list in a `GROUP BY`/`COUNT(*)`, guard SQL
// matching with `IS NOT NULL`, and spell null-safe inclusion with `IS NOT DISTINCT FROM`. These
// tests replay each accepted shape on every small instance with the in-repo evaluator: the query
// returns no row exactly when every mined fact holds (no strengthening, no weakening).

use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

/// A relation whose every bag of up to `max_rows` rows over the column domains is tried.
struct Rel {
    name: &'static str,
    cols: Vec<(&'static str, Vec<Value>)>,
    max_rows: usize,
}

fn ints(values: &[i64]) -> Vec<Value> {
    std::iter::once(Value::Null)
        .chain(values.iter().map(|v| Value::from(*v)))
        .collect()
}

fn texts(values: &[&str]) -> Vec<Value> {
    values.iter().map(|v| Value::from(*v)).collect()
}

impl Rel {
    fn bags(&self) -> Vec<Vec<Vec<Value>>> {
        let mut rows: Vec<Vec<Value>> = vec![vec![]];
        for (_, domain) in &self.cols {
            rows = rows
                .into_iter()
                .flat_map(|r| {
                    domain.iter().map(move |v| {
                        let mut r = r.clone();
                        r.push(v.clone());
                        r
                    })
                })
                .collect();
        }
        fn extend(
            rows: &[Vec<Value>],
            start: usize,
            left: usize,
            current: &mut Vec<Vec<Value>>,
            out: &mut Vec<Vec<Vec<Value>>>,
        ) {
            out.push(current.clone());
            if left == 0 {
                return;
            }
            for i in start..rows.len() {
                current.push(rows[i].clone());
                extend(rows, i, left - 1, current, out);
                current.pop();
            }
        }
        let mut out = Vec::new();
        extend(&rows, 0, self.max_rows, &mut Vec::new(), &mut out);
        out
    }
}

fn prover_value(v: &Value) -> Sv {
    match v {
        Value::Null => Sv::Null,
        Value::Bool(b) => Sv::Bool(*b),
        Value::Int(i) => Sv::Int(*i),
        Value::Str(s) => Sv::Str(s.clone()),
        #[allow(unreachable_patterns)]
        other => panic!("{other:?}"),
    }
}

/// Runs `check` on every instance of the relations: `check(instance, query_is_empty)`.
fn for_each_instance(rels: &[&Rel], sql: &str, mut check: impl FnMut(&Instance, bool)) -> usize {
    let bags: Vec<Vec<Vec<Vec<Value>>>> = rels.iter().map(|r| r.bags()).collect();
    let mut index = vec![0usize; rels.len()];
    let mut n = 0;
    loop {
        let mut inst = Instance::new();
        let mut db = Database::new();
        for (r, rel) in rels.iter().enumerate() {
            let bag = &bags[r][index[r]];
            let names: Vec<&str> = rel.cols.iter().map(|(c, _)| *c).collect();
            inst = inst.with_rows(
                rel.name,
                bag.iter()
                    .map(|vals| row(names.iter().copied().zip(vals.iter().cloned())))
                    .collect::<Vec<_>>(),
            );
            db.insert(
                rel.name,
                Table {
                    columns: names.iter().map(|c| (*c).to_owned()).collect(),
                    rows: bag
                        .iter()
                        .map(|vals| vals.iter().map(prover_value).collect())
                        .collect(),
                },
            );
        }
        let empty = evaluate_sql(sql, &db)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
            .rows
            .is_empty();
        check(&inst, empty);
        n += 1;
        // odometer
        let mut at = 0;
        loop {
            if at == index.len() {
                return n;
            }
            index[at] += 1;
            if index[at] < bags[at].len() {
                break;
            }
            index[at] = 0;
            at += 1;
        }
    }
}

/// The query is empty on an instance exactly when every fact mined from it holds there.
fn assert_exact(sql: &str, rels: &[&Rel]) -> Vec<Fact> {
    let fs = facts(sql);
    assert!(
        !fs.is_empty(),
        "nothing mined: {sql}\n{:?}",
        mine(sql).declined
    );
    let n = for_each_instance(rels, sql, |inst, empty| {
        let holds = fs.iter().all(|f| f.holds_in(inst).unwrap());
        assert_eq!(
            empty, holds,
            "{sql}\nfacts {fs:?}\nquery empty = {empty}, facts hold = {holds} on {inst:?}"
        );
    });
    assert!(n > 20, "too few instances: {n}");
    fs
}

fn child() -> Rel {
    Rel {
        name: "child",
        cols: vec![("k", ints(&[1, 2])), ("kind", texts(&["x", "y"]))],
        max_rows: 2,
    }
}

fn parent() -> Rel {
    Rel {
        name: "parent",
        cols: vec![
            ("k", ints(&[1, 2])),
            ("live", vec![Value::from(true), Value::from(false)]),
        ],
        max_rows: 2,
    }
}

fn child2() -> Rel {
    Rel {
        name: "child",
        cols: vec![
            ("a", ints(&[1])),
            ("b", ints(&[1])),
            ("kind", texts(&["x", "y"])),
        ],
        max_rows: 2,
    }
}

fn parent2() -> Rel {
    Rel {
        name: "parent",
        cols: vec![("a", ints(&[1])), ("b", ints(&[1]))],
        max_rows: 2,
    }
}

fn inclusion_fact(child_cols: &[&str], parent_cols: &[&str], matching: Matching) -> Fact {
    Fact::inclusion("child", child_cols.iter().copied())
        .references("parent", parent_cols.iter().copied())
        .matching(matching)
        .build()
        .unwrap()
}

// ------------------------------------------------------------- B1: counting wrappers

#[test]
fn a_counting_wrapper_is_read_as_the_plain_query_it_wraps() {
    let c = child();
    let p = parent();
    // The generated inclusion check: grouped by the key, no HAVING.
    let grouped = "SELECT _c.k AS k, COUNT(*) AS violating_rows FROM child AS _c WHERE NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k) GROUP BY _c.k";
    let plain =
        "SELECT * FROM child AS _c WHERE NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k)";
    assert_eq!(facts(grouped), facts(plain));
    assert!(mine(grouped)
        .recognized
        .iter()
        .all(|r| r.shape == Shape::NotExists));
    assert_exact(grouped, &[&c, &p]);
    // Spellings of "the group has a row" are protective, with or without GROUP BY.
    for having in [
        "COUNT(*) > 0",
        "COUNT(1) >= 1",
        "0 < COUNT(*)",
        "1 <= COUNT(1)",
        "(COUNT(*) > 0)",
    ] {
        let sql = format!("{grouped} HAVING {having}");
        assert_eq!(facts(&sql), facts(plain), "{sql}");
        assert_exact(&sql, &[&c, &p]);
    }
}

#[test]
fn a_global_count_is_read_only_with_the_protective_having() {
    let c = child();
    for having in [
        "COUNT(*) > 0",
        "COUNT(1) >= 1",
        "0 < COUNT(*)",
        "1 <= COUNT(*)",
    ] {
        let sql = format!(
            "SELECT COUNT(*) AS violating_rows FROM child AS _t WHERE _t.k IS NULL HAVING {having}"
        );
        assert_eq!(facts(&sql), vec![not_null("child", "k")], "{sql}");
        assert_exact(&sql, &[&c]);
    }
    // the scope stays
    let scoped = "SELECT COUNT(*) AS n FROM child AS _t WHERE (_t.kind = 'x') AND _t.k IS NULL HAVING COUNT(*) > 0";
    let f = Fact::not_null("child", "k")
        .filter(Predicate::eq(col("kind"), lit("x")))
        .build()
        .unwrap();
    assert_eq!(facts(scoped), vec![f]);
    assert_exact(scoped, &[&c]);
}

#[test]
fn a_grouped_row_predicate_check_keeps_its_unknown_handling() {
    let c = child();
    let sql = "SELECT _t.k AS k, COUNT(*) AS violating_rows FROM child AS _t WHERE NOT (_t.k > 1) GROUP BY _t.k";
    let m = mine(sql);
    assert_eq!(m.recognized.len(), 1);
    match &m.recognized[0].fact {
        Fact::RowPredicate(r) => assert_eq!(r.unknown, UnknownHandling::Permitted),
        other => panic!("{other:?}"),
    }
    assert_exact(sql, &[&c]);
    // a predicate over no column has no key to group by: the global form needs its HAVING
    let global = "SELECT COUNT(*) AS n FROM child AS _t WHERE NOT (_t.k > 1) HAVING COUNT(*) > 0";
    assert_eq!(facts(global), facts(sql));
}

#[test]
fn a_counting_wrapper_that_could_change_emptiness_is_declined() {
    let plain = "FROM child AS _t WHERE _t.k IS NULL";
    // a global aggregate always returns a row, even over no input
    declined(
        &format!("SELECT COUNT(*) AS n {plain}"),
        UnminedCode::UnsupportedGrouping,
    );
    declined(
        &format!("SELECT COUNT(*) AS n {plain} HAVING COUNT(*) > 1"),
        UnminedCode::UnsupportedGrouping,
    );
    // grouping sets and the grand total add a row over no input
    for group in [
        "GROUP BY ROLLUP(_t.kind)",
        "GROUP BY CUBE(_t.kind)",
        "GROUP BY GROUPING SETS ((_t.kind), ())",
        "GROUP BY ()",
        "GROUP BY ALL",
        "GROUP BY 1",
        "GROUP BY UPPER(_t.kind)",
    ] {
        declined(
            &format!("SELECT COUNT(*) AS n {plain} {group}"),
            UnminedCode::UnsupportedGrouping,
        );
    }
    // thresholds, nullable counts and other tests on the group drop groups
    for having in [
        "COUNT(*) > 2",
        "COUNT(*) >= 0",
        "COUNT(*) > -1",
        "COUNT(*) <> 0",
        "COUNT(_t.kind) > 0",
        "COUNT(DISTINCT _t.kind) > 0",
        "SUM(_t.k) > 0",
        "COUNT(*) > 0 AND MAX(_t.kind) = 'x'",
        "COUNT(*) > 0 OR TRUE",
        "COUNT(*) < 5",
        "MAX(_t.kind) = 'x'",
    ] {
        declined(
            &format!("SELECT _t.kind, COUNT(*) AS n {plain} GROUP BY _t.kind HAVING {having}"),
            UnminedCode::UnsupportedHaving,
        );
        declined(
            &format!("SELECT COUNT(*) AS n {plain} HAVING {having}"),
            UnminedCode::UnsupportedHaving,
        );
    }
    // a select list of anything but grouped columns and row counts
    for item in [
        "MAX(_t.kind)",
        "COUNT(_t.kind)",
        "SUM(_t.k)",
        "_t.k",
        "*",
        "1",
    ] {
        declined(
            &format!("SELECT _t.kind, {item} {plain} GROUP BY _t.kind"),
            UnminedCode::UnsupportedProjection,
        );
    }
    // the query still has to say which rows it lists
    declined(
        "SELECT _t.k, COUNT(*) AS n FROM child AS _t GROUP BY _t.k",
        UnminedCode::NoWhere,
    );
    declined(
        "SELECT _t.k, COUNT(*) AS n FROM child AS _t GROUP BY _t.k HAVING COUNT(*) > 0",
        UnminedCode::NoWhere,
    );
    // sources and clauses the plain shapes do not read are not read through a wrapper either
    declined(
        "SELECT _t.k, COUNT(*) AS n FROM child AS _t JOIN parent AS _p ON _p.k = _t.k WHERE _t.k IS NULL GROUP BY _t.k",
        UnminedCode::UnsupportedSource,
    );
    declined(
        "SELECT COUNT(*) AS n FROM (SELECT k FROM child WHERE k IS NULL) HAVING COUNT(*) > 0",
        UnminedCode::UnsupportedSource,
    );
    declined(
        &format!("SELECT _t.k, COUNT(*) AS n {plain} GROUP BY _t.k LIMIT 1"),
        UnminedCode::Limit,
    );
    declined(
        "SELECT _t.k, COUNT(*) AS n FROM child AS _t WHERE _t.k NOT IN (SELECT k FROM parent) GROUP BY _t.k",
        UnminedCode::NotInNullSemantics,
    );
    declined(
        "SELECT DISTINCT _t.k, COUNT(*) AS n FROM child AS _t WHERE _t.k IS NULL GROUP BY _t.k",
        UnminedCode::UnsupportedSelect,
    );
}

// ------------------------------------------------- B2: null-safe NOT EXISTS inclusion

#[test]
fn not_exists_with_is_not_distinct_from_is_a_null_safe_inclusion() {
    let c = child();
    let p = parent();
    for sql in [
        "SELECT * FROM child AS c WHERE NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.k IS NOT DISTINCT FROM c.k)",
        "SELECT * FROM child AS c WHERE NOT EXISTS (SELECT 1 FROM parent AS p WHERE c.k IS NOT DISTINCT FROM p.k)",
        "SELECT c.k AS k, COUNT(*) AS violating_rows FROM child AS c WHERE NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.k IS NOT DISTINCT FROM c.k) GROUP BY c.k",
    ] {
        // no not-null half: a NULL child key is fine when a parent holds NULL too
        assert_eq!(
            facts(sql),
            vec![inclusion_fact(&["k"], &["k"], Matching::NullSafe)],
            "{sql}"
        );
        assert_exact(sql, &[&c, &p]);
    }
}

#[test]
fn null_safe_and_ordinary_equality_are_not_conflated() {
    let c = child();
    let p = parent();
    let eq =
        "SELECT * FROM child AS c WHERE NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.k = c.k)";
    let ns = "SELECT * FROM child AS c WHERE NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.k IS NOT DISTINCT FROM c.k)";
    assert_ne!(facts(eq), facts(ns));
    // a NULL child key and a NULL parent key: `=` lists the child row, the null-safe form does not
    let nulls = Instance::new()
        .with_rows("child", vec![row([("k", Value::Null)])])
        .with_rows("parent", vec![row([("k", Value::Null)])]);
    assert!(!facts(eq).iter().all(|f| f.holds_in(&nulls).unwrap()));
    assert!(facts(ns).iter().all(|f| f.holds_in(&nulls).unwrap()));
    // a NULL child key and no NULL in the parent: both list it
    let orphan = Instance::new()
        .with_rows("child", vec![row([("k", Value::Null)])])
        .with_rows("parent", vec![row([("k", 1)])]);
    assert!(!facts(ns).iter().all(|f| f.holds_in(&orphan).unwrap()));
    assert_exact(eq, &[&c, &p]);
}

#[test]
fn null_safe_inclusion_keeps_both_scopes_and_composite_keys() {
    let c = child2();
    let p = parent2();
    let sql = "SELECT * FROM child AS c WHERE (c.kind = 'x') AND NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.a IS NOT DISTINCT FROM c.a AND p.b IS NOT DISTINCT FROM c.b)";
    let expected = Fact::inclusion("child", ["a", "b"])
        .references("parent", ["a", "b"])
        .child_filter(Predicate::eq(col("kind"), lit("x")))
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    assert_eq!(facts(sql), vec![expected]);
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn a_not_null_guard_beside_null_safe_matching_is_a_real_filter() {
    // Null-safe matching does not exempt a NULL key, so `k IS NOT NULL` narrows the check.
    let c = child();
    let p = parent();
    let sql = "SELECT * FROM child AS c WHERE c.k IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS p WHERE p.k IS NOT DISTINCT FROM c.k)";
    let expected = Fact::inclusion("child", ["k"])
        .references("parent", ["k"])
        .child_filter(Predicate::is_not_null(col("k")))
        .matching(Matching::NullSafe)
        .build()
        .unwrap();
    assert_eq!(facts(sql), vec![expected]);
    assert_ne!(
        facts(sql),
        vec![inclusion_fact(&["k"], &["k"], Matching::NullSafe)]
    );
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn null_safe_correlation_near_misses() {
    let head = "SELECT * FROM child AS c WHERE NOT EXISTS";
    // one inclusion has one matching: a mixture is not approximated by either
    declined(
        &format!(
            "{head} (SELECT 1 FROM parent AS p WHERE p.a = c.a AND p.b IS NOT DISTINCT FROM c.b)"
        ),
        UnminedCode::NonKeyJoinCondition,
    );
    // IS DISTINCT FROM is the opposite test, not a match
    declined(
        &format!("{head} (SELECT 1 FROM parent AS p WHERE p.k IS DISTINCT FROM c.k)"),
        UnminedCode::NonKeyJoinCondition,
    );
    // a null-safe comparison against a literal or within one table is a filter, not a key
    declined(
        &format!("{head} (SELECT 1 FROM parent AS p WHERE p.k IS NOT DISTINCT FROM 1)"),
        UnminedCode::NonKeyJoinCondition,
    );
    // functions and ranges around the key are not a key
    declined(
        &format!("{head} (SELECT 1 FROM parent AS p WHERE LOWER(p.k) IS NOT DISTINCT FROM c.k)"),
        UnminedCode::NonKeyJoinCondition,
    );
    // the LEFT JOIN anti-join form needs `=`: a matched NULL key is not told from no match
    declined(
        "SELECT c.* FROM child AS c LEFT JOIN parent AS p ON c.k IS NOT DISTINCT FROM p.k WHERE p.k IS NULL",
        UnminedCode::NonKeyJoinCondition,
    );
}

// ------------------------------------------------------------- B3: redundant guards

#[test]
fn a_generated_not_null_guard_is_not_a_scope_and_not_a_not_null_fact() {
    let c = child();
    let p = parent();
    let guarded = "SELECT _c.k AS k, COUNT(*) AS violating_rows FROM child AS _c WHERE _c.k IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k) GROUP BY _c.k";
    // exactly the SQL-matching inclusion: no child scope and nothing about NULL children
    assert_eq!(
        facts(guarded),
        vec![inclusion_fact(&["k"], &["k"], Matching::Sql)]
    );
    assert_eq!(
        facts(guarded)[0].id(),
        inclusion_fact(&["k"], &["k"], Matching::Sql).id()
    );
    assert_exact(guarded, &[&c, &p]);
    // a NULL child key passes the guarded check, so the facts must not reject it
    let null_child = Instance::new()
        .with_rows("child", vec![row([("k", Value::Null)])])
        .with_rows("parent", vec![row([("k", 1)])]);
    assert!(facts(guarded)
        .iter()
        .all(|f| f.holds_in(&null_child).unwrap()));
    // `NOT (k IS NULL)` is the same guard
    assert_eq!(
        facts("SELECT * FROM child AS _c WHERE NOT (_c.k IS NULL) AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k)"),
        facts(guarded)
    );
}

#[test]
fn without_the_guard_a_null_child_key_is_listed_so_it_stays_not_null() {
    let c = child();
    let p = parent();
    let sql =
        "SELECT * FROM child AS _c WHERE NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k)";
    assert_eq!(
        facts(sql),
        vec![
            inclusion_fact(&["k"], &["k"], Matching::Sql),
            not_null("child", "k")
        ]
    );
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn real_filters_survive_when_the_guard_is_removed() {
    let c = child();
    let p = parent();
    let sql = "SELECT * FROM child AS _c WHERE (_c.kind = 'x') AND _c.k IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE (_p.live = TRUE) AND _p.k = _c.k)";
    let expected = Fact::inclusion("child", ["k"])
        .references("parent", ["k"])
        .child_filter(Predicate::eq(col("kind"), lit("x")))
        .parent_filter(Predicate::eq(col("live"), lit(true)))
        .build()
        .unwrap();
    assert_eq!(facts(sql), vec![expected]);
    assert_exact(sql, &[&c, &p]);
    // a guard on the parent side is a parent filter: it is kept
    let parent_guard = "SELECT * FROM child AS _c WHERE _c.k IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k IS NOT NULL AND _p.k = _c.k)";
    let expected = Fact::inclusion("child", ["k"])
        .references("parent", ["k"])
        .parent_filter(Predicate::is_not_null(col("k")))
        .build()
        .unwrap();
    assert_eq!(facts(parent_guard), vec![expected]);
    assert_exact(parent_guard, &[&c, &p]);
}

#[test]
fn a_not_null_test_on_a_non_key_column_is_a_real_scope() {
    let c = child2();
    let p = parent2();
    // `kind` is not the key: the filter stays, and the key's own not-null half stays inside it
    let sql = "SELECT * FROM child AS _c WHERE _c.kind IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.a = _c.a AND _p.b = _c.b)";
    let fs = facts(sql);
    let scope = Predicate::is_not_null(col("kind"));
    assert_eq!(
        fs[0],
        Fact::inclusion("child", ["a", "b"])
            .references("parent", ["a", "b"])
            .child_filter(scope.clone())
            .build()
            .unwrap()
    );
    assert!(fs.contains(
        &Fact::not_null("child", "a")
            .filter(scope.clone())
            .build()
            .unwrap()
    ));
    assert!(fs.contains(&Fact::not_null("child", "b").filter(scope).build().unwrap()));
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn guards_on_every_column_of_a_composite_key_leave_no_not_null() {
    let c = child2();
    let p = parent2();
    let sql = "SELECT * FROM child AS _c WHERE _c.a IS NOT NULL AND _c.b IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.a = _c.a AND _p.b = _c.b)";
    let expected = Fact::inclusion("child", ["a", "b"])
        .references("parent", ["a", "b"])
        .build()
        .unwrap();
    assert_eq!(facts(sql), vec![expected]);
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn a_guard_on_one_column_of_a_composite_key_does_not_exempt_the_other() {
    let c = child2();
    let p = parent2();
    // A child row with a = 1 and b NULL passes the guard, matches no parent through `=`, and is
    // listed: so b is non-null where a is. The nullable composite is not declared non-null.
    let sql = "SELECT * FROM child AS _c WHERE _c.a IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.a = _c.a AND _p.b = _c.b)";
    let fs = facts(sql);
    assert_eq!(
        fs,
        vec![
            Fact::inclusion("child", ["a", "b"])
                .references("parent", ["a", "b"])
                .build()
                .unwrap(),
            Fact::not_null("child", "b")
                .filter(Predicate::is_not_null(col("a")))
                .build()
                .unwrap(),
        ]
    );
    // the NULL-a rows are exempt (guarded out) and stay allowed
    let a_null = Instance::new()
        .with_rows(
            "child",
            vec![row([
                ("a", Value::Null),
                ("b", Value::from(1)),
                ("kind", Value::from("x")),
            ])],
        )
        .with_rows("parent", Vec::<kumosql_facts::Row>::new());
    assert!(fs.iter().all(|f| f.holds_in(&a_null).unwrap()));
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn the_anti_join_form_drops_the_same_redundant_guard() {
    let sql = "SELECT c.* FROM child AS c LEFT JOIN parent AS p ON c.k = p.k WHERE p.k IS NULL AND c.k IS NOT NULL";
    assert_eq!(
        facts(sql),
        vec![inclusion_fact(&["k"], &["k"], Matching::Sql)]
    );
    let c = child();
    let p = parent();
    assert_exact(sql, &[&c, &p]);
}

#[test]
fn guarded_inclusion_and_a_separate_not_null_check_state_both_halves() {
    // the pair #60 generates for "orders.customer_id references customers, and is not null"
    let c = child();
    let p = parent();
    let inc = "SELECT _c.k AS k, COUNT(*) AS violating_rows FROM child AS _c WHERE _c.k IS NOT NULL AND NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k) GROUP BY _c.k";
    let nn =
        "SELECT COUNT(*) AS violating_rows FROM child AS _t WHERE _t.k IS NULL HAVING COUNT(*) > 0";
    let mut both = facts(inc);
    both.extend(facts(nn));
    assert_eq!(
        both,
        vec![
            inclusion_fact(&["k"], &["k"], Matching::Sql),
            not_null("child", "k")
        ]
    );
    // together they say exactly what the unguarded check says
    let unguarded = facts(
        "SELECT * FROM child AS _c WHERE NOT EXISTS (SELECT 1 FROM parent AS _p WHERE _p.k = _c.k)",
    );
    assert_eq!(both, unguarded);
    let _ = (c, p);
}
