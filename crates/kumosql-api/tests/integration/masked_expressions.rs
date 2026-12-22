//! Reports put an unevaluated `${...}` expression back where the loader's internal placeholder
//! stood, mark it as unresolved, and keep different expressions apart.
//!
//! Projects are written to throwaway folders with invented models; nothing touches the network.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{
    duplicates, metric_candidates, metric_consistency, metric_definition, metric_diff, overlap,
    render, repeated_work, rollups, table_profile, transforms, untangle, MetricCandidateParams,
    MetricConsistencyParams, UntangleOptions,
};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new(models: &[(&str, String)]) -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-masked-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("definitions")).unwrap();
        std::fs::write(
            dir.join("workflow_settings.yaml"),
            "defaultProject: p\ndefaultDataset: d\n",
        )
        .unwrap();
        for (name, body) in models {
            std::fs::write(
                dir.join(format!("definitions/{name}.sqlx")),
                format!("config {{ type: \"table\" }}\n{body}\n"),
            )
            .unwrap();
        }
        Dir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ORDERS: &str = "${helpers.source(\"orders\")}";
const USERS: &str = "${helpers.source(\"users\")}";

fn rollup(table: &str, filter: &str) -> String {
    format!(
        "SELECT customer_id, region, SUM(amount) AS total_amount,\n  \
         CASE WHEN region = 'n' THEN 'north' WHEN region = 's' THEN 'south' ELSE 'other' END AS area\n\
         FROM {table}\nWHERE status = {filter} AND amount > 0\nGROUP BY customer_id, region"
    )
}

/// `orders_a` and `orders_b` are copies; `users_a` differs from them only in the expression.
fn project() -> Dir {
    let paid = "${helpers.status(\"Paid\")}";
    Dir::new(&[
        ("orders_a", rollup(ORDERS, paid)),
        ("orders_b", rollup(ORDERS, paid)),
        ("users_a", rollup(USERS, paid)),
        (
            "daily",
            "SELECT customer_id, SUM(total_amount) AS total_amount, ${helpers.col(\"x\")} AS extra\n\
             FROM ${ref(\"orders_a\")} GROUP BY customer_id, extra"
                .to_string(),
        ),
    ])
}

fn json<T: serde::Serialize>(document: &T) -> (String, Value) {
    let text = render(document, false);
    assert!(
        !text.to_ascii_lowercase().contains("__sqlx_"),
        "a placeholder leaked: {text}"
    );
    let value = serde_json::from_str(&text).unwrap();
    (text, value)
}

/// `${helpers.source("orders")}` as it is spelled inside a JSON string.
fn quoted(expression: &str) -> String {
    let text = serde_json::to_string(expression).unwrap();
    text[1..text.len() - 1].to_string()
}

