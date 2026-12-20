//! `join_key_type_mismatch`: both sides of a join, `USING`, `IN` and `EXISTS` resolved to types.

use std::collections::BTreeMap;

use kumosql_pipeline::join_types::{
    join_key_findings, JoinKeyDetail, Linkage, MismatchKind, TypeSource,
};
use kumosql_pipeline::loader::{load_from_files_with, LoadOptions};
use kumosql_pipeline::schema_file::SchemaFile;

const CSV: &str = "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\n\
p,shop,orders,order_id,1,INT64\n\
p,shop,orders,location_key,2,STRING\n\
p,shop,orders,amount,3,INT64\n\
p,shop,orders,placed_on,4,DATE\n\
p,shop,locations,location_key,1,INT64\n\
p,shop,locations,region,2,STRING\n\
p,shop,locations,budget,3,FLOAT64\n\
p,shop,locations,opened_at,4,TIMESTAMP\n";

fn files(models: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: p\ndefaultDataset: d\n".into(),
    );
    for name in ["orders", "locations"] {
        files.insert(
            format!("definitions/decl_{name}.sqlx"),
            format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{name}\" }}"),
        );
    }
    for (name, body) in models {
        files.insert(
            format!("definitions/{name}.sqlx"),
            format!("config {{ type: \"table\" }}\n{body}"),
        );
    }
    files
}

fn details(models: &[(&str, &str)], schema_text: &str, name: &str) -> Vec<JoinKeyDetail> {
    let schema = SchemaFile::parse(schema_text, name).unwrap();
    let options = LoadOptions::with_schema(Some(schema.to_source_schema()));
    let pipeline = load_from_files_with(&files(models), &options).unwrap();
    join_key_findings(&pipeline, Some(&schema))
        .into_iter()
        .map(|f| f.join_key.unwrap())
        .collect()
}

fn csv(models: &[(&str, &str)]) -> Vec<JoinKeyDetail> {
    details(models, CSV, "columns.csv")
}

const READER: &str = "SELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nJOIN ${ref(\"shop\", \"locations\")} l\n  ON ";

#[test]
fn string_against_int_is_a_type_mismatch_with_both_sides_and_the_line() {
    let sql = format!("{READER}o.location_key = l.location_key");
    let found = csv(&[("report", &sql)]);
    assert_eq!(found.len(), 1);
    let d = &found[0];
    assert_eq!(d.kind, MismatchKind::TypeMismatch);
    assert_eq!(d.severity, "error");
    assert_eq!(d.linkage, Linkage::JoinOn);
    assert_eq!(d.file.as_deref(), Some("definitions/report.sqlx"));
    // config line, then SELECT, FROM, JOIN, ON
    assert_eq!(d.line, Some(5));
    assert_eq!(d.left.table, "p.shop.orders");
    assert_eq!(d.left.column, "location_key");
    assert_eq!(d.left.ty, "STRING");
    assert_eq!(d.left.type_source, TypeSource::SchemaSnapshot);
    assert_eq!(d.right.table, "p.shop.locations");
    assert_eq!(d.right.ty, "INT64");
    assert_eq!(d.right.type_source, TypeSource::SchemaSnapshot);
}

#[test]
fn a_cast_on_one_side_is_flagged() {
    let sql = format!("{READER}CAST(o.location_key AS INT64) = l.location_key");
    let found = csv(&[("report", &sql)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, MismatchKind::OneSidedCast);
    assert_eq!(found[0].left.cast_to.as_deref(), Some("INT64"));
    assert_eq!(found[0].left.ty, "STRING");
    assert_eq!(found[0].right.cast_to, None);
    let safe = format!("{READER}o.location_key = SAFE_CAST(l.location_key AS STRING)");
    assert_eq!(
        csv(&[("report", &safe)])[0].kind,
        MismatchKind::OneSidedCast
    );
}

#[test]
fn a_cast_on_both_sides_to_the_same_type_is_not_flagged() {
    let sql = format!("{READER}CAST(o.location_key AS STRING) = CAST(l.location_key AS STRING)");
    assert!(csv(&[("report", &sql)]).is_empty());
    let differing =
        format!("{READER}CAST(o.location_key AS STRING) = CAST(l.location_key AS INT64)");
    assert_eq!(csv(&[("report", &differing)]).len(), 1);
}

#[test]
fn equal_types_and_a_pointless_cast_are_not_flagged() {
    let same = format!("{READER}o.order_id = l.location_key");
    assert!(csv(&[("report", &same)]).is_empty());
    let pointless = format!("{READER}CAST(o.order_id AS INT64) = l.location_key");
    assert!(csv(&[("report", &pointless)]).is_empty());
}

#[test]
fn numeric_and_date_pairs_that_coerce_are_implicit_coercions() {
    let sql = format!("{READER}o.amount = l.budget");
    let found = csv(&[("report", &sql)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, MismatchKind::ImplicitCoercion);
    assert_eq!(found[0].severity, "warning");
    let dates = format!("{READER}o.placed_on = l.opened_at");
    assert_eq!(
        csv(&[("report", &dates)])[0].kind,
        MismatchKind::TypeMismatch
    );
    let literal = format!("{READER}o.placed_on = '2024-01-01'");
    assert_eq!(
        csv(&[("report", &literal)])[0].kind,
        MismatchKind::ImplicitCoercion
    );
}

#[test]
fn every_equality_of_an_and_chain_is_read_and_located() {
    let sql = format!(
        "{READER}o.order_id = l.location_key\n  AND o.location_key = l.location_key\n  AND o.amount = l.budget"
    );
    let found = csv(&[("report", &sql)]);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].line, Some(6));
    assert_eq!(found[1].line, Some(7));
}

