//! An option that would change nothing is refused, and a report says which input it could not use.

use kumosql_cli::Command;
use serde_json::{json, Value};

use crate::job_procedures::Folder;

const USAGE: &str = "consumer,consumer_type,table,columns\nboard,dashboard,shop.daily,day\nold,dashboard,shop.gone,day\n";

/// `rpt` reads `daily`, which reads `raw.orders`; `all_orders` is a star over unknown columns.
fn project(name: &str) -> Folder {
    let folder = Folder::new(name);
    for (file, sql) in [
        (
            "daily",
            "select day, sum(amount) as total from ${ref(\"raw\", \"orders\")} group by day",
        ),
        ("rpt", "select day, total from ${ref(\"daily\")}"),
        ("all_orders", "select * from ${ref(\"raw\", \"orders\")}"),
    ] {
        let kind = "config { type: \"table\" }";
        folder.write(
            &format!("definitions/{file}.sqlx"),
            &format!("{kind}\n{sql}\n"),
        );
    }
    let job = |id: &str, dry_run: bool| {
        json!({"job_id": id, "creation_time": "2026-12-05T08:00:00Z", "state": "DONE",
            "statement_type": "CREATE_TABLE_AS_SELECT", "dry_run": dry_run,
            "query": "create table acme.shop.copy as select day from acme.shop.daily"})
    };
    let jobs = json!([job("a", false), job("b", true)]);
    folder.write("jobs.json", &jobs.to_string());
    folder.write("usage.csv", USAGE);
    folder.write("sizes.json", "{\"shop.daily\": 100}");
    folder
}

#[test]
fn an_option_without_effect_is_refused() {
    let folder = project("options-refused");
    folder.write(
        "plan.json",
        r#"{"schema": "kumosql/plan/v1", "keep": ["rpt"], "steps": [{"op": "reduce"}]}"#,
    );
    for (args, named) in [
        ("impact . --table daily --summary", "--summary"),
        ("untangle . --today 2026-12-01", "--suppressions"),
        ("untangle . --max-chars 5000", "--format markdown"),
        ("untangle . --tolerance 1", "--fail-on-regression"),
        (
            "metrics consistency . --json-link https://ci.example/r",
            "--format markdown",
        ),
        ("advisor . --changed-fraction 0.1", "--sizes"),
        ("advisor . --sizes sizes.json --budget-bytes 5", "--jobs"),
        ("shared-models . --name core", "--group-id"),
        ("shared-models . --group-id nothere", "groups"),
        (
            "reconcile-sql --left a --right b --key day --sample-limit 3",
            // the command takes inline SQL, so the parser's message is not passed on
            "invalid query arguments",
        ),
        (
            "reconcile-sql --left a --right b --key day --old-model rpt",
            "--known-differences",
        ),
        ("rename-asset daily per_day --limit 3", "--format text"),
        ("table-profile . --role nothere=fact", "--role"),
        (
            "metric-definition . --assume-grain nothere=day",
            "--assume-grain",
        ),
        (
            "warehouse-lineage --project . --target shop.nothere",
            "--target",
        ),
        (
            "warehouse-lineage --jobs jobs.json --window-start soon",
            "--window-start",
        ),
        ("reduce . --keep nothere", "nothere"),
        (
            "verify --base . --head . --keep rpt --max-seconds 0",
            "--max-seconds",
        ),
        (
            "apply-plan . --plan plan.json --max-sql-bytes 0",
            "--max-sql-bytes",
        ),
    ] {
        let words: Vec<&str> = args.split(' ').collect();
        let text = folder.refused(&words);
        assert!(text.contains(named), "{args}: {text}");
    }
    // A pattern may match nothing, and the options work once they have something to act on.
    for args in [
        "warehouse-lineage --project . --target other.*",
        "advisor . --sizes sizes.json --budget-bytes 5 --jobs jobs.json",
        "impact . --table daily --column total --summary",
    ] {
        folder.output(&args.split(' ').collect::<Vec<_>>());
    }
}

