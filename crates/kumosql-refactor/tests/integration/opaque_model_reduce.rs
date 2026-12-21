//! A reduction whose candidate superset table is an opaque model (a set operation with a
//! wildcard): its output names are unknown to the reuse search, so no table is subsumed onto it,
//! and the run completes instead of panicking. Synthetic projects, offline.

use std::collections::BTreeMap;

use kumosql_refactor::pipeline_equivalence::AdmissionPolicy;
use kumosql_refactor::project_reduction::keep_set::KeepPolicy;
use kumosql_refactor::project_reduction::{reduce_files, ReduceOptions};
use kumosql_refactor::table_minimizer::{minimize_tables, MinimizeOptions};
use serde_json::{json, Map, Value};

/// A filtered copy of the orders, and a union whose first branch carries the same expression next
/// to a wildcard: the union's columns are known from the source schema, but not by name in its SQL.
const BUMPED: &str = "SELECT o.amount + 1 AS bumped FROM shop.orders AS o";
const UNION: &str = "SELECT o.amount + 1 AS bumped, o.* FROM shop.orders AS o \
     UNION ALL SELECT o.amount AS bumped, o.* FROM shop.orders AS o";

fn sources() -> Map<String, Value> {
    json!({
        "shop.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}, "key": ["id"]}
    })
    .as_object()
    .unwrap()
    .clone()
}

#[test]
fn minimizer_skips_an_opaque_union_superset_without_panicking() {
    let input: Vec<(String, String)> = [
        ("bumped", BUMPED),
        ("combined", UNION),
        ("report", "SELECT bumped FROM bumped WHERE bumped > 10"),
    ]
    .iter()
    .map(|(n, s)| (n.to_string(), s.to_string()))
    .collect();
    let protect = vec!["combined".to_string(), "report".to_string()];
    let options = MinimizeOptions {
        sources: sources(),
        max_seconds: Some(120.0),
        admission: AdmissionPolicy {
            accept_error_scope: true,
            ..AdmissionPolicy::default()
        },
        ..MinimizeOptions::default()
    };
    let result = minimize_tables(&input, &protect, &options).unwrap();
    let shown = serde_json::to_string_pretty(&result.to_json()).unwrap();
    assert!(
        !result
            .moves
            .iter()
            .any(|m| m.starts_with("subsume bumped into combined")),
        "{shown}"
    );
    for name in &protect {
        assert!(result.proofs[name].holds(), "{shown}");
    }
}

fn project() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut put = |path: &str, text: &str| {
        files.insert(path.to_string(), text.to_string());
    };
    put(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    put(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"shop\", name: \"orders\" }\n",
    );
    put(
        "definitions/bumped.sqlx",
        "config { type: \"table\" }\nSELECT o.amount + 1 AS bumped FROM ${ref(\"orders\")} AS o\n",
    );
    put(
        "definitions/combined.sqlx",
        "config { type: \"table\" }\nSELECT o.amount + 1 AS bumped, o.* FROM ${ref(\"orders\")} AS o \
         UNION ALL SELECT o.amount AS bumped, o.* FROM ${ref(\"orders\")} AS o\n",
    );
    put(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT bumped FROM ${ref(\"bumped\")} WHERE bumped > 10\n",
    );
    files
}

fn reduce_options(preview: bool) -> ReduceOptions {
    ReduceOptions {
        source_columns: json!({"p.shop.orders": {"columns": {"id": "INT64", "amount": "INT64", "status": "STRING"}}})
            .as_object()
            .unwrap()
            .clone(),
        max_seconds: 120.0,
        keep_policy: KeepPolicy {
            preview,
            ..KeepPolicy::default()
        },
        ..ReduceOptions::default()
    }
}

#[test]
fn reduce_over_a_project_with_an_opaque_union_model_completes() {
    let keep = vec!["combined".to_string(), "report".to_string()];
    for preview in [false, true] {
        let r = reduce_files(project(), &keep, &reduce_options(preview)).unwrap();
        let doc = r.to_json();
        assert_eq!(doc["preview"], preview, "{doc:#}");
        if preview {
            assert!(r.files.is_empty() && r.proofs.is_empty(), "{doc:#}");
        } else {
            assert!(r.verified, "{doc:#}");
        }
        // nothing is subsumed onto the opaque union
        let moves = doc["moves"].as_array().unwrap();
        assert!(
            moves.iter().all(|m| !m.to_string().contains("subsume")),
            "{doc:#}"
        );
    }
}
