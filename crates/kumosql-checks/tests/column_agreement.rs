//! Differential and Dataform assertion tests for `Fact::ColumnAgreement`.

use std::collections::BTreeMap;

use kumosql_checks::{dataform_assertion, violation_sql, CheckOptions, TableRef};
use kumosql_facts::{col, lit, row, Fact, Instance, Matching, Predicate, Value};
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

fn to_db(inst: &Instance) -> Database {
    let mut db = Database::new();
    for (rel, cols) in [
        ("orders", vec!["k", "k2", "v", "v2", "active"]),
        ("customers", vec!["rk", "rk2", "rv", "rv2", "ractive"]),
    ] {
        if let Some(rows) = inst.rows(&rel.into()) {
            let tbl = Table {
                columns: cols.iter().map(|c| (*c).to_owned()).collect(),
                rows: rows
                    .iter()
                    .map(|r| {
                        cols.iter()
                            .map(|c| sv(r.get(&(*c).into()).unwrap_or(&Value::Null)))
                            .collect()
                    })
                    .collect(),
            };
            db.insert(rel, tbl);
        }
    }
    db
}

#[test]
fn column_agreement_sql_matches_reference_semantics_on_null_and_scope_cases() {
    let vals = [Value::Null, Value::Int(1), Value::Int(2)];
    let bools = [Value::Null, Value::Bool(true), Value::Bool(false)];

    let cases = [
        (
            Fact::column_agreement("orders", ["k"], ["v"])
                .with_reference("customers", ["rk"], ["rv"])
                .key_matching(Matching::Sql)
                .build()
                .unwrap(),
            "sql single",
        ),
        (
            Fact::column_agreement("orders", ["k"], ["v"])
                .with_reference("customers", ["rk"], ["rv"])
                .key_matching(Matching::NullSafe)
                .build()
                .unwrap(),
            "null_safe single",
        ),
        (
            Fact::column_agreement("orders", ["k", "k2"], ["v", "v2"])
                .with_reference("customers", ["rk", "rk2"], ["rv", "rv2"])
                .key_matching(Matching::Sql)
                .build()
                .unwrap(),
            "sql composite",
        ),
        (
            Fact::column_agreement("orders", ["k"], ["v"])
                .with_reference("customers", ["rk"], ["rv"])
                .source_filter(Predicate::eq(col("active"), lit(true)))
                .reference_filter(Predicate::eq(col("ractive"), lit(true)))
                .key_matching(Matching::NullSafe)
                .build()
                .unwrap(),
            "null_safe scoped",
        ),
    ];

    // Deterministic sample of instances covering NULL keys, NULL values, mismatches, duplicates.
    let mut instances = Vec::new();
    for ok in &vals {
        for ov in &vals {
            for rv in &vals {
                for oa in &bools {
                    instances.push(
                        Instance::new()
                            .with_rows(
                                "orders",
                                vec![row([
                                    ("k", ok.clone()),
                                    ("k2", Value::Int(1)),
                                    ("v", ov.clone()),
                                    ("v2", Value::Null),
                                    ("active", oa.clone()),
                                ])],
                            )
                            .with_rows(
                                "customers",
                                vec![row([
                                    ("rk", ok.clone()),
                                    ("rk2", Value::Int(1)),
                                    ("rv", rv.clone()),
                                    ("rv2", Value::Null),
                                    ("ractive", Value::Bool(true)),
                                ])],
                            ),
                    );
                }
            }
        }
    }
    // Add duplicate rows & cross-key mismatch instance.
    instances.push(
        Instance::new()
            .with_rows(
                "orders",
                vec![
                    row([
                        ("k", Value::Int(1)),
                        ("k2", Value::Null),
                        ("v", Value::Int(1)),
                        ("v2", Value::Int(2)),
                        ("active", Value::Bool(true)),
                    ]),
                    row([
                        ("k", Value::Int(1)),
                        ("k2", Value::Null),
                        ("v", Value::Int(1)),
                        ("v2", Value::Int(3)),
                        ("active", Value::Bool(true)),
                    ]),
                ],
            )
            .with_rows(
                "customers",
                vec![row([
                    ("rk", Value::Int(1)),
                    ("rk2", Value::Null),
                    ("rv", Value::Int(1)),
                    ("rv2", Value::Int(2)),
                    ("ractive", Value::Bool(true)),
                ])],
            ),
    );

    for (fact, label) in &cases {
        let check = violation_sql(fact, &CheckOptions::new()).unwrap();
        assert_eq!(check.kind, "column_agreement");
        for inst in &instances {
            let expected_holds = fact.holds_in(inst).unwrap();
            let db = to_db(inst);
            let out = evaluate_sql(&check.sql, &db)
                .unwrap_or_else(|e| panic!("{label} eval failed: {e}\n{}", check.sql));
            let sql_holds = out.rows.is_empty();
            assert_eq!(
                sql_holds, expected_holds,
                "{label}: sql_holds={sql_holds} expected_holds={expected_holds}\nsql:\n{}\ninst={inst:?}",
                check.sql
            );
        }
    }
}

#[test]
fn column_agreement_dataform_assertion_and_name_collision_safety() {
    let fact = Fact::column_agreement("sales.orders", ["_s", "violating_rows"], ["sales_region"])
        .with_reference("sales.customers", ["_r", "customer_id"], ["region"])
        .source_filter(Predicate::eq(col("active"), lit(true)))
        .build()
        .unwrap();
    let opts = CheckOptions::new()
        .bind("sales.orders", TableRef::dataform_in("sales", "orders"))
        .bind(
            "sales.customers",
            TableRef::dataform_in("sales", "customers"),
        );
    let assertion = dataform_assertion(&fact, &opts).unwrap();
    assert!(assertion.name.starts_with("kumosql_column_agreement_"));
    assert!(assertion.source.contains("${ref(\"sales\", \"orders\")}"));
    assert!(assertion
        .source
        .contains("${ref(\"sales\", \"customers\")}"));
    assert!(assertion.source.contains("IS DISTINCT FROM"));
    assert_eq!(
        assertion.dependencies,
        vec!["sales.customers", "sales.orders"]
    );

    let mut plain = violation_sql(&fact, &CheckOptions::new()).unwrap();
    let cols: BTreeMap<String, usize> = plain
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.to_lowercase(), i))
        .collect();
    assert_eq!(
        cols.len(),
        plain.columns.len(),
        "output names must not collide: {:?}",
        plain.columns
    );
    assert!(plain.sql.contains("INNER JOIN"));
    assert!(plain
        .columns
        .iter()
        .any(|c| c.starts_with("violating_rows_")));
    plain.columns.clear();
}
