//! Functional dependencies in grouping rewrites, proofs and tie determinism (issue #65).
//!
//! Three layers of evidence, none of which sends data anywhere:
//!
//! * the **#55 `check_rule` harness**: the prover (with declared dependencies) is run as a rule on the
//!   whole conditional-proof corpus and no admission may be refuted by an executed instance;
//! * **exhaustive small databases**: every database of up to three rows over a tiny domain (NULLs
//!   included) is generated, filtered by the dependency's own violation query, and the original and
//!   rewritten queries must return the same bag on every database that keeps the promise;
//! * the **ROW_NUMBER corpus case** the evaluator cannot run (`fd-row-number-latest-row-per-key`):
//!   verified by the tie analysis plus an exhaustive model of every tie-break the engine may choose.

#[path = "conditional_fixtures/mod.rs"]
mod conditional_fixtures;

use std::collections::BTreeMap;

use conditional_fixtures::*;
use kumosql_prover::eval::{bag, evaluate_sql, Database, Table};
use kumosql_prover::fd_rewrite::{simplify_sql, Representative, RewriteKind, SimplifyOptions};
use kumosql_prover::{
    check_tie_determinism_with, prove_equivalent_smt, FunctionalDependency, ProverSchema,
    SmtOptions, SmtStatus, TableSchema, TieFacts, Value,
};

// ------------------------------------------------------------------------------ the corpus rule

#[test]
fn input_refusals_remain_terminal_with_dependencies() {
    use kumosql_prover::{prove_equivalent, EquivalenceStatus, ProveOptions};
    let table = TableSchema::new(["a", "b", "amount"])
        .with_types([("amount", "FLOAT64")])
        .with_functional_dependency(FunctionalDependency::new(["a"], ["b"]));
    let opts = ProveOptions {
        schema: Some(ProverSchema::new().with_table("t", table)),
        oracle: Some(std::sync::Arc::new(
            |_: &str, _: &kumosql_prover::SyntheticDataset| {
                panic!("invalid input reached the oracle")
            },
        )),
        ..Default::default()
    };
    let missing = "SELECT t.missing FROM t GROUP BY a, b, t.missing";
    let result = prove_equivalent(missing, missing, &opts);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
    assert!(result.reason.contains("absent"), "{result:?}");

    let sum = "SELECT SUM(amount) FROM t GROUP BY a, b";
    let result = prove_equivalent(sum, "SELECT SUM(amount) FROM t GROUP BY a", &opts);
    assert!(result.proven(), "{result:?}");
    assert!(result
        .assumptions
        .iter()
        .any(|a| a == kumosql_prover::canonical::FLOAT_AGGREGATION_ASSUMPTION));
    let result = prove_equivalent(sum, "SELECT SUM(DISTINCT amount) FROM t GROUP BY a", &opts);
    assert_eq!(result.status, EquivalenceStatus::Unknown, "{result:?}");
    assert!(result.reason.contains("aggregation order"), "{result:?}");
}

/// The dependencies of a corpus case, by premise id, in the prover's vocabulary.
fn declared(case_id: &str) -> Vec<(&'static str, &'static str, FunctionalDependency)> {
    match case_id {
        "fd-duplicate-rows-group-by-collapse" | "fd-is-not-a-key-distinct-removal" => {
            vec![("fd_a_b", "t", FunctionalDependency::new(["a"], ["b"]))]
        }
        "fd-row-number-latest-row-per-key" => vec![(
            "fd_order_customer",
            "events",
            FunctionalDependency::new(["order_id"], ["customer_id"]),
        )],
        _ => Vec::new(),
    }
}

fn schema_of(case: &Case) -> ProverSchema {
    let mut schema = case.prover_schema().unwrap_or_default();
    for (name, decl) in &case.tables {
        schema.add_table(name, TableSchema::new(&decl.columns));
    }
    for (_, table, fd) in declared(&case.id) {
        schema.add_table(table, TableSchema::default().with_functional_dependency(fd));
    }
    schema
}

/// The prover as a corpus rule: admit when it proves the pair equal, assuming the dependency
/// premises its proof lists.
fn prover_rule(case: &Case) -> RuleVerdict {
    let facts = declared(&case.id);
    if facts.is_empty() {
        return RuleVerdict::Abstains;
    }
    let schema = schema_of(case);
    let opts = SmtOptions {
        schema: Some(&schema),
        counterexamples: false,
        conditional: false,
        ..SmtOptions::default()
    };
    let r = prove_equivalent_smt(&case.rewrite.original, &case.rewrite.proposed, &opts);
    if !r.proven() {
        return RuleVerdict::Abstains;
    }
    let assumes = facts
        .iter()
        .filter(|(_, table, fd)| r.assumptions.iter().any(|a| *a == fd.text(table)))
        .map(|(id, _, _)| (*id).to_string())
        .collect();
    RuleVerdict::Admits { assumes }
}

#[test]
fn the_prover_with_dependencies_is_sound_on_the_corpus() {
    let corpus = load_corpus();
    let (findings, skipped) = check_rule(&corpus, prover_rule);
    assert_eq!(
        findings,
        vec![],
        "an admission was refuted by an executed instance"
    );
    // the one case the evaluator cannot run is skipped, never endorsed
    assert!(
        skipped
            .iter()
            .all(|s| s == "fd-row-number-latest-row-per-key"),
        "{skipped:?}"
    );
}

#[test]
fn the_prover_admits_the_valid_group_by_collapse_and_nothing_invalid() {
    let corpus = load_corpus();
    let case = corpus.case("fd-duplicate-rows-group-by-collapse").unwrap();
    match prover_rule(case) {
        RuleVerdict::Admits { assumes } => assert_eq!(assumes, ["fd_a_b"]),
        RuleVerdict::Abstains => panic!("the collapse is provable under a -> b"),
    }
    // an FD is not a key: DISTINCT cannot go
    let invalid = corpus.case("fd-is-not-a-key-distinct-removal").unwrap();
    assert!(matches!(prover_rule(invalid), RuleVerdict::Abstains));
    // every other case has no dependency to use
    for case in corpus.cases.iter().filter(|c| declared(&c.id).is_empty()) {
        assert!(
            matches!(prover_rule(case), RuleVerdict::Abstains),
            "{}",
            case.id
        );
    }
}

