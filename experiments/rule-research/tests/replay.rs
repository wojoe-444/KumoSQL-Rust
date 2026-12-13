//! Replays the SQL spelling of every pair through KumoSQL, on every database in its bound.
//!
//! * `kumosql-eval`, KumoSQL's BigQuery reference evaluator, must return what the model in
//!   `src/model.rs` returns. The two were written independently, so agreement checks the
//!   model and the SQL spelling, not BigQuery itself.
//! * The public prover is asked about each pair. It must never prove a pair that the bound
//!   refutes without errors. Its other verdicts are recorded in `PROVER` and printed, so a
//!   change shows up in review.

use std::collections::BTreeMap;

use kumosql_eval::{evaluate, Database, EvalFailure, EvalOptions, Table, Value};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};
use rule_research::model::{databases, Bag, Eval, Row};
use rule_research::rules::{pairs, Pair, Role};
use rule_research::{check, Report};

fn database(pair: &Pair, db: &[Bag]) -> Database {
    let domains = (pair.tables)();
    Database::with_tables(domains.iter().zip(db).map(|(d, rows)| {
        let columns: Vec<(&str, &str)> = d.columns.iter().map(|(c, _)| (*c, "INT64")).collect();
        let rows = rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.map_or(Value::Null, Value::Int64))
                    .collect()
            })
            .collect();
        (
            d.name,
            Table::with_types(&columns, rows).expect("INT64 table"),
        )
    }))
}

/// What `kumosql-eval` returned, in the model's terms.
#[derive(Debug)]
enum Got {
    Rows(Bag),
    Error,
    Declined,
}

fn run(sql: &str, db: &Database) -> Got {
    match evaluate(sql, db, &EvalOptions::default()) {
        Ok(result) => {
            let mut rows: Bag = result
                .rows
                .iter()
                .map(|r| {
                    r.iter()
                        .map(|v| match v {
                            Value::Null => None,
                            Value::Int64(i) => Some(*i),
                            other => panic!("{sql}: unexpected value {other:?}"),
                        })
                        .collect::<Row>()
                })
                .collect();
            rows.sort();
            Got::Rows(rows)
        }
        Err(EvalFailure::RuntimeError(_)) => Got::Error,
        Err(_) => Got::Declined,
    }
}

/// How one evaluation compares with the model.
enum Verdict {
    /// The evaluator returned what the model returns, or one of the bags it allows.
    Agrees,
    /// The model fails and the evaluator returns rows. The model evaluates every expression
    /// on every row or pair, while the evaluator skips work whose result cannot matter, such
    /// as an aggregate of a group that HAVING removes or a conjunct after a FALSE one.
    /// BigQuery documents neither order, so both readings are kept and counted.
    OrderDependentError,
    /// The evaluator declines the input.
    Declined,
    Disagrees,
}

fn compare(model: &Eval, got: &Got) -> Verdict {
    match (model, got) {
        (Eval::Rows(m), Got::Rows(g)) if m == g => Verdict::Agrees,
        (Eval::Outcomes(m), Got::Rows(g)) if m.contains(g) => Verdict::Agrees,
        (Eval::Error(_), Got::Error) => Verdict::Agrees,
        (Eval::Error(_), Got::Rows(_)) => Verdict::OrderDependentError,
        (_, Got::Declined) => Verdict::Declined,
        _ => Verdict::Disagrees,
    }
}

/// Evaluations where the model and `kumosql-eval` part, by pair: (order-dependent errors,
/// declined). Every other evaluation must agree.
const EXPECTED_PARTINGS: &[(&str, usize, usize)] = &[
    // HAVING k = 1 (or IS NULL) removes a group whose SUM overflows. The evaluator never
    // computes it, so the original returns rows, as the rewrite does.
    ("FA-1", 38, 0),
    ("FA-2", 38, 0),
    // The evaluator skips DIV(1, u.w) for pairs whose keys do not match.
    ("FJ-5", 144, 0),
    // The partial sums of {MAX, 1, -1} overflow although the total fits. The evaluator
    // declines rather than guess whether BigQuery fails.
    ("TP-4", 0, 1),
];

// Keep the exact error and its direction visible independently of the aggregate counts.
#[test]
fn moving_a_fallible_join_condition_can_introduce_division_by_zero() {
    let pair = pairs().into_iter().find(|p| p.id == "FJ-5").unwrap();
    let (original, moved) = pair.sql.unwrap();
    let rows = [vec![], vec![vec![None, Some(0)]]];
    let db = database(&pair, &rows);
    assert!(matches!(run(original, &db), Got::Rows(r) if r.is_empty()));
    let err = evaluate(moved, &db, &EvalOptions::default()).unwrap_err();
    assert!(
        matches!(&err, EvalFailure::RuntimeError(msg) if msg.contains("division by zero")),
        "{err:?}"
    );
    // No outer rows reach the original ON clause. A nonzero divisor removes the error.
    let control = database(&pair, &[vec![], vec![vec![None, Some(1)]]]);
    for sql in [original, moved] {
        assert!(matches!(run(sql, &control), Got::Rows(r) if r.is_empty()));
    }
}

