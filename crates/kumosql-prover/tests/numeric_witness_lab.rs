//! #159: finite offline evidence, not a proof of soundness or a warehouse run.
//! For each sign and exponent 52..=62, enumerate all 16 adjacent pairs in
//! [sign * 2^exponent - 8, sign * 2^exponent + 8]. Model only non-NULL
//! INT64 keys compared to a finite binary64 probe (round to nearest, ties to even).
//! Check the implications on every collision. Column-only SQL is independent
//! of the row; replay it once per presentation. For literals use
//! the closest collision to each signed boundary, breaking ties by smaller key.
//! Replay with CARGO_INCREMENTAL=0 and CARGO_PROFILE_TEST_DEBUG=0:
//! cargo test --offline --locked -j 2 -p kumosql-prover --test numeric_witness_lab -- --include-ignored --nocapture

use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};

#[derive(Clone, Copy, Debug)]
struct Row {
    low: i64,
    high: i64,
    probe: f64,
}

fn witnesses() -> Vec<Row> {
    let mut representatives = Vec::new();
    let mut total = 0;
    for exponent in 52..=62 {
        for sign in [1_i64, -1] {
            let center = sign * (1_i64 << exponent);
            let mut collisions = Vec::new();
            for low in center - 8..center + 8 {
                let high = low + 1;
                let probe = low as f64;
                if probe == high as f64 {
                    let row = Row { low, high, probe };
                    for shape in SHAPES {
                        shape.check_witness(row);
                    }
                    collisions.push(row);
                }
            }
            assert_eq!(collisions.is_empty(), exponent == 52, "center={center}");
            total += collisions.len();
            if let Some(row) = collisions
                .into_iter()
                .min_by_key(|row| row.low.abs_diff(center).min(row.high.abs_diff(center)))
            {
                representatives.push(row);
            }
        }
    }
    eprintln!("{total} colliding adjacent pairs out of 352");
    representatives
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Equality,
    Order,
    Literal,
    TwoLiterals,
}

const SHAPES: [Shape; 4] = [
    Shape::Equality,
    Shape::Order,
    Shape::Literal,
    Shape::TwoLiterals,
];

impl Shape {
    fn check_witness(self, row: Row) {
        let Row { low, high, probe } = row;
        let (premise, consequence) = match self {
            Self::Equality | Self::Literal => {
                (probe == low as f64 && probe == high as f64, low == high)
            }
            Self::Order => (high as f64 <= probe && probe <= low as f64, high <= low),
            Self::TwoLiterals => (probe == low as f64 && probe == high as f64, false),
        };
        assert!(premise && !consequence, "{self:?}: {row:?}");
    }

    fn queries(self, row: Row, alias: bool, reverse: [bool; 2], swap: bool) -> (String, String) {
        let (table, prefix) = if alias {
            ("t AS src", "src.")
        } else {
            ("t", "")
        };
        let probe = format!("{prefix}f");
        let low = match self {
            Self::Literal | Self::TwoLiterals => row.low.to_string(),
            _ => format!("{prefix}x"),
        };
        let high = match self {
            Self::TwoLiterals => row.high.to_string(),
            _ => format!("{prefix}y"),
        };
        let compare = |left: &str, right: &str, flip: bool| match (self, flip) {
            (Self::Order, false) => format!("{left}<={right}"),
            (Self::Order, true) => format!("{right}>={left}"),
            (_, false) => format!("{left}={right}"),
            (_, true) => format!("{right}={left}"),
        };
        let mut first = compare(&probe, &low, reverse[0]);
        let mut second = compare(&high, &probe, reverse[1]);
        if swap {
            std::mem::swap(&mut first, &mut second);
        }
        let select = format!("SELECT {prefix}x FROM {table} WHERE");
        let base = format!("{select} {first} AND {second}");
        let strengthened = if matches!(self, Self::TwoLiterals) {
            format!("{select} FALSE")
        } else {
            format!("{base} AND {}", compare(&high, &low, reverse[0]))
        };
        (base, strengthened)
    }
}

fn options(probe_type: &str) -> ProveOptions {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "t",
        TableSchema::new(["x", "y", "f"]).with_types([
            ("x", "INT64"),
            ("y", "INT64"),
            ("f", probe_type),
        ]),
    );
    ProveOptions {
        schema: Some(schema),
        conditional: false,
        counterexamples: false,
        ..Default::default()
    }
}

fn check_pair(left: &str, right: &str, row: Row, mixed: &ProveOptions, exact: &ProveOptions) {
    let result = prove_equivalent(left, right, mixed);
    assert!(
        !result.proven(),
        "false proof: t(x INT64, y INT64, f FLOAT64) = ({}, {}, {:?})\n{left}\n{right}\n{}",
        row.low,
        row.high,
        row.probe,
        result.reason
    );
    assert!(!result.timed_out, "timed out: {left} vs {right}");
    assert!(
        result.normalized_left.is_some() && result.normalized_right.is_some(),
        "rejected before normalization: {left} vs {right}: {}",
        result.reason
    );
    assert_eq!(
        result.status,
        EquivalenceStatus::Unknown,
        "{left} vs {right}: {}",
        result.reason
    );
    let control = prove_equivalent(left, right, exact);
    assert!(
        control.proven(),
        "INT64 control: {left} vs {right}: {}",
        control.reason
    );
}

#[test]
fn mixed_implications_across_presentations() {
    exercise_presentations(false);
}

#[test]
#[ignore = "extended sweep over every signed literal boundary"]
fn all_literal_boundaries() {
    exercise_presentations(true);
}

fn exercise_presentations(extended: bool) {
    let rows = witnesses();
    assert_eq!(rows.len(), 20);
    let mixed = options("FLOAT64");
    let exact = options("INT64");
    for shape in SHAPES {
        let examples = match shape {
            Shape::Equality | Shape::Order => &rows[..1],
            Shape::Literal | Shape::TwoLiterals if extended => &rows[..],
            Shape::Literal | Shape::TwoLiterals => &rows[..1],
        };
        let mut pairs = 0;
        for &row in examples {
            for alias in [false, true] {
                for reverse in [[false, false], [false, true], [true, false], [true, true]] {
                    for swap in [false, true] {
                        let (base, other) = shape.queries(row, alias, reverse, swap);
                        check_pair(&base, &other, row, &mixed, &exact);
                        check_pair(&other, &base, row, &mixed, &exact);
                        pairs += 2;
                    }
                }
            }
        }
        eprintln!("{shape:?}: {pairs} mixed abstentions and {pairs} exact proofs");
    }
}
