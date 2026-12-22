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
/// Without the execution assumptions, so nothing may rest on how ties are broken.
const ADMIT_NO_TIES: [&str; 2] = ["--admit", "universal,data"];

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
    let args = [
        "verify", "--base", &base, "--head", head, "--schema", &schema,
    ];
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
    let checks = list(latest, "tie_check_sql");
    assert_eq!(checks.len(), 1, "{latest:#}");
    let check = checks[0].as_str().unwrap();
    for part in ["tied_groups", "customer_id", "ordered_at"] {
        assert!(check.contains(part), "{check}");
    }
}

fn consolidate(extra: &[&str]) -> Value {
    let project = path("project");
    let schema = path("schema.json");
    let mut args = vec![
        "consolidate",
        project.as_str(),
        "--table",
        "recent_orders",
        "--target",
        "recent_store_sales",
        "--schema",
        schema.as_str(),
    ];
    args.extend_from_slice(extra);
    run(&args)
}

#[test]
fn consolidate_folds_an_upstream_current_date_with_its_premise() {
    let doc = consolidate(&ADMIT_ALL);
    assert_eq!(doc["admission"]["permitted"], true, "{doc:#}");
    assert!(states(&doc, "CURRENT_DATE"), "{doc:#}");
    assert!(doc["sql"].as_str().unwrap().contains("CURRENT_DATE()"));
}

#[test]
fn consolidate_without_the_premise_names_the_call() {
    let doc = consolidate(&[]);
    assert_eq!(doc["admission"]["permitted"], false, "{doc:#}");
    let reason = doc["reason"].as_str().unwrap();
    assert!(
        reason.contains("CURRENT_DATE") && reason.contains("recent_orders"),
        "{reason}"
    );
    assert!(doc["sql"].as_str().unwrap().contains("CURRENT_DATE()"));
}

#[test]
fn rewrite_inlines_pass_through_ctes_over_a_using_join_when_types_are_known() {
    let sql = query_of("orders_by_store");
    let schema = path("schema.json");
    let doc = run(&["rewrite", "--schema", &schema, "--admit", "universal", &sql]);
    assert_eq!(doc["status"], "proven", "{doc:#}");
    assert!(!doc["sql"].as_str().unwrap().contains("WITH"), "{doc:#}");
    assert!(doc["unadmitted"].is_null(), "{doc:#}");
}

#[test]
fn rewrite_shows_the_sql_and_checks_of_what_it_does_not_admit() {
    let doc = run(&["rewrite", &query_of("orders_by_store")]);
    // the proven field keeps the CTEs: the inlining rests on the USING column types
    assert!(doc["sql"].as_str().unwrap().contains("WITH"), "{doc:#}");
    let shown = &doc["unadmitted"];
    assert!(!shown["sql"].as_str().unwrap().contains("WITH"), "{doc:#}");
    assert!(shown["check_sql"].is_string(), "{doc:#}");
    let using = list(shown, "missing_premises")
        .iter()
        .find(|p| p["code"] == "using_column_types")
        .unwrap_or_else(|| panic!("{doc:#}"));
    assert!(using["admit"].is_string(), "{doc:#}");
    assert!(
        using["premise"].as_str().unwrap().contains("store_id"),
        "{doc:#}"
    );
}

#[test]
fn rewrite_drops_the_cte_column_nobody_reads() {
    let doc = run(&["rewrite", &query_of("order_report")]);
    assert_eq!(doc["status"], "proven", "{doc:#}");
    let sql = doc["sql"].as_str().unwrap();
    assert!(!sql.contains("note"), "{sql}");
    assert!(sql.contains("customer_id"), "{sql}");
}

/// The entry that offers the tie-dependent pair is unproven and has a check per reader.
fn assert_tied_pair_is_only_offered(doc: &Value) {
    let changed = list(doc, "changed_files");
    for name in ["first_open_orders", "store_first_orders"] {
        let file = format!("definitions/{name}.sqlx");
        assert!(!changed.iter().any(|f| *f == file.as_str()), "{doc:#}");
    }
    for name in ["large_paid_orders", "paid_order_stores"] {
        let file = format!("definitions/{name}.sqlx");
        assert!(changed.iter().any(|f| *f == file.as_str()), "{doc:#}");
    }
}

