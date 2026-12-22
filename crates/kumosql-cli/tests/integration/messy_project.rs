//! One messy synthetic project through every cleanup, proof and reuse command, on the binary.
//!
//! `fixtures/messy_project/project` holds, all at once: an incremental table that reads itself and
//! is on a dependency cycle, `ROW_NUMBER()` windows that can tie, an upstream `CURRENT_DATE()`, a
//! `USING` join, pass-through CTEs, a CTE column nobody reads, two near duplicates that differ in
//! `DISTINCT`, a dimension with a `GROUP BY` side CTE, an expression written out three times, and
//! two pairs of models that repeat a CTE of which only one can be shared safely. `edited` is the
//! same project after a by-hand cleanup of three models.
//!
//! Every command must prove its change or show it as unproven with a check query. The last tests
//! make unsafe edits, which no flag may turn into a proof.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
const ADMIT_ALL: [&str; 2] = ["--admit", "universal,data,execution"];

/// Every output but the cyclic pair, so the cycle is unrelated to all of them.
const KEEP: [&str; 13] = [
    "latest_orders",
    "recent_store_sales",
    "orders_by_store",
    "order_report",
    "customer_visits",
    "customer_stores",
    "dim_customers",
    "north_mailing",
    "south_mailing",
    "paid_order_stores",
    "large_paid_orders",
    "first_open_orders",
    "store_first_orders",
];

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/messy_project")
        .join(rel)
}

fn path(rel: &str) -> String {
    fixture(rel).to_str().unwrap().to_string()
}

/// The JSON document of a run that must exit 0 and match its published schema.
fn run(args: &[&str]) -> Value {
    let out = Process::new(BIN)
        .arg("--no-config")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("kumosql runs");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{args:?}: {err}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let schema = Process::new(BIN)
        .args(["--no-config", "schema", args[0]])
        .output()
        .unwrap();
    let schema: Value = serde_json::from_slice(&schema.stdout).unwrap();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(&doc)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}\n{doc:#}");
    doc
}

fn with_keep<'a>(args: &[&'a str], extra: &[&'a str]) -> Vec<&'a str> {
    let mut out = args.to_vec();
    for name in KEEP {
        out.extend(["--keep", name]);
    }
    out.extend_from_slice(extra);
    out
}

fn list<'a>(doc: &'a Value, key: &str) -> &'a [Value] {
    doc[key].as_array().map_or(&[], Vec::as_slice)
}

/// The query of a model, as a person would paste it.
fn query_of(model: &str) -> String {
    let text = fs::read_to_string(fixture(&format!("project/definitions/{model}.sqlx"))).unwrap();
    let (_, sql) = text.split_once('\n').unwrap();
    let mut sql = sql.to_string();
    for table in ["orders", "customers", "stores"] {
        sql = sql.replace(
            &format!("${{ref(\"{table}\")}}"),
            &format!("`demo.raw.{table}`"),
        );
    }
    assert!(!sql.contains("${"), "{sql}");
    sql
}

fn verify(head: &str, extra: &[&str]) -> Value {
    let base = path("project");
    let schema = path("schema.json");
    let args = ["verify", "--base", &base, "--head", head, "--schema", &schema];
    run(&with_keep(&args, extra))
}

fn output<'a>(doc: &'a Value, model: &str) -> &'a Value {
    let key = format!("demo.shop.{model}");
    list(doc, "outputs")
        .iter()
        .find(|o| o["model"] == key.as_str())
        .unwrap_or_else(|| panic!("no output {key}: {doc:#}"))
}

fn holds(output: &Value) -> bool {
    matches!(
        output["label"].as_str(),
        Some("unchanged" | "proven" | "proven_with_assumptions")
    )
}

fn states(doc: &Value, premise: &str) -> bool {
    list(doc, "assumptions")
        .iter()
        .any(|a| a.as_str().is_some_and(|a| a.contains(premise)))
}

#[test]
fn verify_proves_the_cleanup_despite_the_cycle_and_the_tie() {
    let doc = verify(&path("edited"), &ADMIT_ALL);
    assert_eq!(doc["verified"], true, "{doc:#}");
    for name in KEEP {
        assert!(holds(output(&doc, name)), "{name}: {doc:#}");
    }
    let cycles = list(&doc, "skipped_cycles");
    assert_eq!(cycles.len(), 1, "{doc:#}");
    assert_eq!(cycles[0]["status"], "unchanged", "{doc:#}");
    assert_eq!(
        cycles[0]["models"],
        serde_json::json!(["demo.shop.event_log", "demo.shop.event_watermark"])
    );
    let latest = output(&doc, "latest_orders");
    assert!(states(latest, "tie"), "{latest:#}");
}

#[test]
fn verify_takes_the_tie_premise_from_its_own_flag() {
    let doc = verify(
        &path("edited"),
        &["--admit", "universal", "--same-tie-breaking"],
    );
    let latest = output(&doc, "latest_orders");
    assert!(holds(latest) && states(latest, "tie"), "{latest:#}");
}

#[test]
fn verify_without_the_tie_premise_gives_the_tie_check() {
    let doc = verify(&path("edited"), &[]);
    assert!(holds(output(&doc, "order_report")), "{doc:#}");
    let latest = output(&doc, "latest_orders");
    assert_eq!(latest["label"], "unknown", "{latest:#}");
    let check = latest["tie_check_sql"].as_str().expect("a tie check");
    assert!(
        check.contains("customer_id") && check.contains("ordered_at"),
        "{check}"
    );
}
