//! #160: eight pairs, each on all 48 singleton tables in the product of nullable
//! BOOL flag and two independent INT64 columns (NULL, -1, 0, 1). Only evaluated
//! DIV calls with a zero denominator can fail, including in a later WHEN.
//! No mixed types, AND/OR ordering, or multirow error ordering. Finite agreement
//! is not proof. A success/error difference refutes replacement, not a proof
//! scoped to joint success. Unknown verdicts are reported, never positive controls.
//!
//! Replay from the workspace (PowerShell):
//! $env:CARGO_INCREMENTAL='0'; $env:CARGO_PROFILE_TEST_DEBUG='0'
//! cargo test --offline --locked -j 2 -p kumosql-prover --test conditional_error_lab -- --nocapture

use kumosql_prover::{
    canonical::ERRORS_ASSUMPTION, evaluate_sql, prove_equivalent, Database, EquivalenceStatus,
    EvalError, ProveOptions, ProverSchema, Table, TableSchema, Value,
};

#[derive(Clone, Copy, Debug)]
struct Input {
    flag: Option<bool>,
    val: Option<i64>,
    den: Option<i64>,
}

#[derive(Debug, PartialEq)]
struct DivisionByZero;

type Outcome = Result<Option<i64>, DivisionByZero>;

impl Input {
    fn div(self, numerator: i64) -> Outcome {
        match self.den {
            None => Ok(None),
            Some(0) => Err(DivisionByZero),
            Some(den) => Ok(Some(numerator / den)),
        }
    }

    fn database(self) -> Database {
        let mut db = Database::new();
        db.insert(
            "t",
            Table {
                columns: ["flag", "val", "den"].map(String::from).into(),
                rows: vec![vec![
                    self.flag.map_or(Value::Null, Value::Bool),
                    self.val.map_or(Value::Null, Value::Int),
                    self.den.map_or(Value::Null, Value::Int),
                ]],
            },
        );
        db
    }
}