#[test]
fn the_proof_lists_the_exact_premise_and_is_lost_without_it() {
    let corpus = load_corpus();
    let case = corpus.case("fd-duplicate-rows-group-by-collapse").unwrap();
    let schema = schema_of(case);
    let r = prove_equivalent_smt(
        &case.rewrite.original,
        &case.rewrite.proposed,
        &SmtOptions {
            schema: Some(&schema),
            ..SmtOptions::default()
        },
    );
    assert!(r.proven(), "{r:?}");
    assert!(
        r.assumptions
            .iter()
            .any(|a| a == "(a) -> (b) in t (declared functional dependency)"),
        "{:?}",
        r.assumptions
    );
    // without the dependency the pair is refuted by a database the dependency would exclude
    let mut bare = ProverSchema::new();
    bare.add_table("t", TableSchema::new(["a", "b"]));
    let r = prove_equivalent_smt(
        &case.rewrite.original,
        &case.rewrite.proposed,
        &SmtOptions {
            schema: Some(&bare),
            ..SmtOptions::default()
        },
    );
    assert_eq!(r.status, SmtStatus::NotEquivalent, "{r:?}");
}

#[test]
fn a_counterexample_never_violates_a_declared_dependency() {
    // not equivalent even under a -> b: DISTINCT collapses duplicate rows
    let mut schema = ProverSchema::new();
    schema.add_table(
        "t",
        TableSchema::new(["a", "b"])
            .with_functional_dependency(FunctionalDependency::new(["a"], ["b"])),
    );
    let r = prove_equivalent_smt(
        "SELECT DISTINCT a, b FROM t",
        "SELECT a, b FROM t",
        &SmtOptions {
            schema: Some(&schema),
            ..SmtOptions::default()
        },
    );
    assert_eq!(r.status, SmtStatus::NotEquivalent, "{r:?}");
    let cx = r.counterexample.expect("a counterexample");
    let mut db = Database::new();
    for (name, rows) in &cx.tables {
        let columns = cx.columns[name].clone();
        let rows = rows
            .iter()
            .map(|r| columns.iter().map(|c| r[c].clone()).collect())
            .collect();
        db.insert(name, Table { columns, rows });
    }
    let violation = FunctionalDependency::new(["a"], ["b"]).violation_sql("t");
    assert!(
        evaluate_sql(&violation, &db).unwrap().rows.is_empty(),
        "{cx:?}"
    );
}

// ------------------------------------------------------------- exhaustive small databases

fn int_or_null(v: i64) -> Value {
    if v < 0 {
        Value::Null
    } else {
        Value::Int(v)
    }
}

/// Every database of at most three rows over `columns` (`-1` is NULL).
fn small_databases(table: &str, columns: &[&str], domains: &[&[i64]]) -> Vec<Database> {
    let mut rows: Vec<Vec<Value>> = vec![Vec::new()];
    for d in domains {
        rows = rows
            .into_iter()
            .flat_map(|r| {
                d.iter().map(move |v| {
                    let mut r = r.clone();
                    r.push(int_or_null(*v));
                    r
                })
            })
            .collect();
    }
    let mut out = Vec::new();
    let n = rows.len();
    let make = |picked: &[usize]| {
        let mut db = Database::new();
        db.insert(
            table,
            Table {
                columns: columns.iter().map(|c| c.to_string()).collect(),
                rows: picked.iter().map(|i| rows[*i].clone()).collect(),
            },
        );
        db
    };
    out.push(make(&[]));
    for a in 0..n {
        out.push(make(&[a]));
        for b in a..n {
            out.push(make(&[a, b]));
            for c in b..n {
                out.push(make(&[a, b, c]));
            }
        }
    }
    out
}

struct Exhaustive {
    kept_promise: usize,
    broke_promise: usize,
    /// Databases that break the promise and make the pair differ.
    differing_without_promise: usize,
}

/// Run `original` and `rewritten` on every small database. On databases that keep the dependency
/// (checked with its own violation query) they must agree; databases that break it are counted.
fn compare_exhaustively(
    original: &str,
    rewritten: &str,
    fd: &FunctionalDependency,
    table: &str,
    columns: &[&str],
    domains: &[&[i64]],
) -> Exhaustive {
    let violation = fd.violation_sql(table);
    let mut out = Exhaustive {
        kept_promise: 0,
        broke_promise: 0,
        differing_without_promise: 0,
    };
    for db in small_databases(table, columns, domains) {
        let holds = evaluate_sql(&violation, &db)
            .expect("violation query runs")
            .rows
            .is_empty();
        let a = evaluate_sql(original, &db).expect("original runs");
        let b = evaluate_sql(rewritten, &db).expect("rewritten runs");
        let same = bag(&a.rows) == bag(&b.rows);
        if holds {
            out.kept_promise += 1;
            assert!(
                same,
                "differ on a database that keeps the dependency: {:?}\n  {original}\n  {rewritten}\n  {:?} vs {:?}",
                db.tables, a.rows, b.rows
            );
        } else {
            out.broke_promise += 1;
            if !same {
                out.differing_without_promise += 1;
            }
        }
    }
    out
}

fn schema_t(fd: FunctionalDependency) -> ProverSchema {
    ProverSchema::new().with_table(
        "t",
        TableSchema::new(["a", "b", "c"]).with_functional_dependency(fd),
    )
}

const DOMAIN_AB: &[i64] = &[-1, 1, 2];
const DOMAIN_C: &[i64] = &[1, 2];

#[test]
fn group_by_simplification_agrees_on_every_database_that_keeps_the_dependency() {
    let fd = FunctionalDependency::new(["a"], ["b"]);
    let schema = schema_t(fd.clone());
    for original in [
        "SELECT a, b FROM t GROUP BY a, b",
        "SELECT a, b, COUNT(*) AS n, SUM(c) AS s FROM t GROUP BY a, b",
        "SELECT a, b, c FROM t GROUP BY a, b, c",
        "SELECT a, b + 1 AS b1, COUNT(*) AS n FROM t GROUP BY a, b HAVING b IS NOT NULL",
        "SELECT a, COUNT(*) AS n FROM t GROUP BY a, b",
        "SELECT DISTINCT a, b FROM t",
        "SELECT DISTINCT a, b, c FROM t",
        "SELECT t.a, t.b FROM t GROUP BY t.a, t.b",
    ] {
        let s = simplify_sql(original, &schema, &executable()).unwrap();
        assert!(s.changed(), "{original}: {:?}", s.declined);
        let r = compare_exhaustively(
            original,
            &s.sql(),
            &fd,
            "t",
            &["a", "b", "c"],
            &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C],
        );
        assert!(r.kept_promise > 200 && r.broke_promise > 50, "{original}");
        assert!(
            s.applied
                .iter()
                .all(|a| a.premises.iter().any(|p| p.contains("(a) -> (b) in t"))),
            "{original}: {:?}",
            s.applied
        );
    }
}

