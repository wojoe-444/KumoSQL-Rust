//! Differential tests: the generated SQL, executed with the in-repo evaluator, must agree with
//! the reference semantics (`Fact::check`) on **every** small instance, and must return exactly
//! the violating keys and counts the reference semantics implies.
//!
//! The evaluator models a subset of BigQuery (see `kumosql_prover::eval`); it is the only
//! engine used, so nothing here touches a warehouse.

use std::collections::BTreeMap;

use kumosql_checks::{violation_sql, CheckOptions};
use kumosql_facts::{
    col, lit, Column, Fact, Instance, Matching, Predicate, Relation, Row, Value, ViolationReason,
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