fn models_of(group: &Value) -> Vec<String> {
    let mut models: Vec<String> = group["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["model"].as_str().unwrap().to_string())
        .collect();
    models.sort();
    models
}

#[test]
fn table_profile_names_masked_tables_by_their_expression() {
    let dir = project();
    let out = table_profile(Some(dir.path()), None, &[], &[], None).unwrap();
    let (_, out) = json(&out);
    let source = |model: &str| {
        out["profiles"][model]["attributes"][0]["sources"][0]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(source("p.d.orders_a"), format!("{ORDERS}.customer_id"));
    assert_eq!(source("p.d.users_a"), format!("{USERS}.customer_id"));
    assert_eq!(
        out["profiles"]["p.d.orders_a"]["row_scope"]["reason"],
        "masked_expression"
    );
}

#[test]
fn duplicates_keep_different_expressions_apart() {
    let dir = project();
    let out = duplicates(dir.path(), 5, 0.7, None).unwrap();
    let (text, out) = json(&out);
    let exact = out["exact"].as_array().unwrap();
    assert_eq!(exact.len(), 1, "{text}");
    assert_eq!(models_of(&exact[0]), ["p.d.orders_a", "p.d.orders_b"]);
    assert!(exact[0]["sql"].as_str().unwrap().contains(ORDERS), "{text}");
    let unresolved = exact[0]["unresolved_expressions"].as_array().unwrap();
    assert!(unresolved.contains(&Value::from(ORDERS)), "{text}");
}

#[test]
fn repeated_work_restores_and_lists_masked_expressions() {
    let dir = project();
    let out = repeated_work(dir.path(), 5, 0.7, 2, None).unwrap();
    let (text, out) = json(&out);
    assert!(text.contains(&quoted(ORDERS)), "{text}");
    let copies: Vec<&Value> = out["opportunities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["kind"] == "identical_logic")
        .collect();
    assert!(!copies.is_empty(), "{text}");
    for copy in copies {
        let models = copy["models"].to_string();
        assert!(!models.contains("users_a"), "{text}");
        assert!(copy["unresolved_expressions"].is_array(), "{text}");
    }
}

#[test]
fn untangle_restores_and_lists_unknown_expressions() {
    let dir = project();
    let out = untangle(
        dir.path(),
        Some(dir.path()),
        None,
        &[],
        &[],
        None,
        &UntangleOptions::default(),
    )
    .unwrap();
    let (text, out) = json(&out);
    for finding in out["findings"].as_array().unwrap() {
        if finding["kind"] == "exact_duplicate" {
            assert!(!finding["models"].to_string().contains("users_a"), "{text}");
        }
    }
    let unknown = out["unknown"].as_array().unwrap();
    assert!(
        unknown.iter().any(|u| u["model"] == "p.d.users_a"
            && u["code"] == "masked_expression"
            && u["reason"].as_str().unwrap().contains(USERS)),
        "{text}"
    );
}

#[test]
fn metric_reports_restore_masked_expressions() {
    let dir = project();
    let definitions = metric_definition(dir.path(), None, None, &[], None).unwrap();
    let (text, _) = json(&definitions);
    assert!(text.contains(&quoted(ORDERS)), "{text}");
    assert!(text.contains(&quoted(USERS)), "{text}");
    assert!(text.contains("masked_expression"), "{text}");

    let params = MetricConsistencyParams {
        data_dir: Some(dir.path().join("crosswalk")),
        ..Default::default()
    };
    let (text, _) = json(&metric_consistency(dir.path(), &params, None).unwrap());
    assert!(text.contains(&quoted(ORDERS)), "{text}");

    let candidates =
        metric_candidates(dir.path(), &MetricCandidateParams::default(), None).unwrap();
    json(&candidates);
    let diff = metric_diff(
        dir.path(),
        "orders_a.total_amount",
        "users_a.total_amount",
        &[],
        None,
    )
    .unwrap();
    let (text, _) = json(&diff);
    assert!(text.contains(&quoted(USERS)), "{text}");
}

#[test]
fn transforms_restore_and_mark_masked_expressions() {
    let dir = Dir::new(&[
        (
            "stg",
            format!("SELECT order_id FROM {}", "${helpers.Source(\"Orders\")}"),
        ),
        (
            "paid",
            "SELECT order_id FROM ${ref(\"stg\")} WHERE order_id = ${helpers.first()}".to_string(),
        ),
        (
            "literal",
            "SELECT '__sqlx_token_000__' AS note FROM ${ref(\"stg\")}".to_string(),
        ),
    ]);
    let out = transforms(dir.path(), None, None).unwrap();
    let text = render(&out, false);
    let out: Value = serde_json::from_str(&text).unwrap();
    let table = |name: &str| {
        out["tables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        table("stg")["columns"][0]["sources"][0]["table"],
        "${helpers.Source(\"Orders\")}"
    );
    let paid = table("paid");
    assert_eq!(paid["reshape_only"], false);
    assert!(paid["unknown"].to_string().contains("masked_expression"));
    // Text of the project's own that only looks like a placeholder is left alone.
    assert!(table("literal").to_string().contains("__sqlx_token_000__"));
    assert_eq!(text.matches("__sqlx_token").count(), 1, "{text}");
}

#[test]
fn more_than_a_thousand_expressions_are_all_restored() {
    let columns: Vec<String> = (0..1100)
        .map(|i| format!("${{helpers.col({i})}} AS c{i}"))
        .collect();
    let dir = Dir::new(&[(
        "wide",
        format!("SELECT {} FROM {ORDERS}", columns.join(", ")),
    )]);
    let (text, _) = json(&transforms(dir.path(), None, None).unwrap());
    assert!(text.contains("${helpers.col(1099)}"));
    json(&table_profile(Some(dir.path()), None, &[], &[], None).unwrap());
}

#[test]
fn a_name_the_file_defines_differently_is_not_the_same_expression() {
    let body = |value: &str| {
        format!(
            "js {{ const source = helpers.pick(\"{value}\"); }}\n{}",
            rollup("${source}", "'paid'")
        )
    };
    let dir = Dir::new(&[("first", body("orders")), ("second", body("users"))]);
    let out = duplicates(dir.path(), 5, 0.7, None).unwrap();
    let (text, out) = json(&out);
    assert_eq!(out["exact"].as_array().unwrap().len(), 0, "{text}");
}

#[test]
fn overlap_and_rollups_restore_masked_expressions() {
    let dir = project();
    let out = overlap(dir.path(), Some("orders_a"), None, &[], None, None).unwrap();
    json(&out);
    let out = rollups(dir.path(), Some("orders_a"), None, &[], &[], None, None).unwrap();
    json(&out);
}
