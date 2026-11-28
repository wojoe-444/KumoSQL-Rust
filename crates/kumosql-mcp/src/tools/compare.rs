//! `compare_queries`: is my rewrite still the same query?
//!
//! The equivalence prover behind one call: first with nothing assumed (structural and algebraic
//! proof, SMT, and the bounded counterexample search), then, when that does not settle it, with the
//! columns, keys and NOT NULL columns the project declares. The answer is `equivalent` (with the
//! assumptions the proof rests on), `not_equivalent` (a small made-up database on which the two
//! queries return different rows) or `unknown` (with the reason; it is never read as "different"
//! or as "the same"). The check runs under a time cap; nothing touches a database or the network.

use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kumosql_prover::{
    prove_equivalent, EquivalenceResult, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};

use crate::answer::{clip, clip_strings, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{boolean, integer, string, Args, Tool};

pub const DEFAULT_SECONDS: i64 = 10;
pub const MAX_SECONDS: i64 = 60;
const MAX_SQL: usize = 50_000;
const SHOWN_ROWS: usize = 3;

pub fn tool() -> Tool {
    Tool {
        name: "compare_queries",
        title: "Compare two queries",
        description: "Is my rewrite still the same query? Runs the equivalence prover on two SELECT queries (written against the project's \
tables) and answers equivalent (proven, with its assumptions), not equivalent (with a small database on which they differ) or unknown \
(with the reason). Unknown is not a claim either way. Rows are compared as bags unless respect_row_order is set. Stops at time_limit seconds.",
        properties: vec![
            ("left", string("The original query (Dataform ${ref(\"table\")} is read as that table).")),
            ("right", string("The rewritten query.")),
            ("time_limit", integer(&format!("Seconds the check may take (default {DEFAULT_SECONDS}, from 1 to {MAX_SECONDS})."))),
            ("respect_row_order", boolean("Also require the same ORDER BY on both (default false: rows are compared as a bag).")),
            ("self_table", string("The project table ${self()} stands for in the queries (optional; without it ${self()} is not read).")),
        ],
        required: &["left", "right"],
        open_world: false,
        run,
    }
}

/// The columns, types, NOT NULL columns and unique keys the project declares or derives, for the prover.
pub fn prover_schema(p: &Project) -> Arc<ProverSchema> {
    p.memo("prover_schema", || {
        let mut schema = ProverSchema::new();
        let types = p.column_types();
        for key in p.tables() {
            let columns = p.columns_of(key);
            if columns.is_empty() {
                continue;
            }
            let typed: Vec<(String, String)> = columns
                .iter()
                .map(|c| {
                    (
                        c.clone(),
                        types
                            .type_of(key, c)
                            .map(|t| t.to_string())
                            .unwrap_or_default(),
                    )
                })
                .collect();
            // only the types the counterexample generator can fill: a TIMESTAMP column given as such would stop the search
            let mut table = TableSchema::new(columns.iter().map(String::as_str)).with_types(
                typed
                    .iter()
                    .filter(|(_, t)| kumosql_prover::ColType::from_bigquery(t).is_some())
                    .map(|(c, t)| (c.as_str(), t.as_str())),
            );
            let mut not_null: Vec<String> = Vec::new();
            if let Some(model) = p.pipeline.models.get(key) {
                not_null.extend(model.non_null.iter().cloned());
                for k in &model.unique_keys {
                    table = table.with_unique_key(k.iter().map(String::as_str));
                }
            }
            if let Some(rows) = p.snapshot_columns(key) {
                not_null.extend(
                    rows.iter()
                        .filter(|r| r.is_nullable == Some(false))
                        .map(|r| r.column.clone()),
                );
            }
            if let Some(grain) = p.grain_keys(key).filter(|g| !g.is_empty()) {
                table = table.with_unique_key(grain.iter().map(String::as_str));
            }
            if !not_null.is_empty() {
                table = table.with_not_null(not_null.iter().map(String::as_str));
            }
            schema.add_table(&p.physical_name(key), table);
        }
        schema
    })
}

/// `f()` on a worker thread, or `None` when it does not finish within `seconds`. A check that
/// runs past the cap is abandoned: its answer is never used.
pub fn run_capped<T: Send + 'static>(
    seconds: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, &'static str> {
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("kumosql-mcp-check".into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = sender.send(outcome);
        });
    if spawned.is_err() {
        return Err("crash");
    }
    match receiver.recv_timeout(Duration::from_secs(seconds)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err("crash"),
        Err(mpsc::RecvTimeoutError::Timeout) => Err("timeout"),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("crash"),
    }
}

