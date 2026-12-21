//! BigQuery column names are case-insensitive: a table profile must not depend on how an upstream
//! alias, a downstream reference or a schema column is spelled.

use std::collections::BTreeMap;

use kumosql_pipeline::table_profile::{profile_model, DeclaredGrains, TableProfile};
use kumosql_pipeline::{Pipeline, SchemaFile};

/// The profiles of the models `script` creates, against `raw.orders` with the columns `columns`.
///
/// Each model is profiled on its own, so that no upstream profile computed earlier can answer for
/// a column a downstream model asks about.
fn profiles(columns: [&str; 3], script: &str) -> BTreeMap<String, TableProfile> {
    let [id, amount, created] = columns;
    let schema = SchemaFile::parse(
        &format!(
            r#"{{"raw.orders": {{"fields": [
                {{"name": "{id}", "type": "INT64"}},
                {{"name": "{amount}", "type": "INT64"}},
                {{"name": "{created}", "type": "TIMESTAMP"}}
            ]}}}}"#
        ),
        "schema.json",
    )
    .unwrap();
    let pipeline = Pipeline::from_sql_with_schema(script, Some(&schema));
    pipeline
        .models
        .keys()
        .map(|key| {
            let profile = profile_model(&pipeline, key, &DeclaredGrains::new()).expect("a model");
            (key.clone(), profile)
        })
        .collect()
}

const LOWER: [&str; 3] = ["order_id", "amount", "created_at"];
const UPPER: [&str; 3] = ["ORDER_ID", "AMOUNT", "CREATED_AT"];

/// Attribute meanings, grain keys and filters.
type Folded = (Vec<(String, Option<String>)>, Vec<String>, Vec<String>);

/// A profile with output names folded, so two spellings of one project compare equal.
fn folded(profile: &TableProfile) -> Folded {
    (
        profile
            .attributes
            .iter()
            .map(|a| {
                assert_eq!(a.reason, None, "{}.{}", profile.table, a.column);
                (a.column.to_lowercase(), a.meaning.clone())
            })
            .collect(),
        profile
            .grain
            .keys
            .iter()
            .map(|k| k.to_lowercase())
            .collect(),
        profile.row_scope.filters.clone(),
    )
}

fn assert_same_as_lower(columns: [&str; 3], script: &str) -> BTreeMap<String, TableProfile> {
    let mixed = profiles(columns, script);
    let lower = profiles(LOWER, &script.to_lowercase());
    assert_eq!(mixed.len(), lower.len());
    for (key, profile) in &mixed {
        assert_eq!(
            folded(profile),
            folded(&lower[&key.to_lowercase()]),
            "{key}"
        );
    }
    mixed
}

fn names(profile: &TableProfile) -> Vec<&str> {
    profile
        .attributes
        .iter()
        .map(|a| a.column.as_str())
        .collect()
}

#[test]
fn upper_case_alias_read_in_lower_case() {
    let p = assert_same_as_lower(
        LOWER,
        "create table stg.orders as select order_id, created_at as TS from raw.orders;
         create table mart.days as
         select DATE(TS) as d1, date(ts) as d2, Ts from stg.orders where ts is not null;",
    );
    assert_eq!(names(&p["stg.orders"]), ["order_id", "TS"]);
    assert_eq!(names(&p["mart.days"]), ["d1", "d2", "Ts"]);
}

#[test]
fn lower_case_alias_read_in_upper_case() {
    let p = assert_same_as_lower(
        LOWER,
        "create table stg.orders as select order_id, created_at as ts from raw.orders;
         create table mart.days as
         select DATE(TS) as D1, S.TS from stg.orders as s where Ts is not null;",
    );
    assert_eq!(names(&p["mart.days"]), ["D1", "TS"]);
}

#[test]
fn through_ctes_subqueries_and_star() {
    assert_same_as_lower(
        LOWER,
        "create table stg.orders as select order_id as Id, created_at as TS from raw.orders;
         create table mart.cte as
         with c as (select ID, ts as Seen from stg.orders)
         select id, date(SEEN) as day from c;
         create table mart.sub as
         select date(x.TS) as day, iD from (select * from stg.orders) as x;
         create table mart.star as select * from stg.orders where tS is not null;
         create table mart.after_star as select date(ts) as day from mart.star;
         create table mart.merged as
         select ts from stg.orders union all select TS from mart.star;",
    );
}

#[test]
fn several_model_hops_with_grain_and_join() {
    let p = assert_same_as_lower(
        LOWER,
        "create table stg.orders as
         select order_id as ID, created_at as TS, amount as Amt from raw.orders;
         create table stg.totals as
         select id as Order_Key, max(ts) as LAST_SEEN, sum(AMT) as Total
         from stg.orders group by Id;
         create table mart.joined as
         select t.ORDER_KEY, o.ts, date(t.last_seen) as day, TOTAL
         from stg.orders as o left join stg.totals as t using (id_missing);
         create table mart.final as
         select order_key, total from stg.totals where ORDER_KEY > 0;"
            .replace("using (id_missing)", "on t.order_key = o.id")
            .as_str(),
    );
    assert_eq!(p["stg.totals"].grain.keys, ["Order_Key"]);
    assert_eq!(p["mart.final"].grain.keys, ["order_key"]);
}

#[test]
fn upper_case_schema_columns() {
    let p = assert_same_as_lower(
        UPPER,
        "create table stg.orders as select Order_Id, created_at as TS from raw.orders;
         create table mart.days as
         select date(ts) as day, order_id, amount from stg.orders
         join raw.orders using (ORDER_ID);",
    );
    assert_eq!(names(&p["stg.orders"]), ["Order_Id", "TS"]);
}

#[test]
fn a_schema_that_spells_an_open_models_column_differently() {
    let schema = SchemaFile::parse(
        r#"{"stg.orders": {"fields": [{"name": "ORDER_ID", "type": "INT64"}]}}"#,
        "schema.json",
    )
    .unwrap();
    let pipeline = Pipeline::from_sql_with_schema(
        "create table stg.orders as select order_id, * from raw.events;
         create table mart.ids as select Order_Id from stg.orders;",
        Some(&schema),
    );
    let profile = profile_model(&pipeline, "mart.ids", &DeclaredGrains::new()).expect("a model");
    assert_eq!(names(&profile), ["Order_Id"]);
    assert_eq!(profile.attributes[0].reason, None);
    assert_eq!(
        profile.attributes[0].meaning.as_deref(),
        Some("col:raw.events.order_id")
    );
}
