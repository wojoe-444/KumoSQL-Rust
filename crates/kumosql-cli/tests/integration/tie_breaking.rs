//! `--same-tie-breaking` (and `--admit execution`): a `ROW_NUMBER()` with ties that an edit left
//! alone does not block the proof, the premise is listed, and a proof that fails for it comes
//! with a query that counts the tied groups. A changed window or changed ordering input is never
//! proven by the assumption.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

const ASSUMED: &str = "rows that tie on an ordering are broken the same way";

const SETTINGS: (&str, &str) = (
    "workflow_settings.yaml",
    "defaultProject: shop\ndefaultDataset: reporting\n",
);
const ORDERS: (&str, &str) = (
    "definitions/orders.sqlx",
    "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
);
const STG: &str = "definitions/stg_orders.sqlx";
const REPORT: &str = "definitions/report.sqlx";

fn stg(kind: &str, select: &str) -> String {
    format!("config {{ type: \"{kind}\" }}\n{select}\n")
}

const STG_BASE: &str = "SELECT order_id, customer_id, amount, updated_at FROM ${ref(\"orders\")}";
/// The same rows, written with a table alias.
const STG_SAME: &str =
    "SELECT o.order_id, o.customer_id, o.amount, o.updated_at FROM ${ref(\"orders\")} AS o";

fn report(order: &str, filter: &str) -> String {
    format!(
        "config {{ type: \"table\" }}\n\
         WITH ranked AS (\n\
           SELECT order_id, customer_id, amount,\n\
             ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY {order}) AS rn\n\
           FROM ${{ref(\"stg_orders\")}}\n\
         ),\n\
         latest AS (SELECT customer_id, amount FROM ranked WHERE rn = 1)\n\
         SELECT customer_id, amount FROM latest WHERE {filter}\n"
    )
}

fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-tie-breaking-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, text) in [SETTINGS, ORDERS].iter().chain(files) {
        let target = dir.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    dir
}

/// `report` ranking the rows of the view `stg_orders`.
fn ranked(name: &str, stg_select: &str, report_sql: &str) -> PathBuf {
    project(
        name,
        &[(STG, &stg("view", stg_select)), (REPORT, report_sql)],
    )
}

fn run(args: &[&str], extra: &[&str]) -> Value {
    let out = Command::new(BIN)
        .args(args)
        .arg("--no-config")
        .args(extra)
        .env_remove("RUST_BACKTRACE")
        .output()
        .expect("kumosql binary runs");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&out.stderr));
    })
}

fn path(dir: &Path) -> &str {
    dir.to_str().unwrap()
}