#[test]
fn the_dependency_is_necessary_for_the_group_by_simplification() {
    let fd = FunctionalDependency::new(["a"], ["b"]);
    let schema = schema_t(fd.clone());
    let s = simplify_sql("SELECT a, b FROM t GROUP BY a, b", &schema, &executable()).unwrap();
    let r = compare_exhaustively(
        "SELECT a, b FROM t GROUP BY a, b",
        &s.sql(),
        &fd,
        "t",
        &["a", "b", "c"],
        &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C],
    );
    assert!(
        r.differing_without_promise > 0,
        "databases that break a -> b must be able to tell the queries apart"
    );
}

#[test]
fn a_null_and_a_value_under_one_key_break_the_dependency() {
    // (1, NULL) and (1, 5): COUNT(DISTINCT b) is 1, yet b is not determined by a
    let fd = FunctionalDependency::new(["a"], ["b"]);
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![
                vec![Value::Int(1), Value::Null],
                vec![Value::Int(1), Value::Int(5)],
            ],
        },
    );
    let v = evaluate_sql(&fd.violation_sql("t"), &db).unwrap();
    assert_eq!(v.rows.len(), 1, "the mix is a violation");
    // and the simplification really would change the answer on it
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["a", "b"]).with_functional_dependency(fd.clone()),
    );
    let s = simplify_sql("SELECT a, b FROM t GROUP BY a, b", &schema, &executable()).unwrap();
    let before = evaluate_sql("SELECT a, b FROM t GROUP BY a, b", &db).unwrap();
    let after = evaluate_sql(&s.sql(), &db).unwrap();
    assert_ne!(bag(&before.rows), bag(&after.rows));
    // all-NULL dependents under one key keep the dependency
    db.tables["t"].rows = vec![
        vec![Value::Int(1), Value::Null],
        vec![Value::Int(1), Value::Null],
    ];
    assert!(evaluate_sql(&fd.violation_sql("t"), &db)
        .unwrap()
        .rows
        .is_empty());
}

#[test]
fn duplicate_identical_rows_keep_the_dependency_and_distinct_stays() {
    let fd = FunctionalDependency::new(["a"], ["b"]);
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(1), Value::Int(10)],
            ],
        },
    );
    assert!(evaluate_sql(&fd.violation_sql("t"), &db)
        .unwrap()
        .rows
        .is_empty());
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["a", "b"]).with_functional_dependency(fd),
    );
    // grouping may use it...
    let s = simplify_sql("SELECT a, b FROM t GROUP BY a, b", &schema, &executable()).unwrap();
    assert!(s.changed());
    assert_eq!(
        bag(&evaluate_sql(&s.sql(), &db).unwrap().rows),
        bag(&evaluate_sql("SELECT a, b FROM t GROUP BY a, b", &db)
            .unwrap()
            .rows)
    );
    // ...but DISTINCT is never dropped because of it
    let s = simplify_sql("SELECT DISTINCT a, b FROM t", &schema, &executable()).unwrap();
    assert!(s
        .applied
        .iter()
        .all(|a| a.kind != RewriteKind::DistinctRemovedByKey));
    assert!(
        !s.sql().contains("FROM t\n") && !s.sql().ends_with("SELECT a, b FROM t"),
        "{}",
        s.sql()
    );
    let after = evaluate_sql(&s.sql(), &db).unwrap();
    assert_eq!(
        after.rows.len(),
        1,
        "duplicates still collapse: {}",
        s.sql()
    );
}

#[test]
fn a_scoped_dependency_is_used_only_on_its_row_set() {
    let fd = FunctionalDependency::new(["a"], ["b"]).scoped("c = 1");
    let schema = schema_t(fd.clone());
    let go = |sql: &str| simplify_sql(sql, &schema, &executable()).unwrap();
    // another row set, or none: the dependency says nothing about these rows
    assert!(!go("SELECT a, b FROM t GROUP BY a, b").changed());
    assert!(!go("SELECT a, b FROM t WHERE c = 2 GROUP BY a, b").changed());
    assert!(!go("SELECT a, b FROM t WHERE c = 1 OR c = 2 GROUP BY a, b").changed());
    // its own row set
    let sql = "SELECT a, b FROM t WHERE c = 1 GROUP BY a, b";
    let s = go(sql);
    assert!(s.changed());
    assert!(
        s.premises()
            .iter()
            .any(|p| p.contains("within the declared scope")),
        "{:?}",
        s.premises()
    );
    // on every database where the scoped dependency holds, even if it fails elsewhere
    let r = compare_exhaustively(
        sql,
        &s.sql(),
        &fd,
        "t",
        &["a", "b", "c"],
        &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C],
    );
    assert!(r.kept_promise > 100);
    // and the unfiltered rewrite would be wrong on databases that keep the scoped dependency
    let wrong = "SELECT a, MAX(b) AS b FROM t GROUP BY a";
    let r =
        compare_exhaustively_allowing_differences("SELECT a, b FROM t GROUP BY a, b", wrong, &fd);
    assert!(
        r > 0,
        "a scoped dependency must not justify the rewrite on all rows"
    );
}

fn compare_exhaustively_allowing_differences(
    original: &str,
    rewritten: &str,
    fd: &FunctionalDependency,
) -> usize {
    let violation = fd.violation_sql("t");
    let mut differing = 0;
    for db in small_databases("t", &["a", "b", "c"], &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C]) {
        if !evaluate_sql(&violation, &db).unwrap().rows.is_empty() {
            continue;
        }
        let a = evaluate_sql(original, &db).unwrap();
        let b = evaluate_sql(rewritten, &db).unwrap();
        if bag(&a.rows) != bag(&b.rows) {
            differing += 1;
        }
    }
    differing
}

