#![allow(dead_code)]

use kumosql_types::{infer_query, GType, TypeCatalog, TypeInferenceResult};

/// The catalog most tests type against.
pub fn catalog() -> TypeCatalog {
    let mut c = TypeCatalog::new();
    c.add_type_strings(
        "proj.sales.orders",
        &[
            ("id", "INT64"),
            ("cid", "STRING"),
            ("amount", "NUMERIC"),
            ("price", "FLOAT64"),
            ("ts", "TIMESTAMP"),
            ("d", "DATE"),
            ("items", "ARRAY<STRUCT<sku STRING, qty INT64>>"),
            ("tags", "ARRAY<STRING>"),
            ("meta", "JSON"),
            ("loc", "GEOGRAPHY"),
        ],
    );
    c.add_type_strings(
        "proj.sales.customers",
        &[
            ("id", "STRING"),
            ("name", "STRING"),
            ("dt", "DATETIME"),
            ("vip", "BOOL"),
            ("address", "STRUCT<city STRING, zip STRING>"),
        ],
    );
    c
}

pub fn ty(text: &str) -> GType {
    GType::parse(text).unwrap_or_else(|| panic!("type text {text}"))
}

/// `name:TYPE` for every output column (`?` for unknown parts).
pub fn columns(r: &TypeInferenceResult) -> Vec<String> {
    r.columns
        .as_ref()
        .unwrap_or_else(|| panic!("columns unknown: {r:?}"))
        .iter()
        .map(|c| {
            format!(
                "{}:{}",
                c.name.clone().unwrap_or_else(|| "?".into()),
                c.ty.as_ref()
                    .map_or_else(|| "?".into(), GType::to_sql_string)
            )
        })
        .collect()
}

pub fn infer(sql: &str) -> TypeInferenceResult {
    infer_query(sql, &catalog())
}

/// The output columns of `sql` against the standard catalog, asserting it has no findings.
pub fn clean(sql: &str) -> Vec<String> {
    let r = infer(sql);
    assert!(
        r.findings.is_empty(),
        "{sql}: unexpected findings {:?}",
        r.findings
    );
    assert!(r.error.is_none(), "{sql}: {:?}", r.error);
    columns(&r)
}
