//! Differential tests: the generated SQL, executed with the in-repo evaluator, must agree with
//! the reference semantics (`Fact::check`) on **every** small instance, and must return exactly
//! the violating keys and counts the reference semantics implies.
//!
//! The evaluator models a subset of BigQuery (see `kumosql_prover::eval`); it is the only
//! engine used, so nothing here touches a warehouse.

use std::collections::BTreeMap;

use kumosql_checks::{violation_sql, CheckOptions};
use kumosql_facts::{
    col, lit, AgreementMode, Column, ColumnAgreementFact, Fact, Instance, Matching, Predicate,
    Relation, Row, Truth, Value, ViolationReason,
};
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as Sv;

fn sv(v: &Value) -> Sv {
    match v {
        Value::Null => Sv::Null,
        Value::Bool(b) => Sv::Bool(*b),
        Value::Int(i) => Sv::Int(*i),
        Value::Str(s) => Sv::Str(s.clone()),
    }
}

/// A relation whose every bag of up to `max_rows` rows over the column domains is tried.
struct Rel {
    name: &'static str,
    columns: Vec<&'static str>,
    domains: Vec<Vec<Value>>,
    max_rows: usize,
}

impl Rel {
    fn new(
        name: &'static str,
        columns: &[&'static str],
        domain: &[Value],
        max_rows: usize,
    ) -> Self {
        Self {
            name,
            columns: columns.to_vec(),
            domains: columns.iter().map(|_| domain.to_vec()).collect(),
            max_rows,
        }
    }

    fn domain(mut self, column: &str, domain: &[Value]) -> Self {
        let i = self.columns.iter().position(|c| *c == column).unwrap();
        self.domains[i] = domain.to_vec();
        self
    }

    fn all_rows(&self) -> Vec<Vec<Value>> {
        let mut rows = vec![vec![]];
        for d in &self.domains {
            rows = rows
                .into_iter()
                .flat_map(|r| {
                    d.iter().map(move |v| {
                        let mut r = r.clone();
                        r.push(v.clone());
                        r
                    })
                })
                .collect();
        }
        rows
    }

    /// Every multiset of up to `max_rows` rows, each in one fixed order.
    fn bags(&self) -> Vec<Vec<Vec<Value>>> {
        let rows = self.all_rows();
        let mut out = vec![vec![]];
        let mut frontier: Vec<(Vec<usize>, Vec<Vec<Value>>)> = vec![(vec![], vec![])];
        for _ in 0..self.max_rows {
            let mut next = Vec::new();
            for (idx, bag) in &frontier {
                let start = idx.last().copied().unwrap_or(0);
                for (i, row) in rows.iter().enumerate().skip(start) {
                    let mut idx = idx.clone();
                    idx.push(i);
                    let mut bag = bag.clone();
                    bag.push(row.clone());
                    out.push(bag.clone());
                    next.push((idx, bag));
                }
            }
            frontier = next;
        }
        out
    }
}

fn row_of(columns: &[&str], values: &[Value]) -> Row {
    columns
        .iter()
        .zip(values)
        .map(|(c, v)| (Column::from(*c), v.clone()))
        .collect()
}

/// What the reference semantics says the query must return: for each violation, its rows grouped
/// by the output key columns, with the group size (and the reason for bag inclusion).
fn expected(
    fact: &Fact,
    instance: &Instance,
    key_columns: &[String],
    with_reason: bool,
) -> Vec<Vec<Sv>> {
    let mut out = Vec::new();
    for violation in fact.check(instance).unwrap() {
        let rows = instance.rows(&violation.relation).unwrap();
        let mut groups: BTreeMap<Vec<Value>, i64> = BTreeMap::new();
        for &i in &violation.rows {
            let key = key_columns
                .iter()
                .map(|c| rows[i][&Column::from(c.as_str())].clone())
                .collect();
            *groups.entry(key).or_default() += 1;
        }
        for (key, n) in groups {
            let mut r: Vec<Sv> = key.iter().map(sv).collect();
            r.push(Sv::Int(n));
            if with_reason {
                r.push(Sv::Str(
                    match violation.reason {
                        ViolationReason::MissingParent => "missing_parent",
                        ViolationReason::ExcessMultiplicity => "excess_multiplicity",
                        other => panic!("unexpected reason {other:?}"),
                    }
                    .to_owned(),
                ));
            }
            out.push(r);
        }
    }
    out
}

fn sorted(mut rows: Vec<Vec<Sv>>) -> Vec<String> {
    let mut keys: Vec<String> = rows.drain(..).map(|r| format!("{r:?}")).collect();
    keys.sort();
    keys
}

struct Plan {
    fact: Fact,
    options: CheckOptions,
    relations: Vec<Rel>,
    /// Output key columns, in order (the count column follows).
    keys: Vec<String>,
    with_reason: bool,
}

/// Runs every combination of bags and returns (instances tried, instances that violate).
fn run(plan: &Plan) -> (usize, usize) {
    let check = violation_sql(&plan.fact, &plan.options).unwrap();
    let per_relation: Vec<Vec<Vec<Vec<Value>>>> = plan.relations.iter().map(Rel::bags).collect();
    let mut counter = vec![0usize; per_relation.len()];
    let (mut tried, mut violating) = (0, 0);
    'outer: loop {
        let mut instance = Instance::new();
        let mut db = Database::new();
        for (r, rel) in plan.relations.iter().enumerate() {
            let bag = &per_relation[r][counter[r]];
            instance = instance.with_rows(
                Relation::from(rel.name),
                bag.iter().map(|v| row_of(&rel.columns, v)).collect(),
            );
            db.insert(
                rel.name,
                Table {
                    columns: rel.columns.iter().map(|c| (*c).to_owned()).collect(),
                    rows: bag.iter().map(|r| r.iter().map(sv).collect()).collect(),
                },
            );
        }
        let want = expected(&plan.fact, &instance, &plan.keys, plan.with_reason);
        let got = evaluate_sql(&check.sql, &db)
            .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{}", check.sql))
            .rows;
        tried += 1;
        if !want.is_empty() {
            violating += 1;
        }
        assert_eq!(
            sorted(got),
            sorted(want),
            "violating keys differ for {}\nsql:\n{}\ninstance: {instance:?}",
            plan.fact,
            check.sql
        );
        // advance the odometer
        for r in 0..counter.len() {
            counter[r] += 1;
            if counter[r] < per_relation[r].len() {
                continue 'outer;
            }
            counter[r] = 0;
        }
        break;
    }
    (tried, violating)
}