struct Projection(&'static str, fn(Input) -> Outcome);

impl Projection {
    fn sql(&self) -> String {
        format!("SELECT {} AS result FROM t", self.0)
    }

    fn check(&self, input: Input, db: &Database) -> Outcome {
        let expected = (self.1)(input);
        match evaluate_sql(&self.sql(), db) {
            Ok(result) => assert_eq!(
                result.rows,
                vec![vec![expected
                    .as_ref()
                    .expect("expected division error")
                    .map_or(Value::Null, Value::Int)]],
                "{} on {input:?}",
                self.0
            ),
            Err(EvalError::Runtime(reason)) => {
                assert_eq!(
                    expected,
                    Err(DivisionByZero),
                    "{} on {input:?}: {reason}",
                    self.0
                );
                assert_eq!(reason, "division by zero");
            }
            Err(EvalError::Unsupported(reason)) => panic!("unchecked {}: {reason}", self.0),
        }
        expected
    }
}

#[derive(Debug, Default, PartialEq)]
struct Differences {
    values: usize,
    new_errors: usize,
    shared_errors: usize,
}

fn check(left: Projection, right: Projection, expected: Differences) -> EquivalenceStatus {
    let mut observed = Differences::default();
    let ints = [None, Some(-1), Some(0), Some(1)];
    for flag in [None, Some(false), Some(true)] {
        for val in ints {
            for den in ints {
                let input = Input { flag, val, den };
                let db = input.database();
                match (left.check(input, &db), right.check(input, &db)) {
                    (Ok(before), Ok(after)) => observed.values += usize::from(before != after),
                    (Ok(_), Err(_)) => observed.new_errors += 1,
                    (Err(_), Err(_)) => observed.shared_errors += 1,
                    (Err(_), Ok(_)) => panic!("unexpected error removal on {input:?}"),
                }
            }
        }
    }
    assert_eq!(observed, expected, "{} vs {}", left.0, right.0);

    let mut schema = ProverSchema::new();
    schema.add_table(
        "t",
        TableSchema::new(["flag", "val", "den"]).with_types([
            ("flag", "BOOL"),
            ("val", "INT64"),
            ("den", "INT64"),
        ]),
    );
    let options = ProveOptions {
        schema: Some(schema),
        conditional: false,
        ..Default::default()
    };
    let verdict = prove_equivalent(&left.sql(), &right.sql(), &options);
    eprintln!(
        "{} vs {}: {observed:?}, {:?}",
        left.0, right.0, verdict.status
    );
    match verdict.status {
        EquivalenceStatus::Proven => {
            assert_eq!(observed.values, 0, "{verdict:?}");
            if observed.new_errors > 0 {
                assert!(verdict
                    .assumptions
                    .iter()
                    .any(|note| note == ERRORS_ASSUMPTION));
            }
        }
        EquivalenceStatus::NotEquivalent => {
            assert!(observed.values > 0, "{verdict:?}");
            assert!(verdict.counterexample.is_some());
        }
        EquivalenceStatus::Unknown => {
            assert!(!verdict.timed_out);
            assert!(
                verdict.normalized_left.is_some() && verdict.normalized_right.is_some(),
                "normalization rejected a fixture: {:?}",
                verdict.reason
            );
            assert_eq!(
                observed.values, 0,
                "expected a checked refutation: {verdict:?}"
            );
        }
    }
    verdict.status
}

const IF_DIV: Projection = Projection("IF(flag, DIV(1, den), val)", |row| {
    if row.flag == Some(true) {
        row.div(1)
    } else {
        Ok(row.val)
    }
});

const COALESCE_ZERO: Projection = Projection("COALESCE(val, 0, DIV(0, den))", |row| {
    Ok(row.val.or(Some(0)))
});

#[test]
fn proven_controls_preserve_selected_errors_and_nulls() {
    let searched = Projection(
        "CASE WHEN flag THEN DIV(1, den) ELSE val END",
        |row| match row.flag {
            Some(true) => row.div(1),
            Some(false) | None => Ok(row.val),
        },
    );
    assert_eq!(
        check(
            IF_DIV,
            searched,
            Differences {
                shared_errors: 4,
                ..Default::default()
            }
        ),
        EquivalenceStatus::Proven
    );
    let first = Projection("COALESCE(val, DIV(1, den))", |row| match row.val {
        Some(_) => Ok(row.val),
        None => row.div(1),
    });
    let fallback = Projection("IFNULL(val, DIV(1, den))", |row| {
        row.val.map_or_else(|| row.div(1), |val| Ok(Some(val)))
    });
    assert_eq!(
        check(
            first,
            fallback,
            Differences {
                shared_errors: 3,
                ..Default::default()
            }
        ),
        EquivalenceStatus::Proven
    );
}

#[test]
fn removing_unreachable_errors_vs_exposing_them() {
    check(
        COALESCE_ZERO,
        Projection("COALESCE(val, 0)", |row| Ok(Some(row.val.unwrap_or(0)))),
        Differences::default(),
    );
    check(
        COALESCE_ZERO,
        Projection("COALESCE(val, DIV(0, den), 0)", |row| match row.val {
            Some(_) => Ok(row.val),
            None => Ok(row.div(0)?.or(Some(0))),
        }),
        Differences {
            new_errors: 3,
            ..Default::default()
        },
    );
    check(
        Projection("IF(den = 0, val, DIV(1, den))", |row| {
            if row.den == Some(0) {
                Ok(row.val)
            } else {
                row.div(1)
            }
        }),
        Projection("DIV(1, den)", |row| row.div(1)),
        Differences {
            new_errors: 12,
            ..Default::default()
        },
    );
    check(
        Projection(
            "CASE WHEN den = 0 THEN val WHEN DIV(1, den) = 1 THEN 1 ELSE val END",
            |row| {
                if row.den == Some(0) {
                    return Ok(row.val);
                }
                if row.div(1)? == Some(1) {
                    Ok(Some(1))
                } else {
                    Ok(row.val)
                }
            },
        ),
        Projection(
            "CASE WHEN DIV(1, den) = 1 THEN 1 WHEN den = 0 THEN val ELSE val END",
            |row| {
                if row.div(1)? == Some(1) {
                    Ok(Some(1))
                } else {
                    Ok(row.val)
                }
            },
        ),
        Differences {
            new_errors: 12,
            ..Default::default()
        },
    );
}

#[test]
fn negation_does_not_swap_the_unknown_arm() {
    check(
        IF_DIV,
        Projection("IF(NOT flag, val, DIV(1, den))", |row| {
            if row.flag == Some(false) {
                Ok(row.val)
            } else {
                row.div(1)
            }
        }),
        Differences {
            values: 9,
            new_errors: 4,
            shared_errors: 4,
        },
    );
    check(
        Projection("IF(flag, val, den)", |row| {
            if row.flag == Some(true) {
                Ok(row.val)
            } else {
                Ok(row.den)
            }
        }),
        Projection(
            "CASE WHEN flag THEN val WHEN NOT flag THEN den END",
            |row| {
                Ok(match row.flag {
                    Some(true) => row.val,
                    Some(false) => row.den,
                    None => None,
                })
            },
        ),
        Differences {
            values: 12,
            ..Default::default()
        },
    );
}