#[test]
fn kumosql_eval_agrees_with_the_model_on_every_database() {
    let mut failures = Vec::new();
    for pair in pairs() {
        let Some((left_sql, right_sql)) = pair.sql else {
            println!("{:<6} model only: no INT64 spelling", pair.id);
            continue;
        };
        let (mut agreed, mut order, mut declined, mut skipped) = (0, 0, 0, 0);
        for db in databases(&(pair.tables)()) {
            if pair.premise.is_some_and(|p| !p(&db)) {
                continue;
            }
            let eval_db = database(&pair, &db);
            for (sql, model) in [(left_sql, (pair.left)(&db)), (right_sql, (pair.right)(&db))] {
                if let Eval::Unmodelled(_) = model {
                    skipped += 1;
                    continue;
                }
                let got = run(sql, &eval_db);
                match compare(&model, &got) {
                    Verdict::Agrees => agreed += 1,
                    Verdict::OrderDependentError => order += 1,
                    Verdict::Declined => declined += 1,
                    Verdict::Disagrees => failures.push(format!(
                        "{} on {db:?}\n  {sql}\n  model {model:?}\n  eval  {got:?}",
                        pair.id
                    )),
                }
            }
        }
        println!(
            "{:<6} {agreed} agree, {order} order-dependent errors, {declined} declined, {skipped} unmodelled",
            pair.id
        );
        let expected = EXPECTED_PARTINGS
            .iter()
            .find(|(id, ..)| *id == pair.id)
            .map_or((0, 0), |(_, o, d)| (*o, *d));
        if (order, declined) != expected {
            failures.push(format!(
                "{}: {order} order-dependent errors and {declined} declined, expected {expected:?}",
                pair.id
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn schema() -> ProverSchema {
    let mut s = ProverSchema::new();
    let int = |cols: &[&'static str]| cols.iter().map(|c| (*c, "INT64")).collect::<Vec<_>>();
    s.add_table(
        "t",
        TableSchema::new(["k", "v"]).with_types(int(&["k", "v"])),
    );
    s.add_table(
        "u",
        TableSchema::new(["k", "w"]).with_types(int(&["k", "w"])),
    );
    s.add_table(
        "r",
        TableSchema::new(["k", "g", "v"]).with_types(int(&["k", "g", "v"])),
    );
    s.add_table(
        "rk",
        TableSchema::new(["k", "g", "v"])
            .with_types(int(&["k", "g", "v"]))
            .with_not_null(["k", "g"])
            .with_unique_key(["k", "g"]),
    );
    s
}

/// The prover's verdicts at KumoSQL `1b2ac90`: `P` proven, `N` not equivalent (with a
/// checked counterexample), `U` unknown. Losing a `P` or `N` fails. Any other change is
/// printed for review.
const PROVER: &[(&str, char)] = &[
    ("FA-1", 'U'),
    ("FA-2", 'U'),
    ("FA-3", 'N'),
    ("FA-4", 'N'),
    ("FA-5", 'U'),
    ("AJR-1", 'U'),
    ("AJR-2", 'U'),
    ("AJR-3", 'U'),
    ("AJR-4", 'N'),
    ("AJR-5", 'N'),
    ("AJR-6", 'U'),
    ("FJ-1", 'P'),
    ("FJ-2", 'P'),
    ("FJ-3", 'N'),
    ("FJ-4", 'N'),
    ("FJ-5", 'P'),
    ("TP-1", 'U'),
    ("TP-2", 'N'),
    ("TP-3", 'U'),
    ("TP-4", 'U'),
    ("CA-1", 'U'),
    ("CA-2", 'U'),
    ("CA-3", 'U'),
    ("CA-4", 'U'),
    ("LO-1", 'U'),
    ("LO-2", 'U'),
];

fn letter(status: &EquivalenceStatus) -> char {
    match status {
        EquivalenceStatus::Proven => 'P',
        EquivalenceStatus::NotEquivalent => 'N',
        EquivalenceStatus::Unknown => 'U',
    }
}

#[test]
fn the_prover_never_proves_a_refuted_pair() {
    let recorded: BTreeMap<&str, char> = PROVER.iter().copied().collect();
    let options = ProveOptions::default().with_schema(schema());
    let mut wrong = Vec::new();
    let mut changed = Vec::new();
    for pair in pairs() {
        let Some((left, right)) = pair.sql else {
            continue;
        };
        let report: Report = check(&pair);
        let result = prove_equivalent(left, right, &options);
        let got = letter(&result.status);
        println!(
            "{:<6} {got} {:?}: {}{}",
            pair.id,
            pair.role,
            result.reason,
            if result.assumptions.is_empty() {
                String::new()
            } else {
                format!(" [assumes: {}]", result.assumptions.join("; "))
            }
        );
        if got == 'P' && !report.agrees_without_errors() {
            wrong.push(format!("{} is proven, but the bound refutes it", pair.id));
        }
        // A proof may set errors aside, but only by saying so.
        let sets_errors_aside = result
            .assumptions
            .iter()
            .any(|a| a.starts_with("runtime errors"));
        if got == 'P' && !report.agrees() && !sets_errors_aside {
            wrong.push(format!(
                "{} is proven without an error assumption, but errors tell the sides apart",
                pair.id
            ));
        }
        if got == 'N' && report.agrees() && matches!(pair.role, Role::Guarded | Role::Probe(_)) {
            wrong.push(format!(
                "{} is refuted, but the bound finds no difference",
                pair.id
            ));
        }
        match recorded.get(pair.id) {
            Some(&before) if before == got => {}
            Some(&'U') => changed.push(format!("{}: U -> {got}", pair.id)),
            Some(&before) => wrong.push(format!(
                "{}: lost the recorded {before}, now {got}",
                pair.id
            )),
            None => changed.push(format!("{}: unrecorded, now {got}", pair.id)),
        }
    }
    for c in &changed {
        println!("CHANGED {c}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
