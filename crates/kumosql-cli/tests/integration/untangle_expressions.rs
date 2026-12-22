//! `untangle` names a repeated expression by its text, and the table columns that already compute
//! it from the same columns.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");

fn project(name: &str, models: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("kumosql-untangle-expression-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("definitions")).unwrap();
    fs::write(
        dir.join("workflow_settings.yaml"),
        "defaultProject: shop\ndefaultDataset: reporting\n",
    )
    .unwrap();
    for source in ["stores", "customers", "orders"] {
        fs::write(
            dir.join(format!("definitions/{source}.sqlx")),
            format!(
                "config {{ type: \"declaration\", database: \"shop\", schema: \"raw\", \
                 name: \"{source}\" }}\n"
            ),
        )
        .unwrap();
    }
    for (model, sql) in models {
        fs::write(
            dir.join(format!("definitions/{model}.sqlx")),
            format!("config {{ type: \"table\" }}\n{sql}\n"),
        )
        .unwrap();
    }
    dir
}

/// The `repeated_expression` findings of a project.
fn repeated(dir: &Path) -> Vec<Value> {
    let out = Process::new(BIN)
        .args(["--no-config", "untangle"])
        .arg(dir)
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    let schema = Process::new(BIN)
        .args(["schema", "untangle"])
        .output()
        .unwrap();
    let schema: Value = serde_json::from_slice(&schema.stdout).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<String> = validator.iter_errors(&doc).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}");
    doc["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "repeated_expression")
        .cloned()
        .collect()
}

const FILTERS: &str = "SELECT store_id FROM ${ref(\"stores\")} \
                       WHERE UPPER(TRIM(region_name)) = 'NORTH'";

#[test]
fn a_repeated_expression_is_shown_with_the_column_that_computes_it() {
    let dir = project(
        "named",
        &[
            // the column is computed over a plain copy of the source column, under another name
            (
                "stg_stores",
                "SELECT store_id, region_name AS region FROM ${ref(\"stores\")}",
            ),
            (
                "dim_stores",
                "SELECT store_id, UPPER(TRIM(s.region)) AS region_code \
                 FROM ${ref(\"stg_stores\")} AS s",
            ),
            (
                "store_filter",
                "SELECT store_id FROM ${ref(\"stg_stores\")} \
                 WHERE UPPER(TRIM(region)) = 'NORTH'",
            ),
        ],
    );
    let found = repeated(&dir);
    assert_eq!(found.len(), 1, "{found:#?}");
    let finding = &found[0];
    assert_eq!(finding["expression"], "UPPER(TRIM(region))");
    let detail = finding["detail"].as_str().unwrap();
    assert!(detail.contains("`UPPER(TRIM(region))`"), "{detail}");
    assert!(
        detail.contains("shop.reporting.dim_stores.region_code already computes it"),
        "{detail}"
    );
    assert_eq!(
        finding["computed_by"],
        json!([{"model": "shop.reporting.dim_stores", "column": "region_code"}])
    );
    assert_eq!(finding["hash"].as_str().unwrap().len(), 16);
}

#[test]
fn a_column_over_other_data_is_not_named() {
    for (case, dim) in [
        // the same column name of another table
        (
            "other-table",
            "SELECT UPPER(TRIM(region_name)) AS region_code FROM ${ref(\"customers\")}",
        ),
        // the same table, but the column read is itself computed
        (
            "computed-input",
            "WITH s AS (SELECT LOWER(region_name) AS region_name FROM ${ref(\"stores\")})\n\
             SELECT UPPER(TRIM(region_name)) AS region_code FROM s",
        ),
    ] {
        let dir = project(case, &[("dim_region", dim), ("store_filter", FILTERS)]);
        let found = repeated(&dir);
        assert_eq!(found.len(), 1, "{case}: {found:#?}");
        assert!(found[0].get("computed_by").is_none(), "{case}: {found:#?}");
        let detail = found[0]["detail"].as_str().unwrap();
        assert!(
            detail.contains("UPPER(TRIM(region_name))"),
            "{case}: {detail}"
        );
        assert!(!detail.contains("already compute"), "{case}: {detail}");
    }
}

#[test]
fn an_aggregate_column_is_not_named_and_long_text_is_cut() {
    let sum = "SUM(amount) / COUNT(order_id)";
    let long = (0..30)
        .map(|i| format!("IFNULL(note_{i}, 'none')"))
        .collect::<Vec<_>>()
        .join(", ");
    let by = |key: &str| {
        format!(
            "SELECT {key}, {sum} AS average, CONCAT({long}) AS notes \
             FROM ${{ref(\"orders\")}} GROUP BY ALL"
        )
    };
    let (a, b) = (by("store_id"), by("customer_id"));
    let dir = project("bounded", &[("by_store", &a), ("by_customer", &b)]);
    let found = repeated(&dir);
    let of = |part: &str| {
        found
            .iter()
            .find(|f| f["expression"].as_str().unwrap().contains(part))
            .unwrap_or_else(|| panic!("{part}: {found:#?}"))
    };
    assert!(of("SUM(amount)").get("computed_by").is_none(), "{found:#?}");
    let shown = of("IFNULL(note_0")["expression"].as_str().unwrap();
    assert!(shown.ends_with("..."), "{shown}");
    assert_eq!(shown.chars().count(), 163, "{shown}");
}