#[test]
fn a_partial_determinant_does_not_license_the_rewrite() {
    let fd = FunctionalDependency::new(["a", "c"], ["b"]);
    let schema = schema_t(fd.clone());
    // (a, c) -> b: grouping by a alone does not remove b
    let s = simplify_sql("SELECT a, b FROM t GROUP BY a, b", &schema, &executable()).unwrap();
    assert!(!s.changed());
    let differing = compare_exhaustively_allowing_differences_with(
        "SELECT a, b FROM t GROUP BY a, b",
        "SELECT a, MAX(b) AS b FROM t GROUP BY a",
        &fd,
    );
    assert!(
        differing > 0,
        "the shortcut is wrong on databases that keep (a, c) -> b"
    );
    // both determinant columns grouped: allowed, and exhaustively checked
    let sql = "SELECT a, c, b, COUNT(*) AS n FROM t GROUP BY a, c, b";
    let s = simplify_sql(sql, &schema, &executable()).unwrap();
    assert!(s.changed());
    compare_exhaustively(
        sql,
        &s.sql(),
        &fd,
        "t",
        &["a", "b", "c"],
        &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C],
    );
}

fn compare_exhaustively_allowing_differences_with(
    original: &str,
    rewritten: &str,
    fd: &FunctionalDependency,
) -> usize {
    compare_exhaustively_allowing_differences(original, rewritten, fd)
}

#[test]
fn a_sql_matching_determinant_is_used_only_when_it_is_known_non_null() {
    let fd = FunctionalDependency::new(["a"], ["b"]).sql_matching();
    let schema = schema_t(fd.clone());
    let go = |sql: &str| simplify_sql(sql, &schema, &executable()).unwrap();
    // NULL determinants are exempt from the dependency: rows (NULL, 1) and (NULL, 2) are legal
    assert!(!go("SELECT a, b FROM t GROUP BY a, b").changed());
    let sql = "SELECT a, b FROM t WHERE a IS NOT NULL GROUP BY a, b";
    let s = go(sql);
    assert!(s.changed());
    let r = compare_exhaustively(
        sql,
        &s.sql(),
        &fd,
        "t",
        &["a", "b", "c"],
        &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C],
    );
    assert!(r.kept_promise > 100);
    // a NOT NULL column works too
    let mut s2 = schema.clone();
    s2.table_mut("t").unwrap().not_null.push("a".into());
    let s = simplify_sql("SELECT a, b FROM t GROUP BY a, b", &s2, &executable()).unwrap();
    assert!(s.changed());
}

#[test]
fn constants_and_equi_joins_are_dependencies_and_a_global_aggregate_is_never_made() {
    let schema = ProverSchema::new()
        .with_table(
            "t",
            TableSchema::new(["a", "b", "c"]).with_types([("a", "INT64"), ("b", "INT64")]),
        )
        .with_table(
            "u",
            TableSchema::new(["id", "x"])
                .with_types([("id", "INT64")])
                .with_unique_key(["id"])
                .with_not_null(["id"]),
        );
    let go = |sql: &str| simplify_sql(sql, &schema, &executable()).unwrap();
    let sql = "SELECT a, b, COUNT(*) AS n FROM t WHERE a = 1 GROUP BY a, b";
    let s = go(sql);
    assert!(s.changed(), "{:?}", s.declined);
    // exhaustive: the constant filter, no declared dependency at all
    let fd_none = FunctionalDependency::new(Vec::<String>::new(), ["a"]).scoped("a = 1");
    compare_exhaustively(
        sql,
        &s.sql(),
        &fd_none,
        "t",
        &["a", "b", "c"],
        &[DOMAIN_AB, DOMAIN_AB, DOMAIN_C],
    );
    // a lone grouping column stays: no GROUP BY would be a global aggregate (one row for an empty input)
    let s = go("SELECT a, COUNT(*) AS n FROM t WHERE a = 1 GROUP BY a");
    assert!(!s.changed());
    let all_constant = go("SELECT a, b, COUNT(*) AS n FROM t WHERE a = 1 AND b = 2 GROUP BY a, b");
    assert!(
        all_constant.sql().contains("GROUP BY"),
        "{}",
        all_constant.sql()
    );
    let empty = Database::new();
    let mut db = empty.clone();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into(), "c".into()],
            rows: vec![],
        },
    );
    assert!(evaluate_sql(&all_constant.sql(), &db)
        .unwrap()
        .rows
        .is_empty());
    // the join to a unique key
    let sql = "SELECT t.a, u.x, COUNT(*) AS n FROM t JOIN u ON t.a = u.id GROUP BY t.a, u.x";
    let s = go(sql);
    assert!(s.changed());
    assert!(
        s.premises()
            .iter()
            .any(|p| p.contains("(id) is unique in u")),
        "{:?}",
        s.premises()
    );
    // without the key the join may match several rows: nothing is determined
    let no_key = ProverSchema::new()
        .with_table(
            "t",
            TableSchema::new(["a", "b", "c"]).with_types([("a", "INT64"), ("b", "INT64")]),
        )
        .with_table(
            "u",
            TableSchema::new(["id", "x"]).with_types([("id", "INT64")]),
        );
    assert!(!simplify_sql(sql, &no_key, &executable()).unwrap().changed());
}

