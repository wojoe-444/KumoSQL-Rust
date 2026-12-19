//! Computed row conditions through the whole loop: a fact is rendered as the check KumoSQL
//! generates, the check is mined back, and the recovered fact is the one the check came from. The
//! in-repo evaluator runs the generated query over every small instance, so a check that lists a
//! row exactly when the fact is violated (never on `UNKNOWN`) is shown, within that bound.
//!
//! Nothing here touches a warehouse, the file system or the network.

use kumosql::analysis::assertion_facts::mine_violation_sql;
use kumosql::checks::{violation_sql, CheckOptions};
use kumosql::facts::{add, col, lit, sub, Column, Fact, Instance, Predicate, Row, Value as Fv};
use kumosql::prover::eval::{evaluate_sql, Database, Table};
use kumosql::prover::Value as Sv;

fn conditions() -> Vec<(&'static str, Predicate)> {
    vec![
        ("column comparison", Predicate::le(col("a"), col("b"))),
        ("literal comparison", Predicate::ge(col("a"), lit(0))),
        ("in list", Predicate::in_list(col("a"), [1, 2])),
        (
            "is null or",
            Predicate::any([
                Predicate::is_null(col("a")),
                Predicate::gt(col("b"), lit(0)),
            ]),
        ),
        (
            "sum equals",
            Predicate::eq(add(col("a"), col("b")), col("c")),
        ),
        ("difference", Predicate::ge(sub(col("a"), col("b")), lit(0))),
        (
            "nested",
            Predicate::eq(col("c"), sub(add(col("a"), col("b")), lit(1))),
        ),
        (
            "negative literal",
            Predicate::gt(add(col("a"), lit(-1)), col("b")),
        ),
    ]
}

fn domain() -> Vec<Fv> {
    vec![Fv::Null, Fv::Int(-1), Fv::Int(0), Fv::Int(1), Fv::Int(2)]
}

fn sv(v: &Fv) -> Sv {
    match v {
        Fv::Null => Sv::Null,
        Fv::Bool(b) => Sv::Bool(*b),
        Fv::Int(i) => Sv::Int(*i),
        Fv::Str(s) => Sv::Str(s.clone()),
    }
}

#[test]
fn generated_checks_mine_back_to_the_same_fact_and_list_exactly_the_violations() {
    let options = CheckOptions::new();
    let none = |t: &str| Some(t.to_lowercase());
    for (name, predicate) in conditions() {
        let fact = Fact::row_predicate("t", predicate)
            .unknown_permitted()
            .build()
            .unwrap();
        let sql = violation_sql(&fact, &options).expect("a check").sql;
        let mined = mine_violation_sql(&sql, &none);
        assert!(mined.declined.is_empty(), "{name}: {:?}", mined.declined);
        let recovered: Vec<&Fact> = mined.recognized.iter().map(|r| &r.fact).collect();
        assert_eq!(recovered, vec![&fact], "{name}: {sql}");

        let mut instances = 0;
        for a in domain() {
            for b in domain() {
                for c in domain() {
                    let values = [("a", &a), ("b", &b), ("c", &c)];
                    let row: Row = values
                        .iter()
                        .map(|(n, v)| (Column::from(*n), (*v).clone()))
                        .collect();
                    let inst = Instance::new().with_rows("t", vec![row]);
                    let mut db = Database::new();
                    db.insert(
                        "t",
                        Table {
                            columns: vec!["a".into(), "b".into(), "c".into()],
                            rows: vec![vec![sv(&a), sv(&b), sv(&c)]],
                        },
                    );
                    let listed = !evaluate_sql(&sql, &db).expect("evaluates").rows.is_empty();
                    // evaluation errors (an overflow) cannot happen in this small domain
                    let holds = fact.holds_in(&inst).unwrap();
                    assert_eq!(listed, !holds, "{name}: a={a:?} b={b:?} c={c:?}");
                    instances += 1;
                }
            }
        }
        assert_eq!(instances, 125);
    }
}