fn text(v: &Value) -> String {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn assert_tie_check(checks: &Value, table: &str) {
    let check = checks[0]
        .as_str()
        .unwrap_or_else(|| panic!("tie check: {checks}"));
    assert!(check.contains("AS tied_groups"), "{check}");
    assert!(check.contains(table), "{check}");
    assert!(check.contains("GROUP BY 1, 2"), "{check}");
    assert!(check.contains("HAVING COUNT(*) > 1"), "{check}");
}

/// The verdict on `report` of `verify` from `base` to `head`.
fn verify(base: &Path, head: &Path, flags: &[&str]) -> Value {
    let doc = run(
        &[
            "verify",
            "--base",
            path(base),
            "--head",
            path(head),
            "--keep",
            "report",
        ],
        flags,
    );
    doc["outputs"][0].clone()
}

/// The base project; tests run in parallel, so each names its own folder.
fn base(test: &str) -> PathBuf {
    ranked(
        &format!("base-{test}"),
        STG_BASE,
        &report("updated_at DESC", "amount > 0"),
    )
}

#[test]
fn verify_without_the_flag_is_unknown_and_gives_the_tie_check() {
    let head = ranked("alias", STG_SAME, &report("updated_at DESC", "amount > 0"));
    let out = verify(
        &base("verify_without_the_flag_is_unknown_and_gives_the_tie_check"),
        &head,
        &["--admit", "universal,data"],
    );
    assert_eq!(out["label"], "unknown", "{out}");
    assert!(
        out["reason"]
            .as_str()
            .unwrap()
            .contains("--same-tie-breaking"),
        "{out}"
    );
    assert!(!text(&out["assumptions"]).contains(ASSUMED), "{out}");
    assert_tie_check(&out["tie_check_sql"], "raw.orders");
}

#[test]
pub(crate) fn verify_proves_an_edit_beside_an_untouched_window_and_states_the_premise() {
    let upstream = ranked("alias2", STG_SAME, &report("updated_at DESC", "amount > 0"));
    let local = ranked("local", STG_BASE, &report("updated_at DESC", "0 < amount"));
    let base = base("verify_proves_an_edit_beside_an_untouched_window_and_states_the_premise");
    for flags in [
        &["--admit", "universal", "--same-tie-breaking"][..],
        &["--admit", "universal,execution"],
        &[
            "--admit",
            "universal",
            "--same-tie-breaking",
            "--congruence",
        ],
    ] {
        for head in [&upstream, &local] {
            let out = verify(&base, head, flags);
            assert_eq!(out["label"], "proven_with_assumptions", "{flags:?}: {out}");
            assert!(text(&out["assumptions"]).contains(ASSUMED), "{out}");
        }
    }
    // the upstream edit fails on no input, so the tie premise is all it needs
    let out = verify(&base, &upstream, &["--same-tie-breaking"]);
    assert_eq!(out["label"], "proven_with_assumptions", "{out}");
}

#[test]
fn the_tie_premise_never_admits_a_changed_window_or_changed_ties() {
    let union = format!("{STG_BASE} UNION ALL {STG_BASE}");
    let filtered = format!("{STG_BASE} WHERE amount > 0");
    let redefined =
        "SELECT order_id, customer_id, amount, loaded_at AS updated_at FROM ${ref(\"orders\")}";
    let distinct = STG_BASE.replace("SELECT", "SELECT DISTINCT");
    let same = report("updated_at DESC", "amount > 0");
    let heads = [
        ranked("asc", STG_BASE, &report("updated_at ASC", "amount > 0")),
        ranked(
            "more-keys",
            STG_BASE,
            &report("updated_at DESC, amount", "amount > 0"),
        ),
        ranked(
            "partition",
            STG_BASE,
            &same.replace("PARTITION BY order_id", "PARTITION BY customer_id"),
        ),
        ranked("redefined", redefined, &same),
        ranked("filtered", &filtered, &same),
        ranked("distinct", &distinct, &same),
        ranked("union", &union, &same),
    ];
    let base = base("the_tie_premise_never_admits_a_changed_window_or_changed_ties");
    for head in &heads {
        let out = verify(
            &base,
            head,
            &[
                "--admit",
                "universal,execution,data",
                "--same-tie-breaking",
                "--congruence",
            ],
        );
        assert_eq!(out["label"], "unknown", "{}: {out}", head.display());
    }
}

#[test]
fn a_window_ordered_by_rand_stays_refused() {
    let rand = report("RAND()", "amount > 0");
    let base = ranked("rand-base", STG_BASE, &rand);
    let head = ranked("rand-head", STG_SAME, &rand);
    let out = verify(
        &base,
        &head,
        &[
            "--admit",
            "universal,execution,data",
            "--same-tie-breaking",
            "--congruence",
        ],
    );
    assert_eq!(out["label"], "unknown", "{out}");
}

#[test]
fn a_choice_with_no_ordering_is_not_a_tie() {
    let with = |choice: &str| {
        format!(
            "config {{ type: \"table\" }}\n\
             WITH picked AS ({choice})\n\
             SELECT order_id, amount FROM picked WHERE amount > 0\n"
        )
    };
    let choices = [
        "SELECT order_id, ANY_VALUE(amount) AS amount FROM ${ref(\"stg_orders\")} \
         GROUP BY order_id",
        "SELECT order_id, amount FROM ${ref(\"stg_orders\")} LIMIT 10",
    ];
    for (i, choice) in choices.iter().enumerate() {
        let base = ranked(&format!("unordered-{i}"), STG_BASE, &with(choice));
        let head = ranked(&format!("unordered-head-{i}"), STG_SAME, &with(choice));
        let out = verify(
            &base,
            &head,
            &["--admit", "universal,execution,data", "--same-tie-breaking"],
        );
        assert_eq!(out["label"], "unknown", "{choice}: {out}");
        assert!(out.get("tie_check_sql").is_none(), "{out}");
    }
}

#[test]
pub(crate) fn consolidate_takes_the_tie_premise() {
    let base = base("consolidate_takes_the_tie_premise");
    let fold = |flags: &[&str]| {
        run(
            &[
                "consolidate",
                path(&base),
                "--table",
                "stg_orders",
                "--target",
                "report",
            ],
            flags,
        )
    };
    let doc = fold(&["--admit", "universal"]);
    assert_eq!(doc["status"], "unknown", "{doc}");
    assert_tie_check(&doc["tie_check_sql"], "stg_orders");
    for flags in [
        &["--admit", "universal", "--same-tie-breaking"][..],
        &["--admit", "universal,execution"],
    ] {
        let doc = fold(flags);
        assert_eq!(doc["status"], "equivalent", "{flags:?}: {doc}");
        assert!(text(&doc["assumptions"]).contains(ASSUMED), "{doc}");
    }
}

/// `stg_orders` is read only by `positive`, which `report` ranks.
fn chain() -> PathBuf {
    project(
        "chain",
        &[
            (STG, &stg("table", STG_BASE)),
            (
                "definitions/positive.sqlx",
                "config { type: \"table\" }\n\
                 SELECT order_id, customer_id, amount, updated_at FROM ${ref(\"stg_orders\")} \
                 WHERE amount > 0\n",
            ),
            (
                REPORT,
                "config { type: \"table\" }\n\
                 SELECT customer_id, amount FROM ${ref(\"positive\")}\n\
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) = 1\n",
            ),
        ],
    )
}

#[test]
pub(crate) fn reduce_folds_above_an_untouched_window_only_with_the_premise() {
    let dir = chain();
    let reduce = |flags: &[&str]| run(&["reduce", path(&dir), "--keep", "report"], flags);
    let off = reduce(&["--admit", "universal"]);
    assert_eq!(off["changed_files"], json!([]), "{off}");
    assert_tie_check(&off["tie_check_sql"], "positive");
    let on = reduce(&["--admit", "universal", "--same-tie-breaking"]);
    assert_eq!(on["verdict"], "proven_with_assumptions", "{on}");
    assert!(on["moves"].to_string().contains("stg_orders"), "{on}");
    assert!(text(&on["assumptions"]).contains(ASSUMED), "{on}");
}

#[test]
fn reduce_never_copies_a_tie_dependent_table_into_two_readers() {
    let reader = |column: &str| {
        format!(
            "config {{ type: \"table\" }}\n\
             SELECT {column}, amount FROM ${{ref(\"latest_orders\")}} WHERE amount > 0\n"
        )
    };
    let dir = project(
        "two-readers",
        &[
            (
                "definitions/latest_orders.sqlx",
                "config { type: \"table\" }\n\
                 SELECT order_id, customer_id, amount FROM ${ref(\"orders\")}\n\
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) = 1\n",
            ),
            ("definitions/report_a.sqlx", &reader("customer_id")),
            ("definitions/report_b.sqlx", &reader("order_id")),
        ],
    );
    let doc = run(
        &[
            "reduce",
            path(&dir),
            "--keep",
            "report_a",
            "--keep",
            "report_b",
        ],
        &["--admit", "universal,execution"],
    );
    assert!(
        !doc["removed"].to_string().contains("latest_orders"),
        "{doc}"
    );
    assert_eq!(doc["changed_files"], json!([]), "{doc}");
}

#[test]
pub(crate) fn minimize_takes_the_tie_premise() {
    let dir = project("tables", &[]);
    let tables = dir.join("tables.json");
    let sql = json!({
        "staging": "SELECT order_id, customer_id, updated_at FROM ds.orders",
        "a": "SELECT order_id, customer_id, updated_at FROM staging",
        "report": "SELECT customer_id FROM a QUALIFY ROW_NUMBER() OVER \
                   (PARTITION BY order_id ORDER BY updated_at DESC) = 1",
    });
    fs::write(&tables, sql.to_string()).unwrap();
    let minimize = |flags: &[&str]| run(&["minimize", path(&tables), "--protect", "report"], flags);
    let off = minimize(&["--admit", "universal"]);
    assert_eq!(off["removed"], json!([]), "{off}");
    assert_tie_check(&off["tie_check_sql"], "FROM a");
    let on = minimize(&["--admit", "universal", "--same-tie-breaking"]);
    assert_eq!(on["removed"], json!(["staging"]), "{on}");
    assert!(
        text(&on["proofs"]["report"]["assumptions"]).contains(ASSUMED),
        "{on}"
    );
}

#[test]
pub(crate) fn apply_plan_takes_the_tie_premise() {
    let dir = base("apply_plan_takes_the_tie_premise");
    let plan = project("plan", &[]).join("plan.json");
    let steps = json!({
        "keep": ["report"],
        "steps": [{"op": "edit", "files": {STG: stg("view", STG_SAME)}}]
    });
    fs::write(&plan, steps.to_string()).unwrap();
    let apply = |flags: &[&str]| {
        let doc = run(&["apply-plan", path(&dir), "--plan", path(&plan)], flags);
        doc.to_string()
    };
    let off = apply(&["--admit", "universal"]);
    assert!(off.contains("AS tied_groups"), "{off}");
    assert!(!off.contains("proven_with_assumptions"), "{off}");
    let on = apply(&["--admit", "universal", "--same-tie-breaking"]);
    assert!(on.contains("proven_with_assumptions"), "{on}");
    assert!(on.contains(ASSUMED), "{on}");
}

#[test]
pub(crate) fn rewrite_takes_the_tie_premise() {
    let sql = "WITH o AS (SELECT * FROM shop.orders) SELECT customer_id, order_id FROM o \
               QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY ordered_at DESC) = 1";
    let off = run(&["rewrite", sql], &["--admit", "universal"]);
    assert!(
        off["sql"].as_str().unwrap().starts_with("WITH o AS"),
        "{off}"
    );
    assert_eq!(off["unadmitted"]["admit"], json!(["execution"]), "{off}");
    assert_tie_check_of_rewrite(&off);
    for flags in [
        &["--admit", "universal", "--same-tie-breaking"][..],
        &["--admit", "universal,execution", "--congruence"],
    ] {
        let on = run(&["rewrite", sql], flags);
        assert!(
            on["applied_rules"]
                .to_string()
                .contains("inline_single_use_ctes"),
            "{flags:?}: {on}"
        );
        assert!(text(&on["assumptions"]).contains(ASSUMED), "{on}");
        assert!(on.get("unadmitted").is_none(), "{on}");
    }
    // the tie premise does not stand in for the runtime-error one
    let alone = run(&["rewrite", sql], &["--same-tie-breaking"]);
    assert!(
        alone["sql"].as_str().unwrap().starts_with("WITH o AS"),
        "{alone}"
    );
}

fn assert_tie_check_of_rewrite(doc: &Value) {
    let check = doc["unadmitted"]["tie_check_sql"][0]
        .as_str()
        .unwrap_or_else(|| panic!("tie check: {doc}"));
    assert!(check.contains("HAVING COUNT(*) > 1"), "{check}");
}