#[test]
fn reduce_applies_what_proves_and_offers_the_rest_with_checks() {
    let project = path("project");
    let schema = path("schema.json");
    let args = ["reduce", &project, "--schema", &schema];
    let doc = run(&with_keep(&args, &ADMIT_NO_TIES));
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert_tied_pair_is_only_offered(&doc);
    // with the join key types declared the USING model is cleaned up too
    let changed = list(&doc, "changed_files");
    assert!(
        changed
            .iter()
            .any(|f| f == "definitions/orders_by_store.sqlx"),
        "{doc:#}"
    );

    // without them the same edit is offered, never applied
    let doc = run(&with_keep(&["reduce", &project], &["--admit", "universal"]));
    assert_eq!(doc["verified"], true, "{doc:#}");
    let changed = list(&doc, "changed_files");
    assert!(
        !changed
            .iter()
            .any(|f| f == "definitions/orders_by_store.sqlx"),
        "{doc:#}"
    );
    let offered = list(&doc, "unproven")
        .iter()
        .find(|u| {
            u["diff"]
                .as_str()
                .is_some_and(|d| d.contains("orders_by_store"))
        })
        .unwrap_or_else(|| panic!("no offer: {doc:#}"));
    assert!(!list(offered, "checks").is_empty(), "{offered:#}");
}

#[test]
fn plan_refactor_keeps_the_safe_half_of_a_stage() {
    let project = path("project");
    let schema = path("schema.json");
    let args = ["plan-refactor", &project, "--schema", &schema];
    let doc = run(&with_keep(&args, &ADMIT_NO_TIES));
    assert_eq!(doc["verified"], true, "{doc:#}");
    assert_tied_pair_is_only_offered(&doc);
    let unproven = list(&doc, "unproven");
    assert_eq!(unproven.len(), 1, "{doc:#}");
    assert!(unproven[0]["diff"].as_str().unwrap().contains("first_open"));
    assert_eq!(list(&unproven[0], "checks").len(), 2, "{doc:#}");

    // assuming ties are broken alike, the rest of the stage is applied and says so
    let doc = run(&with_keep(&args, &ADMIT_ALL));
    assert_eq!(doc["verified"], true, "{doc:#}");
    let changed = list(&doc, "changed_files");
    assert!(
        changed
            .iter()
            .any(|f| f == "definitions/first_open_orders.sqlx"),
        "{doc:#}"
    );
    assert!(states(&doc, "tie on an ordering"), "{doc:#}");
}

#[test]
fn shared_models_shares_the_distinct_pair() {
    let project = path("project");
    let schema = path("schema.json");
    let doc = run(&[
        "shared-models",
        &project,
        "--near-duplicates",
        "--schema",
        &schema,
    ]);
    let groups = list(&doc, "near_duplicate_groups");
    assert!(groups.iter().all(|g| g["kind"] != "mixed"), "{doc:#}");
    let group = groups
        .iter()
        .find(|g| g["kind"] == "distinct_rows")
        .unwrap_or_else(|| panic!("{doc:#}"));
    let shared = group["shared_sql"]
        .as_str()
        .or(group["candidate_shared_sql"].as_str())
        .unwrap();
    assert!(!shared.contains("DISTINCT"), "{shared}");
    let mut distinct = 0;
    for caller in list(group, "callers") {
        let sql = caller["sql"].as_str().unwrap_or_else(|| {
            assert!(caller["check_sql"].is_string(), "{caller:#}");
            caller["candidate_sql"].as_str().unwrap()
        });
        let of_distinct = caller["occurrences"][0]
            .as_str()
            .unwrap()
            .contains("customer_stores");
        assert_eq!(sql.contains("DISTINCT"), of_distinct, "{caller:#}");
        distinct += usize::from(of_distinct);
    }
    assert_eq!(distinct, 1, "{group:#}");
}

fn reuse(extra: &[&str]) -> Value {
    let model = query_of("dim_customers");
    let mut args = vec!["model-reuse", "--model-name", "dim_customers"];
    args.extend_from_slice(extra);
    args.extend([
        "SELECT customer_id, region FROM `demo.raw.customers`",
        model.as_str(),
    ]);
    run(&args)
}

