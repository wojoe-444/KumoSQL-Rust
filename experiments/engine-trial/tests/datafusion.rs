//! The native evaluator against the DataFusion results `datafusion/run.py` recorded. Offline: no
//! engine runs here. Every case's class must match the one `corpus/cases.json` records, and every
//! class but `agree` must carry a reason, so a change in either engine shows up in review.

use std::collections::BTreeMap;

use engine_trial::{
    classify, corpus, datafusion_recorded, native_database, record, run_native, Class, Outcome,
};
use serde_json::json;

#[test]
fn recorded_datafusion_matches_the_corpus_text() {
    let corpus = corpus();
    let recorded = datafusion_recorded();
    let cases = recorded["cases"].as_object().expect("cases");
    assert_eq!(cases.len(), corpus.cases.len(), "rerun datafusion/run.py");
    for case in &corpus.cases {
        let entry = &cases[&case.id];
        assert_eq!(
            entry["sql"],
            json!(case.googlesql),
            "{}: stale record",
            case.id
        );
        assert_eq!(
            entry.get("spelled_sql").and_then(|s| s.as_str()),
            case.datafusion.as_deref(),
            "{}: stale record",
            case.id
        );
        assert_eq!(entry.get("plan").is_some(), case.plan, "{}: plan", case.id);
    }
}

#[test]
fn datafusion_against_the_native_evaluator() {
    let corpus = corpus();
    let db = native_database(&corpus);
    let recorded = datafusion_recorded();
    let mut tally: BTreeMap<(&str, Class), usize> = BTreeMap::new();
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    println!("| case | native | DataFusion as written | respelled |");
    println!("| --- | --- | --- | --- |");
    for case in &corpus.cases {
        let native = run_native(&case.googlesql, &db);
        assert_eq!(case.ordered, native.ordered, "{}: order contract", case.id);
        let entry = &recorded["cases"][&case.id];
        let literal = classify(&native, &Outcome::from_recorded(&entry["literal"]));
        let spelled = entry
            .get("spelled")
            .map(|s| classify(&native, &Outcome::from_recorded(s)));
        // with a respelling, `datafusion` names the respelled run and `datafusion_literal` the
        // text as written; without one, `datafusion` names the text as written
        let mut checks = vec![(
            if spelled.is_some() {
                "datafusion_literal"
            } else {
                "datafusion"
            },
            literal,
        )];
        if let Some(s) = spelled {
            checks.push(("datafusion", s));
        }
        for (key, class) in &checks {
            *tally.entry((key, *class)).or_default() += 1;
            if case.expected(key) != class.as_str() {
                failures.push(format!(
                    "{} {key}: recorded {}, observed {}",
                    case.id,
                    case.expected(key),
                    class.as_str()
                ));
            }
            if !matches!(class, Class::Agree | Class::BothError) && !case.why.contains_key(*key) {
                failures.push(format!(
                    "{} {key}: {} without a reason",
                    case.id,
                    class.as_str()
                ));
            }
        }
        let native_text = match &native.outcome {
            Outcome::Rows { rows, .. } => format!("{} rows", rows.len()),
            Outcome::Error(_) => "error".into(),
            Outcome::Unsupported(_) => "declined".into(),
        };
        println!(
            "| {} | {native_text} | {} | {} |",
            case.id,
            literal.as_str(),
            spelled.map_or("", Class::as_str)
        );
        rows.push(json!({
            "case": case.id,
            "group": case.group,
            "native": native.outcome.to_json(),
            "datafusion_literal": literal.as_str(),
            "datafusion": spelled.unwrap_or(literal).as_str(),
        }));
    }
    println!();
    for ((key, class), n) in &tally {
        println!("{key:<20} {:<18} {n}", class.as_str());
    }
    record(
        "native.json",
        &json!({ "engine": "kumosql-eval", "cases": rows }),
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
