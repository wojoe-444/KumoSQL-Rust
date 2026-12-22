//! Moves are proved one model at a time and composed, instead of inlining everything upstream
//! into each kept output; the report says which way each kept output was proved; and a search
//! that stopped can resume with the result of one uninterrupted run.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use kumosql_pipeline::SourceSchema;
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_refactor::project_reduction::{
    reduce_queries, resume, ProjectReduction, ReduceOptions,
};
use kumosql_refactor::table_minimizer::{verify_tables, MinimizeOptions, ProtectedProof};
use serde_json::{json, Value};

fn source_schema() -> SourceSchema {
    let mut cols = IndexMap::new();
    for name in ["order_id", "customer_id", "amount"] {
        cols.insert(name.to_string(), "INT64".to_string());
    }
    cols.insert("status".to_string(), "STRING".to_string());
    BTreeMap::from([("raw_orders".to_string(), cols)])
}

fn options() -> ReduceOptions {
    ReduceOptions {
        max_seconds: 3600.0,
        admission: AdmissionPolicy {
            authorized_facts: false,
            accept_error_scope: true,
            authorized_column_types: false,
        },
        ..ReduceOptions::default()
    }
}

/// `steps` models in a chain over `raw_orders`. Every model carries a long literal of its own,
/// so the whole chain expanded into the last model is far over the size the prover accepts, while
/// any two neighbours are not.
fn chain(steps: usize) -> Vec<(String, String)> {
    let mut models = Vec::new();
    for step in 1..=steps {
        let upstream = if step == 1 {
            "raw_orders".to_string()
        } else {
            format!("step_{:02}", step - 1)
        };
        let filter = if step == 1 {
            " WHERE status = 'paid'"
        } else {
            ""
        };
        let pad = format!("{:x<12000}", format!("note{step}"));
        models.push((
            format!("step_{step:02}"),
            format!(
                "SELECT order_id, customer_id, amount, '{pad}' AS note_{step} FROM {upstream}{filter}"
            ),
        ));
    }
    models
}

fn reduce(models: Vec<(String, String)>, keep: &str, options: &ReduceOptions) -> ProjectReduction {
    reduce_queries(models, &[keep.to_string()], Some(source_schema()), options).unwrap()
}

#[test]
fn a_fold_deep_in_a_twenty_step_chain_proves_without_inlining_the_chain() {
    let reduction = reduce(chain(20), "step_20", &options());
    assert!(reduction.verified, "{:?}", reduction.notes);
    // models were folded somewhere in the chain
    assert!(
        reduction.moves.iter().any(|m| m.starts_with("fold step_")),
        "{:?} {:?}",
        reduction.moves,
        reduction.rejected_moves
    );
    // many folds were proved, far more than the three that fit in one prover query: only a
    // model that is itself too large to be written is refused for its size
    assert!(reduction.moves.len() >= 8, "{:?}", reduction.moves);
    assert!(reduction.moves.iter().any(|m| m.starts_with("fold step_0")));
    for refused in &reduction.rejected_moves {
        let why = refused["why"].as_str().unwrap_or("");
        assert!(
            !why.contains("grew too large")
                || refused["move"].as_str().unwrap().contains("into step_20"),
            "{refused}"
        );
    }
    let proof = &reduction.proofs["step_20"];
    assert_eq!(proof["status"], "proved");
    assert_eq!(proof["proof"], "composed", "{proof}");
    let chain = proof["chain"].as_array().unwrap();
    assert!(
        chain.iter().any(|link| link["link"] == "local_proof"),
        "{chain:?}"
    );
    // the report carries it for every kept output
    let checks = reduction.to_json()["checks"].clone();
    assert_eq!(checks[0]["proof"], "composed");
    assert_eq!(checks[0]["chain"], proof["chain"]);
}

fn verify(
    original: &[(&str, &str)],
    candidate: &[(&str, &str)],
    protected: &str,
    sources: Value,
    policy: AdmissionPolicy,
) -> ProtectedProof {
    let own = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, s)| (n.to_string(), s.to_string()))
            .collect()
    };
    let options = MinimizeOptions {
        sources: sources.as_object().cloned().unwrap_or_default(),
        admission: policy,
        ..MinimizeOptions::default()
    };
    verify_tables(
        &own(original),
        &own(candidate),
        &[protected.to_string()],
        &options,
    )
    .unwrap()
    .remove(protected)
    .unwrap()
}

fn sources() -> Value {
    json!({"src": ["x", "y"]})
}

const STRICT: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: false,
    accept_error_scope: false,
    authorized_column_types: false,
};

fn pipeline() -> [(&'static str, &'static str); 3] {
    [
        ("a", "SELECT x, y FROM src"),
        ("b", "SELECT x, y FROM a WHERE x > 1"),
        ("c", "SELECT x, y FROM b"),
    ]
}