#[test]
fn rewrites_are_equal_to_the_original_on_a_join_to_a_unique_key() {
    // executed: orders (customer_id) joined to customers (id unique); grouping by the customer's name
    let schema = ProverSchema::new()
        .with_table(
            "o",
            TableSchema::new(["cid", "amount"]).with_types([("cid", "INT64")]),
        )
        .with_table(
            "c",
            TableSchema::new(["id", "name"])
                .with_types([("id", "INT64")])
                .with_unique_key(["id"])
                .with_not_null(["id"]),
        );
    let original = "SELECT o.cid, c.name, SUM(o.amount) AS total FROM o JOIN c ON o.cid = c.id GROUP BY o.cid, c.name";
    let s = simplify_sql(original, &schema, &executable()).unwrap();
    assert!(s.changed(), "{:?}", s.declined);
    let mut checked = 0;
    for cid_rows in small_orders() {
        for names in [
            vec![(1, "x"), (2, "y")],
            vec![(1, "x"), (2, "x")],
            vec![(1, "x")],
        ] {
            let mut db = Database::new();
            db.insert(
                "o",
                Table {
                    columns: vec!["cid".into(), "amount".into()],
                    rows: cid_rows
                        .iter()
                        .map(|(c, a)| vec![int_or_null(*c), Value::Int(*a)])
                        .collect(),
                },
            );
            db.insert(
                "c",
                Table {
                    columns: vec!["id".into(), "name".into()],
                    rows: names
                        .iter()
                        .map(|(i, n)| vec![Value::Int(*i), Value::Str((*n).into())])
                        .collect(),
                },
            );
            let a = evaluate_sql(original, &db).unwrap();
            let b = evaluate_sql(&s.sql(), &db).unwrap();
            assert_eq!(bag(&a.rows), bag(&b.rows), "{:?}", db.tables);
            checked += 1;
        }
    }
    assert!(checked > 50);
}

#[test]
fn a_dependent_read_without_its_qualifier_keeps_the_group_by() {
    // With a join, `name` is c.name, but only `c.name` resolves to the column the rewrite
    // replaces: dropping c.name from GROUP BY left `UPPER(name)` or `ORDER BY name` reading a
    // column that is neither grouped nor aggregated, which BigQuery rejects.
    let schema = ProverSchema::new()
        .with_table(
            "o",
            TableSchema::new(["cid", "amount"]).with_types([("cid", "INT64")]),
        )
        .with_table(
            "c",
            TableSchema::new(["id", "name"])
                .with_types([("id", "INT64"), ("name", "STRING")])
                .with_unique_key(["id"])
                .with_not_null(["id"]),
        )
        .with_table(
            "t",
            TableSchema::new(["a", "b"])
                .with_types([("a", "INT64")])
                .with_functional_dependency(FunctionalDependency::new(["a"], ["b"])),
        );
    for sql in [
        "SELECT o.cid, name, SUM(o.amount) AS total FROM o JOIN c ON o.cid = c.id GROUP BY o.cid, c.name",
        "SELECT o.cid, UPPER(name) AS u FROM o JOIN c ON o.cid = c.id GROUP BY o.cid, c.name",
        "SELECT o.cid, c.name AS n FROM o JOIN c ON o.cid = c.id GROUP BY o.cid, c.name ORDER BY name",
        "SELECT o.cid, COUNT(*) AS k FROM o JOIN c ON o.cid = c.id GROUP BY o.cid, c.name HAVING MAX(o.amount) > LENGTH(name)",
        // a path through the dependent: b.f reads b
        "SELECT a, b.f AS f FROM t GROUP BY a, b",
        "SELECT a, t.b.f AS f FROM t GROUP BY a, b",
    ] {
        let s = simplify_sql(sql, &schema, &executable()).unwrap();
        assert!(!s.changed(), "{sql} became {}", s.sql());
        assert!(
            s.declined.iter().any(|d| d.reason.contains("cannot be rewritten")),
            "{sql}: {:?}",
            s.declined
        );
    }
    // qualified or aggregated, the dependent is still rewritten
    let sql = "SELECT o.cid, UPPER(c.name) AS u, MAX(name) AS m FROM o JOIN c ON o.cid = c.id GROUP BY o.cid, c.name";
    let s = simplify_sql(sql, &schema, &executable()).unwrap();
    assert_eq!(
        s.sql(),
        "SELECT o.cid, UPPER(MAX(c.name)) AS u, MAX(name) AS m FROM o JOIN c ON o.cid = c.id GROUP BY o.cid",
        "{:?}",
        s.declined
    );
}

fn small_orders() -> Vec<Vec<(i64, i64)>> {
    let one = [(1, 5), (2, 7), (-1, 3), (3, 1)];
    let mut out = vec![vec![]];
    for a in 0..one.len() {
        out.push(vec![one[a]]);
        for b in a..one.len() {
            out.push(vec![one[a], one[b]]);
            for c in b..one.len() {
                out.push(vec![one[a], one[b], one[c]]);
            }
        }
    }
    out
}

#[test]
fn proofs_use_scoped_dependencies_only_with_the_same_filter() {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "t",
        TableSchema::new(["a", "b", "c"])
            .with_functional_dependency(FunctionalDependency::new(["a"], ["b"]).scoped("c = 1")),
    );
    let prove = |l: &str, r: &str| {
        prove_equivalent_smt(
            l,
            r,
            &SmtOptions {
                schema: Some(&schema),
                ..SmtOptions::default()
            },
        )
    };
    let scoped = prove(
        "SELECT a, b FROM t WHERE c = 1 GROUP BY a, b",
        "SELECT a, MAX(b) AS b FROM t WHERE c = 1 GROUP BY a",
    );
    assert!(scoped.proven(), "{scoped:?}");
    assert!(
        scoped
            .assumptions
            .iter()
            .any(|a| a.contains("within the declared scope")),
        "{:?}",
        scoped.assumptions
    );
    for (l, r) in [
        (
            "SELECT a, b FROM t GROUP BY a, b",
            "SELECT a, MAX(b) AS b FROM t GROUP BY a",
        ),
        (
            "SELECT a, b FROM t WHERE c = 2 GROUP BY a, b",
            "SELECT a, MAX(b) AS b FROM t WHERE c = 2 GROUP BY a",
        ),
    ] {
        let r = prove(l, r);
        assert!(!r.proven(), "{r:?}");
    }
}