#[test]
fn a_report_says_what_it_could_not_use() {
    let folder = project("options-unused-input");
    let gap = json!([{"asset": "acme.shop.all_orders", "code": "unexpanded_star", "blocking": true,
        "effect": ["graph", "lineage", "impact", "dead_columns"]}]);
    let lineage = folder.report(
        Command::Lineage,
        &["--project", "."],
        &["--jobs", "jobs.json"],
    );
    assert_eq!(lineage["gap_details"], gap, "{lineage:#}");
    assert_eq!(lineage["jobs_read"]["rows"], 2);
    assert_eq!(lineage["jobs_read"]["dry_runs"], 1);
    let coverage = folder.report(Command::Coverage, &["."], &[]);
    assert_eq!(coverage["gap_details"], gap, "{coverage:#}");

    let impact = folder.report(
        Command::Impact,
        &[".", "--table", "daily", "--column", "total"],
        &["--usage", "usage.csv", "--jobs", "jobs.json"],
    );
    let unmatched = &impact["unmatched_external_consumers"];
    assert_eq!(unmatched[0]["table"], "shop.gone", "{impact:#}");
    assert_eq!(unmatched.as_array().unwrap().len(), 1);
    assert_eq!(impact["jobs_read"]["dry_runs"], 1);

    folder.write(
        "attributes.json",
        r#"{"daily.total": {"description": "Sum"}, "nothere.x": {"description": "No"}}"#,
    );
    let docs = folder.report(
        Command::ColumnDocs,
        &["."],
        &["--column-attributes", "attributes.json"],
    );
    let entries = docs["unmatched_attributes"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{docs:#}");
    assert!(entries[0].as_str().unwrap().starts_with("nothere.x"));
}

#[test]
fn records_end_with_the_reasons_when_something_is_missing() {
    let folder = project("options-records");
    let records = |args: &[&str]| -> Vec<Value> {
        folder
            .text(args)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let schema: Value = serde_json::from_str(Command::Lineage.json_schema()).unwrap();
    let schema = jsonschema::validator_for(&schema).unwrap();
    let all = records(&["lineage", "--project", ".", "--format", "ndjson"]);
    assert!(all.iter().all(|r| schema.is_valid(r)), "{all:#?}");
    let (last, rest) = all.split_last().unwrap();
    assert_eq!(last["record"], "incomplete");
    assert_eq!(last["reasons"], json!(["unexpanded_star"]));
    assert!(!rest.is_empty() && rest.iter().all(|r| r["record"] == "edge"));
    let one = [
        "lineage",
        "--project",
        ".",
        "--model",
        "rpt",
        "--format",
        "ndjson",
    ];
    assert!(records(&one).iter().all(|r| r["record"] == "edge"));
}

#[test]
fn a_plan_takes_the_limits_and_the_proof_cache_of_reduce() {
    let folder = project("options-plan");
    let shared = ["--usage", "usage.csv", "--proof-cache", "proofs"];
    let limits = [
        "--work-budget",
        "100000",
        "--max-sql-bytes",
        "100000",
        "--include-generated",
        "--migrate-assertions",
    ];
    let more = [&shared[..], &limits[..]].concat();
    let planned = folder.report(Command::PlanRefactor, &[".", "--keep", "rpt"], &more);
    assert_eq!(planned["proof_outcome"], "unconditional", "{planned:#}");
    folder.write("plan.json", &planned["plan"].to_string());
    let applied = folder.report(Command::ApplyPlan, &[".", "--plan", "plan.json"], &more);
    assert_eq!(applied["files"], planned["files"], "{applied:#}");
    let verified = folder.report(
        Command::Verify,
        &["--base", ".", "--head", ".", "--keep", "rpt"],
        &[&shared[..], &["--max-seconds", "60"]].concat(),
    );
    for report in [&planned, &applied, &verified] {
        assert_eq!(
            report["usage_unmatched"],
            json!(["shop.gone"]),
            "{report:#}"
        );
        assert!(report["proof_cache"]["lookups"].is_u64());
        assert_eq!(report["verdict"], "proven");
    }

    // One byte is enough for no rewrite, from the flag and from the config key alike.
    let small = |more: &[&str]| {
        folder.report(Command::PlanRefactor, &[".", "--keep", "rpt"], more)["verdict"].clone()
    };
    assert_eq!(small(&["--max-sql-bytes", "1"]), "proven");
    folder.write("kumosql.yaml", "max_sql_bytes: 0\n");
    folder.refused(&["plan-refactor", ".", "--keep", "rpt"]);
}
