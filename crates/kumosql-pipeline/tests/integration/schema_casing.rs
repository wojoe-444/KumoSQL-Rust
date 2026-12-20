//! A schema file that spells a column differently from a `CREATE TABLE` in the SQL adds no second
//! column: BigQuery column names are case-insensitive.

use kumosql_pipeline::{Pipeline, SchemaFile};

#[test]
fn a_schema_column_and_a_ddl_column_that_differ_in_case_are_one_column() {
    let schema = SchemaFile::parse(
        r#"{"raw.events": {"fields": [
            {"name": "UserId", "type": "INT64"},
            {"name": "Amount", "type": "INT64"},
            {"name": "Extra", "type": "STRING"}
        ]}}"#,
        "schema.json",
    )
    .unwrap();
    let pipeline = Pipeline::from_sql_with_schema(
        "CREATE TABLE raw.events (userid INT64, amount INT64);
         CREATE TABLE stg.out AS SELECT USERID, amount FROM raw.events;",
        Some(&schema),
    );
    let columns: Vec<&String> = pipeline.source_schema["raw.events"].keys().collect();
    // the spelling the first source gave stays; the schema adds only the column it alone has
    assert_eq!(columns, ["userid", "amount", "Extra"]);
}