#[test]
fn any_value_min_and_max_of_a_determined_column_compare_equal() {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "t",
        TableSchema::new(["a", "b", "c"])
            .with_functional_dependency(FunctionalDependency::new(["a"], ["b"])),
    );
    let prove = |l: &str, r: &str| {
        prove_equivalent_smt(
            l,
            r,
            &SmtOptions {
                schema: Some(&schema),
                ..SmtOptions::default()
            },
        )
    };
    let r = prove(
        "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a",
        "SELECT a, MIN(b) AS b FROM t GROUP BY a",
    );
    assert!(r.proven(), "{r:?}");
    // GROUP BY binds to c through the output alias, so a -> b cannot justify MIN = MAX.
    let r = prove(
        "SELECT c AS a, MIN(b) AS lo FROM t GROUP BY a",
        "SELECT c AS a, MAX(b) AS lo FROM t GROUP BY a",
    );
    assert!(!r.proven(), "{r:?}");
    // an undetermined column is not interchangeable
    let r = prove(
        "SELECT a, MAX(c) AS b FROM t GROUP BY a",
        "SELECT a, MIN(c) AS b FROM t GROUP BY a",
    );
    assert!(!r.proven(), "{r:?}");
    // and without the dependency ANY_VALUE blocks the proof
    let bare = ProverSchema::new().with_table("t", TableSchema::new(["a", "b", "c"]));
    let r = prove_equivalent_smt(
        "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a",
        "SELECT a, MIN(b) AS b FROM t GROUP BY a",
        &SmtOptions {
            schema: Some(&bare),
            ..SmtOptions::default()
        },
    );
    assert!(!r.proven());
}

#[test]
fn min_and_max_of_a_determined_column_need_a_grouping_that_compares_exactly() {
    // k -> x holds by value on ('A', 1) and ('a', 2), but GROUP BY k under und:ci puts both rows
    // in one group, whose MIN(x) is 1 and MAX(x) is 2. FLOAT64 groups 0.0 and -0.0 the same way
    // (F-01).
    for (ty, proven) in [
        ("STRING COLLATE 'und:ci'", false),
        ("FLOAT64", false),
        ("INT64", true),
    ] {
        let schema = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["k", "x"])
                .with_types([("k", ty), ("x", "INT64")])
                .with_functional_dependency(FunctionalDependency::new(["k"], ["x"])),
        );
        let opts = SmtOptions {
            schema: Some(&schema),
            ..SmtOptions::default()
        };
        for (l, r) in [
            (
                "SELECT k, MIN(x) AS x FROM t GROUP BY k",
                "SELECT k, MAX(x) AS x FROM t GROUP BY k",
            ),
            (
                "SELECT k, ANY_VALUE(x) AS x FROM t GROUP BY k",
                "SELECT k, MIN(x) AS x FROM t GROUP BY k",
            ),
        ] {
            let r = prove_equivalent_smt(l, r, &opts);
            assert_eq!(r.proven(), proven, "{ty}: {l}: {r:?}");
            if proven {
                assert!(
                    r.assumptions
                        .iter()
                        .any(|a| a == "t.k holds INT64 values (declared type)"),
                    "{r:?}"
                );
            }
        }
    }
}

#[test]
fn a_dependent_or_key_that_compares_inexactly_proves_and_rewrites_nothing() {
    // a -> x makes the rows of a group agree on x as GROUP BY compares it, which under und:ci
    // (or for INTERVAL, FLOAT64) leaves 'A' and 'a' apart: MIN(x) is 'A', MAX(x) is 'a', and
    // MAX(x) is no longer the x the row showed.
    let inexact = [
        "STRING COLLATE 'und:ci'",
        "STRING(10) COLLATE 'und:ci'",
        "INTERVAL",
        "FLOAT64",
    ];
    for ty in inexact.iter().copied().chain(["STRING", "INT64"]) {
        let exact = !inexact.contains(&ty);
        let schema = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["a", "x"])
                .with_types([("a", "INT64"), ("x", ty)])
                .with_functional_dependency(FunctionalDependency::new(["a"], ["x"])),
        );
        let opts = SmtOptions {
            schema: Some(&schema),
            ..SmtOptions::default()
        };
        for (l, r) in [
            (
                "SELECT a, MIN(x) AS x FROM t GROUP BY a",
                "SELECT a, MAX(x) AS x FROM t GROUP BY a",
            ),
            (
                "SELECT a, ANY_VALUE(x) AS x FROM t GROUP BY a",
                "SELECT a, MAX(x) AS x FROM t GROUP BY a",
            ),
        ] {
            let r = prove_equivalent_smt(l, r, &opts);
            assert_eq!(r.proven(), exact, "{ty}: {l}: {r:?}");
        }
        let sql = "SELECT a, x, COUNT(*) AS n FROM t GROUP BY a, x";
        let s = simplify_sql(sql, &schema, &SimplifyOptions::default()).unwrap();
        assert_eq!(s.changed(), exact, "{ty}: {}", s.sql());
        for sql in [
            "SELECT x, ROW_NUMBER() OVER (ORDER BY a) AS rn FROM t",
            "SELECT a, ANY_VALUE(x) AS x FROM t GROUP BY a",
        ] {
            let r = check_tie_determinism_with(sql, &schema.tie_facts());
            assert_eq!(r.deterministic(), exact, "{ty}: {sql}: {r:?}");
        }
    }
    // a -> k with k a key: the rows of a group agree on k only as GROUP BY compares it, and two
    // rows whose keys 'A' and 'a' compare equal are still two rows.
    for ty in inexact.iter().copied().chain(["STRING", "INT64"]) {
        let exact = !inexact.contains(&ty);
        let schema = ProverSchema::new().with_table(
            "t",
            TableSchema::new(["a", "k", "x"])
                .with_types([("a", "INT64"), ("k", ty), ("x", "INT64")])
                .with_unique_key(["k"])
                .with_functional_dependency(FunctionalDependency::new(["a"], ["k"])),
        );
        for sql in [
            "SELECT a, COUNT(*) AS n FROM t GROUP BY a, k, x",
            "SELECT a, x, COUNT(*) AS n FROM t GROUP BY a, x",
            "SELECT DISTINCT a, x FROM t",
        ] {
            let s = simplify_sql(sql, &schema, &SimplifyOptions::default()).unwrap();
            assert_eq!(s.changed(), exact, "{ty}: {sql} became {}", s.sql());
        }
    }
    // A determinant whose type has a parameter keeps its collation: GROUP BY k puts 'A' and 'a'
    // in one group although k -> x.
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["k", "x"])
            .with_types([("k", "STRING(10) COLLATE 'und:ci'"), ("x", "INT64")])
            .with_functional_dependency(FunctionalDependency::new(["k"], ["x"])),
    );
    let sql = "SELECT k, x, COUNT(*) AS n FROM t GROUP BY k, x";
    let s = simplify_sql(sql, &schema, &SimplifyOptions::default()).unwrap();
    assert!(!s.changed(), "{}", s.sql());
}