#[test]
fn a_correct_fold_is_composed_from_a_local_proof_of_the_reader() {
    // b reads src instead of a now: its inputs changed, so b is proved against b-with-a-inlined
    let proof = verify(
        &pipeline(),
        &[
            ("b", "SELECT x, y FROM src WHERE x > 1"),
            ("c", "SELECT x, y FROM b"),
        ],
        "c",
        sources(),
        STRICT,
    );
    assert_eq!(proof.status, "proved", "{}", proof.reason);
    assert_eq!(proof.provenance.method, "composed");
    let links: Vec<(&str, &str)> = proof
        .provenance
        .chain
        .iter()
        .map(|l| (l["model"].as_str().unwrap(), l["link"].as_str().unwrap()))
        .collect();
    assert_eq!(
        links,
        [
            ("b", "local_proof"),
            ("c", "unchanged_query_over_equal_inputs")
        ]
    );
}

#[test]
fn a_fold_that_changes_the_readers_inputs_is_not_accepted_without_its_own_proof() {
    // the reader now reads another table and drops its filter: the unchanged query above it
    // must not be taken as equal just because its own text did not change
    for wrong in [
        "SELECT x, y FROM src",
        "SELECT x, y FROM src WHERE x > 2",
        "SELECT x, y FROM other WHERE x > 1",
    ] {
        let proof = verify(
            &pipeline(),
            &[("b", wrong), ("c", "SELECT x, y FROM b")],
            "c",
            json!({"src": ["x", "y"], "other": ["x", "y"]}),
            STRICT,
        );
        assert_ne!(proof.status, "proved", "{wrong}");
        assert_eq!(proof.provenance.method, "", "{wrong}");
    }
}

#[test]
fn an_edit_that_changes_output_columns_does_not_compose() {
    let original = [("a", "SELECT x, y FROM src"), ("c", "SELECT x, y FROM a")];
    // a reader that names its columns gives the same rows over a reordered input, but only the
    // inlining proof can say so: a model whose columns moved is never taken as equal
    let by_name = verify(
        &original,
        &[("a", "SELECT y, x FROM src"), ("c", "SELECT x, y FROM a")],
        "c",
        sources(),
        STRICT,
    );
    assert_eq!(by_name.status, "proved", "{}", by_name.reason);
    assert_eq!(by_name.provenance.method, "direct");
    // a reader that takes every column of its input changes its own output
    let star = [("a", "SELECT x, y FROM src"), ("c", "SELECT * FROM a")];
    let by_star = verify(
        &star,
        &[("a", "SELECT y, x FROM src"), ("c", "SELECT * FROM a")],
        "c",
        sources(),
        STRICT,
    );
    assert_ne!(by_star.status, "proved", "{}", by_star.reason);
}

#[test]
fn nondeterministic_models_never_join_a_composition() {
    let original = [
        ("u", "SELECT x FROM src"),
        ("n", "SELECT x, RAND() AS r FROM u"),
        ("c", "SELECT x, r FROM n"),
    ];
    let proof = verify(
        &original,
        &[
            ("u", "SELECT x FROM src WHERE TRUE"),
            ("n", "SELECT x, RAND() AS r FROM u"),
            ("c", "SELECT x, r FROM n"),
        ],
        "c",
        sources(),
        STRICT,
    );
    assert_ne!(proof.provenance.method, "composed", "{}", proof.reason);
}

#[test]
fn a_local_proof_that_rests_on_a_declared_key_is_not_admitted_unless_facts_are() {
    let original = [
        ("m", "SELECT DISTINCT id FROM src"),
        ("c", "SELECT id FROM m"),
    ];
    let candidate = [("m", "SELECT id FROM src"), ("c", "SELECT id FROM m")];
    let keyed = json!({"src": {"columns": {"id": "INT64"}, "key": ["id"]}});
    let refused = verify(&original, &candidate, "c", keyed.clone(), STRICT);
    assert_ne!(refused.status, "proved", "{}", refused.reason);
    let admitted = verify(
        &original,
        &candidate,
        "c",
        keyed,
        AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: false,
            authorized_column_types: false,
        },
    );
    assert_eq!(admitted.status, "proved", "{}", admitted.reason);
    assert_eq!(admitted.provenance.method, "composed");
    // the fact the local proof used is reported with the composed proof
    assert!(!admitted.assumptions.is_empty(), "{admitted:?}");
}

// ---------------------------------------------------------------------------------- resuming

fn small_project() -> Vec<(String, String)> {
    [
        (
            "paid",
            "SELECT order_id, customer_id, amount FROM raw_orders WHERE status = 'paid'",
        ),
        (
            "doubled",
            "SELECT order_id, customer_id, amount * 2 AS doubled FROM paid",
        ),
        (
            "big",
            "SELECT order_id, doubled FROM doubled WHERE doubled > 10 AND TRUE",
        ),
        (
            "report",
            "SELECT customer_id, COUNT(*) AS orders FROM (SELECT DISTINCT order_id, customer_id FROM big_orders) GROUP BY customer_id",
        ),
        (
            "big_orders",
            "SELECT order_id, customer_id FROM paid WHERE amount > 5",
        ),
        ("unused", "SELECT order_id FROM raw_orders"),
    ]
    .iter()
    .map(|(n, s)| (n.to_string(), s.to_string()))
    .collect()
}