#[test]
fn model_reuse_reads_the_dimension_without_its_side_cte() {
    let schema = path("schema.json");
    let doc = reuse(&["--schema", &schema, "--admit", "universal"]);
    assert_eq!(doc["status"], "rewritten", "{doc:#}");
    assert!(doc["sql"].as_str().unwrap().contains("dim_customers"));

    for extra in [&["--schema", schema.as_str()][..], &[]] {
        let doc = reuse(extra);
        assert!(doc["sql"].is_null(), "{doc:#}");
        let offered = &doc["unproven"];
        assert!(offered["sql"].as_str().unwrap().contains("dim_customers"));
        assert!(!list(offered, "checks").is_empty(), "{doc:#}");
    }
}

#[test]
fn untangle_prints_the_repeated_expression_and_the_column_that_has_it() {
    let doc = run(&["untangle", &path("project")]);
    let finding = list(&doc, "findings")
        .iter()
        .find(|f| {
            f["kind"] == "repeated_expression"
                && f["expression"]
                    .as_str()
                    .is_some_and(|e| e.contains("INITCAP"))
        })
        .unwrap_or_else(|| panic!("{doc:#}"));
    let detail = finding["detail"].as_str().unwrap();
    assert!(
        detail.contains("INITCAP(TRIM(last_name))")
            && detail.contains("demo.shop.dim_customers.display_name"),
        "{detail}"
    );
}

// ---------------------------------------------------------------------------------------------
// unsafe edits: no flag may turn these into a proof

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The edited project with one more replacement in one model.
fn edited_with(name: &str, model: &str, from: &str, to: &str) -> String {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-messy-project")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    copy_dir(&fixture("edited"), &dir);
    let file = dir.join(format!("definitions/{model}.sqlx"));
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains(from), "{model}: no `{from}`");
    fs::write(&file, text.replace(from, to)).unwrap();
    dir.to_str().unwrap().to_string()
}

#[test]
fn verify_never_proves_an_unsafe_edit() {
    let edits = [
        // the window itself changes, so "ties break the same way" says nothing
        ("window", "latest_orders", "ordered_at DESC)", "ordered_at)"),
        (
            "join",
            "orders_by_store",
            "JOIN ${ref(\"stores\")}",
            "LEFT JOIN ${ref(\"stores\")}",
        ),
        ("filter", "orders_by_store", "o.amount > 0", "o.amount >= 0"),
        (
            "clock",
            "recent_orders",
            "CURRENT_DATE()",
            "DATE '2024-01-31'",
        ),
        ("distinct", "customer_stores", "SELECT DISTINCT", "SELECT"),
    ];
    for (name, model, from, to) in edits {
        let head = edited_with(name, model, from, to);
        let mut flags = ADMIT_ALL.to_vec();
        flags.extend(["--same-tie-breaking", "--congruence"]);
        let doc = verify(&head, &flags);
        assert_eq!(doc["verified"], false, "{name}: {doc:#}");
        // the clock edit is in a view, so its reader is the output that fails
        let failing = if model == "recent_orders" {
            "recent_store_sales"
        } else {
            model
        };
        assert!(!holds(output(&doc, failing)), "{name}: {doc:#}");
        // and nothing else is dragged down
        assert!(holds(output(&doc, "order_report")), "{name}: {doc:#}");
    }
}

#[test]
fn verify_does_not_clear_an_edit_inside_or_onto_the_cycle() {
    let head = edited_with("cycle", "event_log", "seen.event_id IS NULL", "TRUE");
    let doc = verify(&head, &ADMIT_ALL);
    assert_eq!(doc["verified"], false, "{doc:#}");
    assert_eq!(doc["skipped_cycles"][0]["status"], "unknown", "{doc:#}");

    // an output that starts reading the skipped cycle
    let head = edited_with(
        "onto-cycle",
        "order_report",
        "FROM ${ref(\"orders\")}",
        "FROM ${ref(\"orders\")} CROSS JOIN ${ref(\"event_watermark\")}",
    );
    let doc = verify(&head, &ADMIT_ALL);
    assert_eq!(doc["verified"], false, "{doc:#}");
    assert!(!holds(output(&doc, "order_report")), "{doc:#}");
}