#[test]
fn min_and_max_of_a_float_fixed_by_a_filter_are_not_interchangeable() {
    // WHERE f = 0.0 keeps 0.0 and -0.0, values that compare equal but can be told apart: the
    // filter fixes f to one class, not to one value. A FLOAT64 dependent is left alone.
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["k", "f", "g", "x", "z"])
            .with_types([
                ("k", "INT64"),
                ("f", "FLOAT64"),
                ("g", "FLOAT64"),
                ("x", "INT64"),
            ])
            .with_functional_dependency(FunctionalDependency::new(["z"], ["x"])),
    );
    let opts = SmtOptions {
        schema: Some(&schema),
        ..SmtOptions::default()
    };
    for (l, r) in [
        (
            "SELECT ANY_VALUE(f) AS m FROM t WHERE f = 0.0",
            "SELECT MIN(f) AS m FROM t WHERE f = 0.0",
        ),
        (
            "SELECT MAX(f) AS m FROM t WHERE f = 0.0",
            "SELECT MIN(f) AS m FROM t WHERE f = 0.0",
        ),
        (
            "SELECT k, MAX(g) AS m FROM t WHERE f = g GROUP BY k",
            "SELECT k, MIN(g) AS m FROM t WHERE f = g GROUP BY k",
        ),
    ] {
        let r = prove_equivalent_smt(l, r, &opts);
        assert!(!r.proven(), "{l}: {r:?}");
    }
    // an INT64 column fixed by a filter is one value
    let r = prove_equivalent_smt(
        "SELECT MAX(k) AS m FROM t WHERE k = 1",
        "SELECT MIN(k) AS m FROM t WHERE k = 1",
        &opts,
    );
    assert!(r.proven(), "{r:?}");
}

#[test]
fn a_float_equality_filter_is_not_a_dependency() {
    // f = g holds for 0.0 and -0.0, so it does not give g one value. The rows (1, 0.0, 0.0, 1)
    // and (1, 0.0, -0.0, 2) satisfy k -> f, f = g and g -> h, and are two groups of (k, h).
    let schema = ProverSchema::new().with_table(
        "t",
        TableSchema::new(["k", "f", "g", "h"])
            .with_types([
                ("k", "INT64"),
                ("f", "FLOAT64"),
                ("g", "FLOAT64"),
                ("h", "INT64"),
            ])
            .with_functional_dependency(FunctionalDependency::new(["k"], ["f"]))
            .with_functional_dependency(FunctionalDependency::new(["g"], ["h"])),
    );
    let opts = SmtOptions {
        schema: Some(&schema),
        ..SmtOptions::default()
    };
    for (l, r) in [
        (
            "SELECT k, h, COUNT(*) AS n FROM t WHERE f = g GROUP BY k, h",
            "SELECT k, MAX(h) AS h, COUNT(*) AS n FROM t WHERE f = g GROUP BY k",
        ),
        (
            "SELECT k, MIN(h) AS h FROM t WHERE f = g GROUP BY k",
            "SELECT k, MAX(h) AS h FROM t WHERE f = g GROUP BY k",
        ),
    ] {
        let r = prove_equivalent_smt(l, r, &opts);
        assert!(!r.proven(), "{l}: {r:?}");
    }
}

#[test]
fn repeated_left_join_key_keeps_matched_and_unmatched_groups() {
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![
                vec![Value::Int(1), Value::Int(1)],
                vec![Value::Int(1), Value::Int(2)],
            ],
        },
    );
    db.insert(
        "u",
        Table {
            columns: vec!["id".into(), "x".into()],
            rows: vec![vec![Value::Int(1), Value::Int(7)]],
        },
    );
    let schema = ProverSchema::new()
        .with_table(
            "t",
            TableSchema::new(["a", "b"]).with_types([("a", "INT64"), ("b", "INT64")]),
        )
        .with_table(
            "u",
            TableSchema::new(["id", "x"])
                .with_types([("id", "INT64")])
                .with_unique_key(["id"]),
        );
    let sql = "SELECT t.a,u.x FROM t LEFT JOIN u ON u.id=t.a AND u.id=t.b GROUP BY t.a,u.x";
    let result = simplify_sql(sql, &schema, &executable()).unwrap();
    assert_eq!(evaluate_sql(sql, &db).unwrap().rows.len(), 2);
    assert_eq!(evaluate_sql(&result.sql(), &db).unwrap().rows.len(), 2);
}

#[test]
fn having_reads_the_count_alias_after_ordinal_grouping() {
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![vec![Value::Int(1), Value::Int(0)]; 2],
        },
    );
    let schema = schema_t(FunctionalDependency::new(["a"], ["b"]));
    let grouped = "SELECT a, COUNT(*) AS b, b AS v FROM t GROUP BY 1,3";
    let sql = format!("{grouped} HAVING b > 1");
    let result = simplify_sql(&sql, &schema, &executable()).unwrap();
    assert!(!result.changed(), "{}", result.sql());
    // BigQuery reads a HAVING name that is also a SELECT alias as the alias,
    // even inside an aggregate. The local evaluator refuses such a name, so
    // spell out the SELECT alias to exercise the intended predicate.
    let count = format!("{grouped} HAVING COUNT(*) > 1");
    let expected = vec![vec![Value::Int(1), Value::Int(2), Value::Int(0)]];
    assert_eq!(evaluate_sql(&count, &db).unwrap().rows, expected);
    // `MAX(b)` reads the alias: an aggregate of an aggregate, not the column.
    let dependent = format!("{grouped} HAVING MAX(b) > 1");
    assert!(evaluate_sql(&dependent, &db).is_err());
}

#[test]
fn a_projected_integer_is_not_reinterpreted_as_an_ordinal() {
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into(), "b".into()],
            rows: vec![vec![Value::Int(1), Value::Int(7)]; 2],
        },
    );
    let schema = schema_t(FunctionalDependency::new(["a"], ["b"]));
    let sql = "SELECT 99 AS k,a,b FROM t GROUP BY 1,2,3";
    let result = simplify_sql(sql, &schema, &executable()).unwrap();
    assert!(result.changed());
    assert_eq!(
        bag(&evaluate_sql(sql, &db).unwrap().rows),
        bag(&evaluate_sql(&result.sql(), &db).unwrap().rows)
    );
}

