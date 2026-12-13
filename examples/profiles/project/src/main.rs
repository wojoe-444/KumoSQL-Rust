//! Load a Dataform project held in memory and trace column lineage with `kumosql` built for the
//! `dataform` and `lineage` profiles (`default-features = false`). Nothing is read from or written
//! to disk, and there is no HTTP client in this build.

use std::collections::BTreeMap;

use kumosql::pipeline::{load_from_bytes, ColumnRef, LoadOptions, Pipeline};

/// A two-model project: `orders_clean` reads a declared source, `daily` reads `orders_clean`.
fn project() -> BTreeMap<String, Vec<u8>> {
    let files = [
        (
            "definitions/sources.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
        ),
        (
            "definitions/orders_clean.sqlx",
            r#"config { type: "table", schema: "mart" }
SELECT id, amount, DATE(created_at) AS day FROM ${ref("orders")} WHERE amount > 0"#,
        ),
        (
            "definitions/daily.sqlx",
            r#"config { type: "table", schema: "mart" }
SELECT day, SUM(amount) AS revenue FROM ${ref("orders_clean")} GROUP BY day"#,
        ),
    ];
    files
        .into_iter()
        .map(|(path, text)| (path.to_string(), text.as_bytes().to_vec()))
        .collect()
}

fn load() -> Pipeline {
    load_from_bytes(project(), &LoadOptions::default())
}

/// The model whose name ends with `.{name}` (names are qualified by the loader).
fn model(pipeline: &Pipeline, name: &str) -> String {
    pipeline
        .topological_order()
        .iter()
        .find(|model| model.ends_with(&format!(".{name}")) || model.as_str() == name)
        .cloned()
        .unwrap_or_else(|| panic!("no model named {name}"))
}

fn main() {
    let pipeline = load();
    println!("order: {:?}", pipeline.topological_order());
    let revenue = ColumnRef::new(model(&pipeline, "daily"), "revenue");
    let trace = pipeline.trace_column(&revenue);
    for source in &trace.sources {
        println!(
            "{}.{} <- {}.{}",
            revenue.table, revenue.column, source.table, source.column
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_models_and_traces_to_the_source() {
        let pipeline = load();
        let order = pipeline.topological_order();
        let clean = model(&pipeline, "orders_clean");
        let daily = model(&pipeline, "daily");
        let position = |name: &str| order.iter().position(|m| m == name).unwrap();
        assert!(position(&clean) < position(&daily), "{order:?}");

        let trace = pipeline.trace_column(&ColumnRef::new(daily, "revenue"));
        assert!(
            trace
                .sources
                .iter()
                .any(|source| source.table.ends_with("orders") && source.column == "amount"),
            "{:?}",
            trace.sources
        );
    }

    #[test]
    fn unsafe_paths_are_skipped_not_read() {
        let mut files = project();
        files.insert("../outside.sqlx".into(), b"SELECT 1".to_vec());
        let pipeline = load_from_bytes(files, &LoadOptions::default());
        assert!(pipeline
            .all_diagnostics()
            .iter()
            .any(|d| d.code == "path_rejected"));
    }
}
