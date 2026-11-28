#![allow(dead_code)]

use std::collections::BTreeMap;

use indexmap::IndexMap;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

pub fn schema(tables: &[(&str, &[(&str, &str)])]) -> SourceSchema {
    tables
        .iter()
        .map(|(t, cols)| {
            (
                t.to_string(),
                cols.iter()
                    .map(|(c, ty)| (c.to_string(), ty.to_string()))
                    .collect::<IndexMap<_, _>>(),
            )
        })
        .collect()
}

pub fn orders_schema() -> SourceSchema {
    schema(&[
        (
            "proj.raw.orders",
            &[
                ("id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("status", "STRING"),
                ("region_id", "INT64"),
            ],
        ),
        (
            "proj.raw.order_items",
            &[("order_id", "INT64"), ("sku", "STRING"), ("qty", "INT64")],
        ),
    ])
}

/// Models under `proj.core`, sources `proj.raw.orders` and `proj.raw.order_items`.
pub fn build_with(
    models: &[(&str, &str)],
    kinds: &[(&str, ModelKind)],
    schema: SourceSchema,
) -> Pipeline {
    let kinds: BTreeMap<&str, ModelKind> = kinds.iter().cloned().collect();
    let built: Vec<Model> = models
        .iter()
        .map(|(name, sql)| {
            Model::new(
                Target::new("proj", "core", *name),
                kinds.get(name).copied().unwrap_or(ModelKind::Table),
                *sql,
            )
        })
        .collect();
    let sources = vec![
        Target::new("proj", "raw", "orders"),
        Target::new("proj", "raw", "order_items"),
    ];
    Pipeline::new(built, sources, schema)
}

pub fn build(models: &[(&str, &str)]) -> Pipeline {
    build_with(models, &[], orders_schema())
}

pub fn short<T: Clone>(map: BTreeMap<String, T>) -> BTreeMap<String, T> {
    map.into_iter()
        .map(|(k, v)| (k.rsplit('.').next().unwrap().to_string(), v))
        .collect()
}