#[test]
fn using_is_checked() {
    let sql = "SELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nJOIN ${ref(\"shop\", \"locations\")} l USING (location_key)";
    let found = csv(&[("report", sql)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].linkage, Linkage::JoinUsing);
    assert_eq!(found[0].line, Some(4));
    assert_eq!(found[0].left.ty, "STRING");
    assert_eq!(found[0].right.ty, "INT64");
}

#[test]
fn in_subquery_is_checked() {
    let sql = "SELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nWHERE o.location_key IN (\n  SELECT l.location_key FROM ${ref(\"shop\", \"locations\")} l\n)";
    let found = csv(&[("report", sql)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].linkage, Linkage::InSubquery);
    assert_eq!(found[0].line, Some(4));
    assert_eq!(found[0].left.table, "p.shop.orders");
    assert_eq!(found[0].right.table, "p.shop.locations");
}

#[test]
fn correlated_exists_is_checked() {
    let sql = "SELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nWHERE EXISTS (\n  SELECT 1 FROM ${ref(\"shop\", \"locations\")} l\n  WHERE l.location_key = o.location_key\n)";
    let found = csv(&[("report", sql)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].linkage, Linkage::Exists);
    assert_eq!(found[0].line, Some(6));
    assert_eq!(found[0].left.ty, "INT64");
    assert_eq!(found[0].right.ty, "STRING");
}

#[test]
fn a_json_snapshot_and_declared_types_are_read_and_labeled() {
    let json = r#"{
      "p.shop.orders": {"fields": [{"name": "order_id", "type": "INTEGER"}, {"name": "location_key", "type": "STRING"}]},
      "p.shop.locations": {"column_source": "snapshot", "fields": [{"name": "location_key", "type": "INTEGER"}]}
    }"#;
    let sql = format!("{READER}o.location_key = l.location_key");
    let found = details(&[("report", &sql)], json, "schema.json");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].left.type_source, TypeSource::Declared);
    assert_eq!(found[0].right.type_source, TypeSource::SchemaSnapshot);
    assert_eq!(found[0].right.ty, "INT64");
    let rows = r#"[
      {"table_catalog":"p","table_schema":"shop","table_name":"orders","column_name":"location_key","data_type":"STRING"},
      {"table_catalog":"p","table_schema":"shop","table_name":"locations","column_name":"location_key","data_type":"INT64"}
    ]"#;
    assert_eq!(details(&[("report", &sql)], rows, "columns.json").len(), 1);
}

#[test]
fn an_unknown_side_is_skipped() {
    let partial = "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\n\
p,shop,orders,location_key,1,STRING\n\
p,shop,locations,region,1,STRING\n";
    let sql = format!("{READER}o.location_key = l.location_key");
    assert!(details(&[("report", &sql)], partial, "columns.csv").is_empty());
    let usage = r#"{"p.shop.orders": {"fields": [{"name": "location_key", "type": "STRING"}]},
      "p.shop.locations": {"column_source": "inferred_from_usage", "fields": [{"name": "location_key"}]}}"#;
    assert!(details(&[("report", &sql)], usage, "schema.json").is_empty());
}

#[test]
fn a_model_column_takes_its_type_from_its_query() {
    let keyed = "SELECT CAST(location_key AS STRING) AS location_key, region FROM ${ref(\"shop\", \"locations\")}";
    let sql = "SELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nJOIN ${ref(\"keyed\")} k\n  ON o.order_id = k.location_key";
    let found = csv(&[("keyed", keyed), ("report", sql)]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file.as_deref(), Some("definitions/report.sqlx"));
    assert_eq!(found[0].left.ty, "INT64");
    assert_eq!(found[0].right.ty, "STRING");
    assert_eq!(found[0].right.table, "p.d.keyed");
    assert_eq!(found[0].right.type_source, TypeSource::Inferred);
}

#[test]
fn nested_cast_labels_inner_type_clearly() {
    let sql = format!(
        "{READER}CAST(CAST(o.location_key AS INT64) AS STRING) = CAST(l.location_key AS STRING)"
    );
    let schema_json = r#"{
      "p.shop.orders": {"fields": [{"name": "order_id", "type": "INT64"}, {"name": "location_key", "type": "STRING"}]},
      "p.shop.locations": {"fields": [{"name": "location_key", "type": "INT64"}]}
    }"#;
    let loaded = SchemaFile::parse(schema_json, "schema.json").unwrap();
    let options = LoadOptions::with_schema(Some(loaded.to_source_schema()));
    let p = load_from_files_with(&files(&[("report", &sql)]), &options).unwrap();
    let found = join_key_findings(&p, Some(&loaded));
    // Verify nested cast with one-sided cast mismatch clarifies inner type
    let one_sided_sql =
        format!("{READER}CAST(CAST(o.location_key AS INT64) AS STRING) = l.location_key");
    let p2 = load_from_files_with(&files(&[("report", &one_sided_sql)]), &options).unwrap();
    let found2 = join_key_findings(&p2, Some(&loaded));
    assert_eq!(found.len(), 0);
    assert_eq!(found2.len(), 1);
    assert!(
        found2[0].line.contains("(inner type INT64,"),
        "expected labeled inner type in: {}",
        found2[0].line
    );
}
