//! The native evaluator against each pinned DuckDB command-line program, through the shipped
//! path: read-only check, strict `kumosql_duckdb` translation, then the contained read-only
//! backend. Skipped, with a message, when no CLI is found (see `duckdb_clis`).

use std::collections::BTreeMap;

use engine_trial::{
    classify, corpus, duckdb_build, duckdb_clis, duckdb_setup, duckdb_version, median,
    native_database, record, run_native, timed, Class, DuckEngine, Outcome,
};
use serde_json::json;

fn repeat() -> usize {
    std::env::var("ENGINE_TRIAL_REPEAT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1)
}

#[test]
fn duckdb_against_the_native_evaluator() {
    let clis = duckdb_clis();
    if clis.is_empty() {
        println!("SKIPPED: no DuckDB CLI found; set ENGINE_TRIAL_DUCKDB to one or more paths");
        return;
    }
    let corpus = corpus();
    let db = native_database(&corpus);
    let natives: Vec<_> = corpus
        .cases
        .iter()
        .map(|c| run_native(&c.googlesql, &db))
        .collect();
    let mut failures = Vec::new();
    for cli in clis {
        let version = duckdb_version(&cli);
        let key = format!("duckdb-{version}");
        let folder = tempfile::tempdir().expect("a scratch folder");
        let (database, setup_ms) =
            timed(|| duckdb_build(&cli, folder.path(), "corpus", &duckdb_setup(&corpus)));
        let (engine, open_ms) = timed(|| DuckEngine::open(&cli, &database, 60.0));
        let mut tally: BTreeMap<Class, usize> = BTreeMap::new();
        let mut cases = Vec::new();
        println!("\n## {key} ({})\n", cli.display());
        println!("| case | class | ms |");
        println!("| --- | --- | --- |");
        for (case, native) in corpus.cases.iter().zip(&natives) {
            let mut times = Vec::new();
            let mut outcome = None;
            for _ in 0..repeat() {
                let (o, ms) = timed(|| engine.run(&case.googlesql));
                times.push(ms);
                outcome = Some(o);
            }
            let outcome = outcome.expect("one run");
            let class = classify(native, &outcome);
            *tally.entry(class).or_default() += 1;
            if case.expected(&key) != class.as_str() {
                failures.push(format!(
                    "{} {key}: recorded {}, observed {} ({:?})",
                    case.id,
                    case.expected(&key),
                    class.as_str(),
                    outcome
                ));
            }
            if !matches!(class, Class::Agree | Class::BothError)
                && !case.why.contains_key("duckdb")
                && !case.why.contains_key(&key)
            {
                failures.push(format!(
                    "{} {key}: {} without a reason",
                    case.id,
                    class.as_str()
                ));
            }
            let ms = median(times);
            println!("| {} | {} | {ms:.1} |", case.id, class.as_str());
            let mut entry = json!({
                "case": case.id,
                "class": class.as_str(),
                "outcome": outcome.to_json(),
                "median_ms": (ms * 10.0).round() / 10.0,
            });
            if let Outcome::Unsupported(m) | Outcome::Error(m) = &outcome {
                entry["message"] = json!(m);
            }
            if case.plan {
                entry["plan"] = json!(engine.explain(&case.googlesql).unwrap_or_else(|e| e));
            }
            cases.push(entry);
        }
        println!();
        for (class, n) in &tally {
            println!("{key:<14} {:<18} {n}", class.as_str());
        }
        record(
            &format!("{key}.json"),
            &json!({
                "engine": "duckdb",
                "version": version,
                "path": "kumosql_duckdb::translate_sql, then DuckDb::run (read-only, external access off)",
                "setup_ms": (setup_ms * 10.0).round() / 10.0,
                "open_ms": (open_ms * 10.0).round() / 10.0,
                "repeat": repeat(),
                "tally": tally.iter().map(|(c, n)| (c.as_str(), *n)).collect::<BTreeMap<_, _>>(),
                "cases": cases,
            }),
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