#[test]
fn float_dependents_are_left_alone() {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "t",
        TableSchema::new(["a", "b"])
            .with_types([("b", "FLOAT64")])
            .with_functional_dependency(FunctionalDependency::new(["a"], ["b"])),
    );
    let s = simplify_sql("SELECT a, b FROM t GROUP BY a, b", &schema, &executable()).unwrap();
    assert!(!s.changed());
    assert!(s.declined[0].reason.contains("FLOAT64"));
    let _ = Representative::Auto;
}

// ----------------------------------------------------------------- ROW_NUMBER latest row per key

/// Every way an engine may break ties: for each order, the latest row (by `updated_at`) is any of
/// the rows tied on it. Returns the set of possible result bags of the original query.
fn possible_latest_rows(events: &[Event<'_>]) -> Vec<BTreeMap<(i64, Option<String>), usize>> {
    let mut orders: BTreeMap<i64, Vec<&Event<'_>>> = BTreeMap::new();
    for e in events {
        orders.entry(e.0).or_default().push(e);
    }
    let mut results: Vec<BTreeMap<(i64, Option<String>), usize>> = vec![BTreeMap::new()];
    for (order, rows) in orders {
        let latest = rows.iter().map(|r| r.2).max().unwrap();
        let candidates: Vec<&&Event<'_>> = rows.iter().filter(|r| r.2 == latest).collect();
        let mut next = Vec::new();
        for partial in &results {
            for c in &candidates {
                let mut m = partial.clone();
                *m.entry((order, c.1.map(str::to_string))).or_default() += 1;
                next.push(m);
            }
        }
        results = next;
    }
    results.sort();
    results.dedup();
    results
}

/// `MAX(customer_id) GROUP BY order_id`, as the proposed query computes it.
fn max_per_order(events: &[Event<'_>]) -> BTreeMap<(i64, Option<String>), usize> {
    let mut by: BTreeMap<i64, Option<&str>> = BTreeMap::new();
    for e in events {
        let slot = by.entry(e.0).or_insert(None);
        if let Some(c) = e.1 {
            if slot.is_none_or(|s| c > s) {
                *slot = Some(c);
            }
        }
    }
    by.into_iter()
        .map(|(o, c)| ((o, c.map(str::to_string)), 1))
        .collect()
}

#[test]
fn row_number_latest_row_case_is_verified_by_the_tie_analysis_and_every_tie_break() {
    let corpus = load_corpus();
    let case = corpus.case("fd-row-number-latest-row-per-key").unwrap();
    // the evaluator cannot run it: reported as unsupported, never as verified
    assert!(matches!(
        run_case(case).outcome,
        Outcome::Unsupported { .. }
    ));

    // 1. the analysis: nondeterministic without the premise, deterministic under it
    let original = &case.rewrite.original;
    assert!(!check_tie_determinism_with(original, &TieFacts::default()).deterministic());
    let facts = TieFacts {
        functional_dependencies: [(
            "events".to_string(),
            vec![FunctionalDependency::new(["order_id"], ["customer_id"])],
        )]
        .into_iter()
        .collect(),
        ..TieFacts::default()
    };
    let report = check_tie_determinism_with(original, &facts);
    assert!(report.deterministic(), "{report:?}");
    assert!(report
        .judged_assuming
        .iter()
        .any(|j| j.contains("(order_id) -> (customer_id) in events")));

    // 2. the model: on every corpus instance, and on every small database
    let violation =
        FunctionalDependency::new(["order_id"], ["customer_id"]).violation_sql("events");
    let mut checked = 0;
    let customers: [Option<&str>; 3] = [Some("c1"), Some("c2"), None];
    let mut pool: Vec<Event<'_>> = Vec::new();
    for order in [1, 2] {
        for c in customers {
            for ts in [1, 2] {
                pool.push((order, c, ts));
            }
        }
    }
    let n = pool.len();
    let mut databases: Vec<Vec<Event<'_>>> = vec![vec![]];
    for a in 0..n {
        databases.push(vec![pool[a]]);
        for b in a..n {
            databases.push(vec![pool[a], pool[b]]);
            for c in b..n {
                databases.push(vec![pool[a], pool[b], pool[c]]);
            }
        }
    }
    let mut violated_and_differs = 0;
    for events in databases {
        let mut db = Database::new();
        db.insert(
            "events",
            Table {
                columns: vec!["order_id".into(), "customer_id".into(), "updated_at".into()],
                rows: events
                    .iter()
                    .map(|(o, c, t)| {
                        vec![
                            Value::Int(*o),
                            c.map_or(Value::Null, |s| Value::Str(s.to_string())),
                            Value::Int(*t),
                        ]
                    })
                    .collect(),
            },
        );
        let holds = evaluate_sql(&violation, &db).unwrap().rows.is_empty();
        let possible = possible_latest_rows(&events);
        let proposed = max_per_order(&events);
        if holds {
            // one possible answer whatever the tie-break, and it is the proposed one
            assert_eq!(possible, vec![proposed], "{events:?}");
            checked += 1;
        } else if possible != vec![proposed] {
            violated_and_differs += 1;
        }
    }
    assert!(checked > 100);
    assert!(
        violated_and_differs > 0,
        "the dependency is necessary: some violating database tells them apart"
    );

    // 3. the case's own instances agree with the model
    for instance in &case.instances {
        let events: Vec<Event<'_>> = instance
            .tables
            .get("events")
            .map(|rows| {
                rows.iter()
                    .map(|r| {
                        (
                            r[0].as_i64().unwrap(),
                            r[1].as_str(),
                            r[2].as_i64().unwrap(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let possible = possible_latest_rows(&events);
        let same = possible == vec![max_per_order(&events)];
        assert_eq!(same, instance.violates.is_empty(), "{}", instance.id);
    }
}

/// Simplify with MAX as the representative: the evaluator cannot run `ANY_VALUE`, and MAX is
/// equal to it exactly when the dependency holds.
fn executable() -> SimplifyOptions {
    SimplifyOptions {
        representative: Representative::Max,
        ..SimplifyOptions::default()
    }
}

/// `(order_id, customer_id, updated_at)`.
type Event<'a> = (i64, Option<&'a str>, i64);