/// The time limit argument, checked.
pub fn time_limit(args: &Args, default: i64) -> Result<u64, ToolError> {
    let seconds = args.int("time_limit").unwrap_or(default);
    if !(1..=MAX_SECONDS).contains(&seconds) {
        return Err(ToolError::new(format!(
            "time_limit must be from 1 to {MAX_SECONDS} seconds"
        ))
        .with_next(format!("Pass time_limit between 1 and {MAX_SECONDS}.")));
    }
    Ok(seconds as u64)
}

struct Outcome {
    result: EquivalenceResult,
    with_facts: bool,
}

fn value(v: &kumosql_prover::Value) -> J {
    clip_strings(&J::from(v.to_json()), 40)
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let (left, right) = (
        args.str("left").unwrap_or_default(),
        args.str("right").unwrap_or_default(),
    );
    for (name, sql) in [("left", left), ("right", right)] {
        if sql.len() > MAX_SQL {
            return Err(ToolError::new(format!(
                "{name} is too long (50,000 characters at most)"
            )));
        }
    }
    let self_table = args.str("self_table");
    let (left, left_refs) = crate::sqltext::expand_refs(p, left, self_table)?;
    let (right, right_refs) = crate::sqltext::expand_refs(p, right, self_table)?;
    let mut refs: Vec<String> = Vec::new();
    for r in left_refs.into_iter().chain(right_refs) {
        if !refs.contains(&r) {
            refs.push(r);
        }
    }
    let seconds = time_limit(args, DEFAULT_SECONDS)?;
    let ordered = args.flag("respect_row_order");
    let schema = prover_schema(p);

    let began = Instant::now();
    let outcome = run_capped(seconds, move || {
        let plain = ProveOptions {
            ignore_row_order: !ordered,
            ..ProveOptions::default()
        };
        let first = prove_equivalent(&left, &right, &plain);
        if first.status == EquivalenceStatus::Proven || schema.is_empty() {
            return Outcome {
                result: first,
                with_facts: false,
            };
        }
        let with = ProveOptions {
            ignore_row_order: !ordered,
            schema: Some((*schema).clone()),
            ..ProveOptions::default()
        };
        let second = prove_equivalent(&left, &right, &with);
        if second.status == EquivalenceStatus::Unknown && first.status == EquivalenceStatus::Unknown
        {
            return Outcome {
                result: first,
                with_facts: false,
            };
        }
        Outcome {
            result: second,
            with_facts: true,
        }
    });
    let took = began.elapsed().as_secs_f64();

    let mut answer = Answer::new("");
    answer.field(
        "compared_as",
        if ordered {
            "ordered rows (ORDER BY must match)"
        } else {
            "bags of rows (row order ignored)"
        },
    );
    if !refs.is_empty() {
        answer.field("refs_read_as", refs);
    }
    answer.count("seconds", (took * 10.0).round() / 10.0);
    answer.count("time_limit", seconds);
    let outcome = match outcome {
        Ok(o) => o,
        Err(failure) => {
            answer.summary = if failure == "timeout" {
                format!("Unknown: the check did not finish in {seconds} s.")
            } else {
                "Unknown: the check failed (the prover stopped with an error).".into()
            };
            answer.field("verdict", "unknown");
            answer.unknown(
                "whether the queries are equivalent",
                if failure == "timeout" {
                    "no result within the time cap"
                } else {
                    "the prover stopped with an error"
                },
            );
            answer.next(format!(
                "Pass a larger time_limit (at most {MAX_SECONDS}) or compare smaller pieces; unknown does not mean different."
            ));
            return Ok(answer);
        }
    };
    let result = &outcome.result;
    let mut assumptions: Vec<String> = Vec::new();
    for a in &result.assumptions {
        let a = clip(a, 140);
        if !assumptions.contains(&a) {
            assumptions.push(a);
        }
    }
    assumptions.truncate(6);
    match result.status {
        EquivalenceStatus::Proven => {
            answer.field("verdict", "equivalent");
            let basis = if outcome.with_facts {
                ", given the project's declared columns, keys and NOT NULL columns"
            } else {
                ""
            };
            answer.summary = format!("Equivalent (proven{basis}).");
            answer.field(
                "proof",
                if outcome.with_facts {
                    "given declared project facts"
                } else {
                    "unconditional"
                },
            );
            answer.field(
                "how",
                clip(
                    result.proof_method.as_deref().unwrap_or(&result.reason),
                    160,
                ),
            );
            answer.list("assumptions", Listing::new(assumptions));
            answer.next("Equivalence covers the rows only: confirm column types and names with check_query dry_run=true project=... before replacing the original.");
        }
        EquivalenceStatus::NotEquivalent => {
            answer.field("verdict", "not_equivalent");
            answer.list("assumptions", Listing::new(assumptions));
            match &result.counterexample {
                Some(example) => {
                    answer.summary = format!(
                        "Not equivalent: on a small database the left query returns {} row(s) and the right {}.",
                        example.left_rows.len(),
                        example.right_rows.len()
                    );
                    let mut tables = J::map();
                    let mut table_rows = J::map();
                    for (name, rows) in example.tables.iter().take(4) {
                        let shown: Vec<J> = rows
                            .iter()
                            .take(SHOWN_ROWS)
                            .map(|row| {
                                let mut out = J::map();
                                for (c, v) in row {
                                    out.insert(c, value(v));
                                }
                                out
                            })
                            .collect();
                        tables.insert(name, shown);
                    }
                    for (name, rows) in &example.tables {
                        table_rows.insert(name, rows.len());
                    }
                    let rows = |rows: &[Vec<kumosql_prover::Value>]| -> Vec<J> {
                        rows.iter()
                            .take(SHOWN_ROWS)
                            .map(|r| J::List(r.iter().map(value).collect()))
                            .collect()
                    };
                    answer.field(
                        "counterexample",
                        crate::obj! {
                            "tables" => tables,
                            "table_rows" => table_rows,
                            "left_returns" => rows(&example.left_rows),
                            "right_returns" => rows(&example.right_rows),
                        },
                    );
                    answer.field(
                        "note",
                        "the rows are made up by the prover, not data from your tables",
                    );
                    answer.next("The rows above are made-up values showing one difference; fix the rewrite where that case differs, then ask again.");
                }
                None => {
                    answer.summary = format!(
                        "Not equivalent: {}.",
                        clip(&result.reason, 200).trim_end_matches('.')
                    );
                    answer.next("Fix the difference the reason names, then ask again.");
                }
            }
        }
        EquivalenceStatus::Unknown => {
            answer.field("verdict", "unknown");
            answer.summary = "Unknown: the prover could neither prove the queries equivalent nor find a difference.".into();
            answer.unknown(
                "whether the queries are equivalent",
                clip(&result.reason, 220),
            );
            if result.reason.to_lowercase().contains("parse") {
                answer.next("Fix the SQL so that it parses (one SELECT statement, written against the project's tables), then ask again.");
            } else {
                answer.next("This does not mean they differ. Simplify the rewrite in smaller steps, or compare the two result sets on real data.");
            }
        }
    }
    Ok(answer)
}