fn run_small(options: &ReduceOptions) -> ProjectReduction {
    reduce_queries(
        small_project(),
        &["report".to_string(), "big".to_string()],
        Some(source_schema()),
        options,
    )
    .unwrap()
}

/// The report as the CLI prints it, minus what depends on the machine or on the state file.
fn comparable(reduction: &ProjectReduction) -> String {
    let mut json = reduction.to_json();
    let map = json.as_object_mut().unwrap();
    for key in [
        "seconds",
        "resume",
        "attempt_budget",
        "work_units",
        "work_budget",
    ] {
        map.remove(key);
    }
    serde_json::to_string(&json).unwrap()
}

fn state_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kumosql_resume_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("state.json")
}

#[test]
fn interrupting_and_resuming_equals_one_run_with_the_same_total_budget() {
    let unlimited = run_small(&ReduceOptions {
        max_attempts: Some(u64::MAX / 2),
        ..options()
    });
    assert!(unlimited.verified, "{:?}", unlimited.notes);
    assert!(
        unlimited.tried >= 4,
        "the fixture needs a search of some length: {}",
        unlimited.tried
    );
    let mut cut_somewhere = false;
    for total in 1..=unlimited.tried as u64 {
        let whole = run_small(&ReduceOptions {
            max_attempts: Some(total),
            ..options()
        });
        assert!(whole.verified, "{:?}", whole.notes);
        assert!(whole.tried as u64 <= total);
        cut_somewhere |= whole.stopped == "attempt limit";
        // every split of the total budget: stop after `first` checks, then continue to `total`
        for first in 0..total {
            let path = state_path(&format!("{total}_{first}"));
            let interrupted = run_small(&ReduceOptions {
                max_attempts: Some(first),
                resume: Some(path.clone()),
                ..options()
            });
            assert!(interrupted.verified, "{:?}", interrupted.notes);
            let resumed = run_small(&ReduceOptions {
                max_attempts: Some(total),
                resume: Some(path.clone()),
                ..options()
            });
            assert_eq!(
                comparable(&whole),
                comparable(&resumed),
                "{first} then {total}"
            );
            assert_eq!(whole.patch(), resumed.patch());
            assert_eq!(whole.stopped, resumed.stopped);
            assert_eq!(resumed.to_json()["resume"]["resumed"], true);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }
    assert!(cut_somewhere, "no budget stopped the search");
}

#[test]
fn a_state_file_is_deterministic_and_refused_for_other_inputs() {
    let first = state_path("deterministic_a");
    let second = state_path("deterministic_b");
    for path in [&first, &second] {
        run_small(&ReduceOptions {
            max_attempts: Some(2),
            resume: Some(path.clone()),
            ..options()
        });
    }
    let text = std::fs::read_to_string(&first).unwrap();
    assert_eq!(text, std::fs::read_to_string(&second).unwrap());
    assert!(text.contains(resume::STATE_SCHEMA));
    assert!(!text.contains(":\\") && !text.contains("seconds"), "{text}");
    // another project does not continue this state
    let mut other = small_project();
    other[0].1 =
        "SELECT order_id, customer_id, amount FROM raw_orders WHERE status = 'late'".into();
    let refused = reduce_queries(
        other,
        &["report".to_string(), "big".to_string()],
        Some(source_schema()),
        &ReduceOptions {
            resume: Some(first.clone()),
            ..options()
        },
    )
    .unwrap();
    assert!(
        refused.notes.iter().any(|n| n.contains("other tables")),
        "{:?}",
        refused.notes
    );
    assert!(refused.moves.is_empty());
    // a file that is not a state file is an error, not a fresh start
    std::fs::write(&second, "{\"hello\": 1}").unwrap();
    assert!(reduce_queries(
        small_project(),
        &["report".to_string()],
        Some(source_schema()),
        &ReduceOptions {
            resume: Some(second.clone()),
            ..options()
        },
    )
    .is_err());
    // a finished search is complete, and resuming it changes nothing
    let done = state_path("done");
    let whole = run_small(&ReduceOptions {
        resume: Some(done.clone()),
        ..options()
    });
    assert_eq!(whole.to_json()["resume"]["complete"], true);
    let again = run_small(&ReduceOptions {
        resume: Some(done.clone()),
        ..options()
    });
    assert_eq!(comparable(&whole), comparable(&again));
    for path in [first, second, done] {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

#[test]
fn nothing_is_written_without_a_state_file_option() {
    let path = state_path("none");
    run_small(&options());
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