fn nulls_and(values: &[i64]) -> Vec<Value> {
    let mut d = vec![Value::Null];
    d.extend(values.iter().map(|v| Value::Int(*v)));
    d
}

fn check(plan: Plan) {
    let (tried, violating) = run(&plan);
    // The test is only meaningful when both outcomes occur.
    assert!(violating > 0, "no violating instance for {}", plan.fact);
    assert!(violating < tried, "every instance violates {}", plan.fact);
}

fn plan(fact: Fact, relations: Vec<Rel>, keys: &[&'static str]) -> Plan {
    Plan {
        fact,
        options: CheckOptions::new(),
        relations,
        keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        with_reason: false,
    }
}

#[test]
fn unique_null_safe_and_sql_matching() {
    for matching in [Matching::NullSafe, Matching::Sql] {
        let fact = Fact::unique("t")
            .columns(["a", "b"])
            .matching(matching)
            .build()
            .unwrap();
        check(plan(
            fact,
            vec![Rel::new("t", &["a", "b"], &nulls_and(&[1, 2]), 3)],
            &["a", "b"],
        ));
    }
}

#[test]
fn unique_single_column_with_scope() {
    for matching in [Matching::NullSafe, Matching::Sql] {
        let fact = Fact::unique("t")
            .columns(["a"])
            .filter(Predicate::gt(col("b"), lit(1)))
            .matching(matching)
            .build()
            .unwrap();
        check(plan(
            fact,
            vec![Rel::new("t", &["a", "b"], &nulls_and(&[1, 2]), 3)],
            &["a"],
        ));
    }
}

#[test]
fn functional_dependency_null_trap_and_matching() {
    for matching in [Matching::NullSafe, Matching::Sql] {
        let fact = Fact::functional_dependency("t", ["a"], ["b"])
            .determinant_matching(matching)
            .build()
            .unwrap();
        check(plan(
            fact,
            vec![Rel::new("t", &["a", "b"], &nulls_and(&[1, 2]), 3)],
            &["a"],
        ));
    }
}

#[test]
fn functional_dependency_several_dependents_scope_and_empty_determinant() {
    let multi = Fact::functional_dependency("t", ["a"], ["b", "c"])
        .filter(Predicate::is_not_null(col("a")))
        .build()
        .unwrap();
    check(plan(
        multi,
        vec![Rel::new("t", &["a", "b", "c"], &nulls_and(&[1]), 3)],
        &["a"],
    ));
    let constant = Fact::functional_dependency("t", Vec::<&str>::new(), ["b"])
        .build()
        .unwrap();
    check(plan(
        constant,
        vec![Rel::new("t", &["a", "b"], &nulls_and(&[1, 2]), 3)],
        &[],
    ));
}

#[test]
fn not_null_with_and_without_identity() {
    let fact = Fact::not_null("t", "b")
        .filter(Predicate::eq(col("a"), lit(1)))
        .build()
        .unwrap();
    check(plan(
        fact.clone(),
        vec![Rel::new("t", &["a", "b"], &nulls_and(&[1, 2]), 3)],
        &[],
    ));
    // identity columns: one row per violating row, no counts
    let options = CheckOptions::new().identity("t", ["id"]);
    let sql = violation_sql(&fact, &options).unwrap();
    assert_eq!(sql.columns, ["id"]);
    assert!(!sql.sql.contains("COUNT"));
}

#[test]
fn row_predicates_under_three_valued_logic() {
    let predicates = [
        Predicate::in_list(col("a"), [Value::Int(1), Value::Null]),
        Predicate::gt(col("a"), lit(1)).or(Predicate::is_null(col("b"))),
        Predicate::eq(col("a"), col("b")).negate(),
        Predicate::distinct(col("a"), lit(1)),
        Predicate::not_distinct(col("a"), col("b")).and(Predicate::ne(col("a"), lit(2))),
        Predicate::le(col("a"), lit(-1)).or(Predicate::True),
    ];
    for predicate in predicates {
        for permitted in [false, true] {
            let mut builder = Fact::row_predicate("t", predicate.clone());
            if permitted {
                builder = builder.unknown_permitted();
            }
            let fact = builder.build().unwrap();
            let mut p = plan(
                fact.clone(),
                vec![Rel::new("t", &["a", "b"], &nulls_and(&[1, 2]), 2)],
                &[],
            );
            // grouped by the predicate's columns, in name order
            p.keys = predicate
                .columns()
                .iter()
                .map(|c| c.as_str().to_owned())
                .collect();
            let (tried, violating) = run(&p);
            // a tautology never violates, and `a IN (1, NULL)` is never FALSE, so it cannot
            // violate when UNKNOWN is permitted; everything else violates somewhere
            let never = predicate == Predicate::le(col("a"), lit(-1)).or(Predicate::True)
                || (permitted && matches!(predicate, Predicate::In { .. }));
            if never {
                assert_eq!(violating, 0, "{fact}");
            } else {
                assert!(violating > 0 && violating < tried, "{fact}");
            }
        }
    }
}

#[test]
fn row_predicate_unknown_policy_differs_on_null() {
    let strong = Fact::row_predicate("t", Predicate::ge(col("a"), lit(0)))
        .build()
        .unwrap();
    let weak = Fact::row_predicate("t", Predicate::ge(col("a"), lit(0)))
        .unknown_permitted()
        .build()
        .unwrap();
    let mut db = Database::new();
    db.insert(
        "t",
        Table {
            columns: vec!["a".into()],
            rows: vec![vec![Sv::Null]],
        },
    );
    let run_one = |f: &Fact| {
        evaluate_sql(&violation_sql(f, &CheckOptions::new()).unwrap().sql, &db)
            .unwrap()
            .rows
            .len()
    };
    assert_eq!(run_one(&strong), 1, "NULL violates the strong reading");
    assert_eq!(
        run_one(&weak),
        0,
        "NULL is allowed when UNKNOWN is permitted"
    );
}

fn inclusion_plan(fact: Fact, child: Rel, parent: Rel, keys: &[&'static str], bag: bool) -> Plan {
    Plan {
        fact,
        options: CheckOptions::new(),
        relations: vec![child, parent],
        keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        with_reason: bag,
    }
}

#[test]
fn inclusion_set_all_matching_and_scope_combinations() {
    for matching in [Matching::Sql, Matching::NullSafe] {
        for child_filter in [None, Some(Predicate::is_not_null(col("g")))] {
            for parent_filter in [None, Some(Predicate::eq(col("f"), lit(true)))] {
                let mut b = Fact::inclusion("child", ["a"])
                    .references("parent", ["x"])
                    .matching(matching);
                if let Some(f) = child_filter.clone() {
                    b = b.child_filter(f);
                }
                if let Some(f) = parent_filter.clone() {
                    b = b.parent_filter(f);
                }
                check(inclusion_plan(
                    b.build().unwrap(),
                    Rel::new("child", &["a", "g"], &nulls_and(&[1, 2]), 2)
                        .domain("g", &nulls_and(&[1])),
                    Rel::new("parent", &["x", "f"], &nulls_and(&[1, 2]), 3)
                        .domain("f", &[Value::Null, Value::Bool(true), Value::Bool(false)]),
                    &["a"],
                    false,
                ));
            }
        }
    }
}

#[test]
fn inclusion_composite_key_with_partial_nulls() {
    for matching in [Matching::Sql, Matching::NullSafe] {
        check(inclusion_plan(
            Fact::inclusion("child", ["a", "b"])
                .references("parent", ["x", "y"])
                .matching(matching)
                .build()
                .unwrap(),
            Rel::new("child", &["a", "b"], &nulls_and(&[1]), 3),
            Rel::new("parent", &["x", "y"], &nulls_and(&[1]), 3),
            &["a", "b"],
            false,
        ));
    }
}

#[test]
fn inclusion_with_a_repeated_child_column() {
    check(inclusion_plan(
        Fact::inclusion("child", ["a", "a"])
            .references("parent", ["x", "y"])
            .build()
            .unwrap(),
        Rel::new("child", &["a"], &nulls_and(&[1, 2]), 3),
        Rel::new("parent", &["x", "y"], &nulls_and(&[1, 2]), 2),
        &["a"],
        false,
    ));
}

#[test]
fn bag_containment_counts_multiplicity() {
    for matching in [Matching::Sql, Matching::NullSafe] {
        check(inclusion_plan(
            Fact::inclusion("child", ["a"])
                .references("parent", ["x"])
                .matching(matching)
                .bag()
                .build()
                .unwrap(),
            Rel::new("child", &["a"], &nulls_and(&[1, 2]), 3),
            Rel::new("parent", &["x"], &nulls_and(&[1, 2]), 3),
            &["a"],
            true,
        ));
    }
    // composite, with scopes on both sides
    check(inclusion_plan(
        Fact::inclusion("child", ["a", "b"])
            .references("parent", ["x", "y"])
            .child_filter(Predicate::is_not_null(col("b")))
            .parent_filter(Predicate::ne(col("y"), lit(2)))
            .bag()
            .build()
            .unwrap(),
        Rel::new("child", &["a", "b"], &nulls_and(&[1]), 3),
        Rel::new("parent", &["x", "y"], &nulls_and(&[1]), 3),
        &["a", "b"],
        true,
    ));
}

#[test]
fn set_inclusion_ignores_multiplicity_but_bag_does_not() {
    // child has the tuple twice, parent once: set holds, bag is violated
    let mut db = Database::new();
    for (name, rows) in [
        ("child", vec![vec![Sv::Int(1)], vec![Sv::Int(1)]]),
        ("parent", vec![vec![Sv::Int(1)]]),
    ] {
        db.insert(
            name,
            Table {
                columns: vec![if name == "child" { "a" } else { "x" }.into()],
                rows,
            },
        );
    }
    let set = Fact::inclusion("child", ["a"])
        .references("parent", ["x"])
        .build()
        .unwrap();
    let bag = Fact::inclusion("child", ["a"])
        .references("parent", ["x"])
        .bag()
        .build()
        .unwrap();
    let rows = |f: &Fact| {
        evaluate_sql(&violation_sql(f, &CheckOptions::new()).unwrap().sql, &db)
            .unwrap()
            .rows
    };
    assert!(rows(&set).is_empty());
    assert_eq!(rows(&bag).len(), 1);
}

// ------------------------------------------------------------------ column agreement

/// What the agreement query must return, computed by brute force over joined pairs: per child key
/// (grouped null-safely, as `GROUP BY` does), the number of disagreeing joined rows. An
/// unmatched child row is one joined row (the parent side all `NULL`) under `LEFT JOIN`.
fn agreement_pairs(f: &ColumnAgreementFact, instance: &Instance) -> Vec<Vec<Sv>> {
    let in_scope = |scope: &kumosql_facts::Scope| -> Vec<Row> {
        instance
            .rows(&scope.relation)
            .unwrap()
            .iter()
            .filter(|r| scope.filter.evaluate(r).unwrap() == Truth::True)
            .cloned()
            .collect()
    };
    let project =
        |r: &Row, cols: &[Column]| -> Vec<Value> { cols.iter().map(|c| r[c].clone()).collect() };
    let parents = in_scope(&f.parent);
    let mut groups: BTreeMap<Vec<Value>, i64> = BTreeMap::new();
    for child in in_scope(&f.child) {
        let key = project(&child, &f.child_keys);
        let payload = project(&child, &f.child_columns);
        // SQL `=`: a NULL on either side never matches
        let matched: Vec<Vec<Value>> = parents
            .iter()
            .filter(|p| {
                let pk = project(p, &f.parent_keys);
                key.iter()
                    .zip(&pk)
                    .all(|(a, b)| !a.is_null() && !b.is_null() && a == b)
            })
            .map(|p| project(p, &f.parent_columns))
            .collect();
        let bad = if matched.is_empty() {
            i64::from(f.mode == AgreementMode::LeftJoin && payload.iter().any(|v| !v.is_null()))
        } else {
            // IS DISTINCT FROM: NULL equals NULL, NULL differs from a value
            matched.iter().filter(|p| **p != payload).count() as i64
        };
        if bad > 0 {
            *groups.entry(key).or_default() += bad;
        }
    }
    groups
        .into_iter()
        .map(|(key, n)| {
            let mut r: Vec<Sv> = key.iter().map(sv).collect();
            r.push(Sv::Int(n));
            r
        })
        .collect()
}

/// Runs every combination of child and parent bags: the generated query must list exactly the
/// brute-force violating key groups and counts, and must return no rows exactly when
/// `Fact::check` finds no violation (whose child keys are exactly the listed groups).
fn agreement(fact: Fact, child: Rel, parent: Rel) {
    let Fact::ColumnAgreement(f) = &fact else {
        panic!("not an agreement")
    };
    let check = violation_sql(&fact, &CheckOptions::new()).unwrap();
    let key_names: Vec<String> = distinct_keys(&f.child_keys);
    assert_eq!(check.columns[..key_names.len()], key_names[..]);
    let children = child.bags();
    let parents = parent.bags();
    let (mut tried, mut violating) = (0, 0);
    for cb in &children {
        for pb in &parents {
            let instance = Instance::new()
                .with_rows(
                    Relation::from(child.name),
                    cb.iter().map(|v| row_of(&child.columns, v)).collect(),
                )
                .with_rows(
                    Relation::from(parent.name),
                    pb.iter().map(|v| row_of(&parent.columns, v)).collect(),
                );
            let mut db = Database::new();
            for (rel, bag) in [(&child, cb), (&parent, pb)] {
                db.insert(
                    rel.name,
                    Table {
                        columns: rel.columns.iter().map(|c| (*c).to_owned()).collect(),
                        rows: bag.iter().map(|r| r.iter().map(sv).collect()).collect(),
                    },
                );
            }
            let got = evaluate_sql(&check.sql, &db)
                .unwrap_or_else(|e| panic!("evaluator failed: {e:?}\n{}", check.sql))
                .rows;
            let want = agreement_pairs(f, &instance);
            assert_eq!(
                sorted(got.clone()),
                sorted(want),
                "violating groups differ for {fact}\nsql:\n{}\ninstance: {instance:?}",
                check.sql
            );
            // The reference semantics: holds exactly when the query is empty, and the violating
            // child rows are exactly the listed key groups.
            let violations = fact.check(&instance).unwrap();
            assert_eq!(
                violations.is_empty(),
                got.is_empty(),
                "{fact}\n{instance:?}"
            );
            let rows = instance.rows(&f.child.relation).unwrap();
            let mut keys: Vec<Vec<Sv>> = violations
                .iter()
                .flat_map(|v| v.rows.iter())
                .map(|&i| {
                    key_names
                        .iter()
                        .map(|k| sv(&rows[i][&Column::from(k.as_str())]))
                        .collect()
                })
                .collect();
            keys.sort_by_key(|k| format!("{k:?}"));
            keys.dedup();
            let mut listed: Vec<Vec<Sv>> =
                got.iter().map(|r| r[..key_names.len()].to_vec()).collect();
            listed.sort_by_key(|k| format!("{k:?}"));
            assert_eq!(keys, listed, "{fact}\n{instance:?}");
            tried += 1;
            if !violations.is_empty() {
                violating += 1;
            }
        }
    }
    assert!(violating > 0, "no violating instance for {fact}");
    assert!(violating < tried, "every instance violates {fact}");
}

fn distinct_keys(columns: &[Column]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in columns {
        if !out.iter().any(|o| o == c.as_str()) {
            out.push(c.as_str().to_owned());
        }
    }
    out
}

#[test]
fn column_agreement_left_join_and_matched_only_exhaustive() {
    for mode in [AgreementMode::LeftJoin, AgreementMode::MatchedOnly] {
        let fact = Fact::column_agreement("ext_orders", ["location_id"])
            .references("dim_location", ["location_id"])
            .same_columns(["region"])
            .mode(mode)
            .build()
            .unwrap();
        // up to two rows per side over {NULL, 1, 2}: NULL keys, unmatched rows, NULL payloads and
        // a parent key that repeats with different payloads (fan-out) all occur
        agreement(
            fact,
            Rel::new(
                "ext_orders",
                &["location_id", "region"],
                &nulls_and(&[1, 2]),
                2,
            ),
            Rel::new(
                "dim_location",
                &["location_id", "region"],
                &nulls_and(&[1, 2]),
                2,
            ),
        );
    }
}

#[test]
fn column_agreement_two_payload_columns_and_renamed_parent_columns() {
    for mode in [AgreementMode::LeftJoin, AgreementMode::MatchedOnly] {
        let fact = Fact::column_agreement("ext_orders", ["location_id"])
            .references("dim_location", ["id"])
            .columns(["region", "subregion"], ["region_name", "subregion_name"])
            .mode(mode)
            .build()
            .unwrap();
        agreement(
            fact,
            Rel::new(
                "ext_orders",
                &["location_id", "region", "subregion"],
                &nulls_and(&[1]),
                2,
            ),
            Rel::new(
                "dim_location",
                &["id", "region_name", "subregion_name"],
                &nulls_and(&[1]),
                2,
            ),
        );
    }
}

#[test]
fn column_agreement_composite_key_with_partial_nulls() {
    for mode in [AgreementMode::LeftJoin, AgreementMode::MatchedOnly] {
        let fact = Fact::column_agreement("ext_orders", ["k1", "k2"])
            .references("dim_location", ["k1", "k2"])
            .same_columns(["region"])
            .mode(mode)
            .build()
            .unwrap();
        agreement(
            fact,
            Rel::new("ext_orders", &["k1", "k2", "region"], &nulls_and(&[1]), 2),
            Rel::new("dim_location", &["k1", "k2", "region"], &nulls_and(&[1]), 2),
        );
    }
}

#[test]
fn column_agreement_scopes_on_both_sides() {
    // The parent scope must stay inside the join: a child row whose only parent row is out of
    // scope is unmatched (LEFT JOIN: its payload must be NULL), not dropped from the check.
    for mode in [AgreementMode::LeftJoin, AgreementMode::MatchedOnly] {
        for child_filter in [None, Some(Predicate::is_not_null(col("g")))] {
            let mut b = Fact::column_agreement("ext_orders", ["location_id"])
                .references("dim_location", ["location_id"])
                .same_columns(["region"])
                .parent_filter(Predicate::eq(col("active"), lit(true)))
                .mode(mode);
            if let Some(f) = child_filter.clone() {
                b = b.child_filter(f);
            }
            agreement(
                b.build().unwrap(),
                Rel::new(
                    "ext_orders",
                    &["location_id", "region", "g"],
                    &nulls_and(&[1]),
                    2,
                ),
                Rel::new(
                    "dim_location",
                    &["location_id", "region", "active"],
                    &nulls_and(&[1]),
                    2,
                )
                .domain(
                    "active",
                    &[Value::Null, Value::Bool(true), Value::Bool(false)],
                ),
            );
        }
    }
}

#[test]
fn column_agreement_parent_scope_is_not_an_outer_filter() {
    // A child row whose parent is filtered out: under LEFT JOIN its non-NULL payload violates.
    // A WHERE-placed parent filter would have dropped the row and passed.
    let fact = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region"])
        .parent_filter(Predicate::eq(col("active"), lit(true)))
        .build()
        .unwrap();
    let check = violation_sql(&fact, &CheckOptions::new()).unwrap();
    let on = check.sql.find("ON").unwrap();
    let wh = check.sql.find("WHERE").unwrap();
    let active = check.sql.find("`active`").unwrap();
    assert!(on < active && active < wh, "{}", check.sql);
    let mut db = Database::new();
    db.insert(
        "ext_orders",
        Table {
            columns: vec!["location_id".into(), "region".into()],
            rows: vec![vec![Sv::Int(1), Sv::Str("north".into())]],
        },
    );
    db.insert(
        "dim_location",
        Table {
            columns: vec!["location_id".into(), "region".into(), "active".into()],
            rows: vec![vec![Sv::Int(1), Sv::Str("north".into()), Sv::Bool(false)]],
        },
    );
    assert_eq!(evaluate_sql(&check.sql, &db).unwrap().rows.len(), 1);
}

#[test]
fn column_agreement_sql_is_independent_of_column_order() {
    let a = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["region", "subregion"])
        .build()
        .unwrap();
    let b = Fact::column_agreement("ext_orders", ["location_id"])
        .references("dim_location", ["location_id"])
        .same_columns(["subregion", "region"])
        .build()
        .unwrap();
    assert_eq!(a.id(), b.id());
    let opts = CheckOptions::new();
    assert_eq!(
        violation_sql(&a, &opts).unwrap().sql,
        violation_sql(&b, &opts).unwrap().sql
    );
    let sql = violation_sql(&a, &opts).unwrap().sql;
    assert!(sql.contains("LEFT JOIN"), "{sql}");
    assert!(sql.contains("IS DISTINCT FROM"), "{sql}");
    assert!(!sql.contains("<>") && !sql.contains("!="), "{sql}");
}
