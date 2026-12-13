//! The engine family: SQLLogicTest queries run by the in-memory evaluator and compared with the
//! suite's own expected output (an independent oracle), then rewritten and run again.

use std::path::Path;

use kumosql_eval::EvalFailure;

use crate::checks::{
    first_line, parse_check, rewrite_executed_check, run_eval, variants, Provenance, Verdict,
};
use crate::report::{Evidence, Family, Outcome};
use crate::run::{Inputs, Sink};
use crate::slt::{self, Record, Setup};

/// Run the selected queries of one SQLLogicTest file.
pub fn run(source: &str, path: &Path, inputs: &Inputs, sink: &mut Sink) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let records = slt::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let stride = inputs.slt_stride.max(1);
    let mut setup = Setup::default();
    let mut setup_error: Option<String> = None;
    let mut query_index = 0usize;
    let mut selected = 0usize;
    for record in records {
        match record {
            Record::Halt => break,
            Record::HashThreshold(_) => {}
            Record::Statement {
                sql,
                expect_error,
                conditions,
                ..
            } => {
                if expect_error || !slt::applies_to_sqlite(&conditions) || setup_error.is_some() {
                    continue;
                }
                if let Err(e) = setup.apply(&sql) {
                    setup_error = Some(e);
                }
            }
            Record::Query {
                line,
                types,
                sort,
                sql,
                expected,
                conditions,
            } => {
                let index = query_index;
                query_index += 1;
                if index < inputs.slt_offset || !(index - inputs.slt_offset).is_multiple_of(stride)
                {
                    continue;
                }
                if inputs.slt_max_queries.is_some_and(|m| selected >= m) {
                    continue;
                }
                selected += 1;
                let id = format!("engine:{source}:{line}");
                let split = crate::split::assign(&id);
                if !sink.wants(Family::Engine, &id, split) {
                    continue;
                }
                let verdicts = if !slt::applies_to_sqlite(&conditions) {
                    vec![Verdict::new(
                        "expected",
                        Evidence::Executed,
                        Outcome::Excluded,
                        "the record's expectation is for another engine",
                    )]
                } else if let Some(e) = &setup_error {
                    vec![Verdict::new(
                        "expected",
                        Evidence::Executed,
                        Outcome::Excluded,
                        format!("setup not replayed: {e}"),
                    )]
                } else {
                    query_checks(&sql, &types, sort, &expected, &setup)
                };
                sink.emit(Family::Engine, &id, split, verdicts);
            }
        }
    }
    Ok(())
}

fn query_checks(
    sql: &str,
    types: &str,
    sort: slt::SortMode,
    expected: &slt::Expected,
    setup: &Setup,
) -> Vec<Verdict> {
    let parse = parse_check(sql, Provenance::Foreign);
    if parse.outcome != Outcome::Pass {
        return vec![parse];
    }
    let db = setup.database();
    let mut out = vec![parse];
    let control = match run_eval(sql, &db) {
        Err(p) => {
            out.push(Verdict::new(
                "expected",
                Evidence::Executed,
                Outcome::Crash,
                format!("evaluator panic: {}", first_line(&p)),
            ));
            return out;
        }
        Ok(Err(e)) => {
            out.push(refusal(&e));
            return out;
        }
        Ok(Ok(r)) => r,
    };
    out.push(match slt::printed(&control, types, sort) {
        Err(e) => Verdict::new(
            "expected",
            Evidence::Executed,
            Outcome::ForeignDialect,
            format!("result does not print as the record's types: {e}"),
        ),
        Ok(values) if slt::matches(&values, expected) => Verdict::new(
            "expected",
            Evidence::Executed,
            Outcome::Pass,
            format!("{} values", values.len()),
        ),
        Ok(values) => Verdict::new(
            "expected",
            Evidence::Executed,
            Outcome::Wrong,
            format!(
                "{} values printed, {} expected",
                values.len(),
                match expected {
                    slt::Expected::Values(v) => v.len(),
                    slt::Expected::Hash { count, .. } => *count,
                }
            ),
        ),
    });
    for (variant, text) in variants(sql) {
        if let Some(text) = text {
            out.push(rewrite_executed_check(variant, &text, &db, &control));
        }
    }
    out
}

/// The evaluator refused a SQLite query: GoogleSQL rejects it (foreign) or the evaluator lacks it.
fn refusal(e: &EvalFailure) -> Verdict {
    let outcome = if e.is_unsupported() {
        Outcome::Unsupported
    } else {
        Outcome::ForeignDialect
    };
    Verdict::new(
        "expected",
        Evidence::Executed,
        outcome,
        first_line(&e.to_string()),
    )
}
