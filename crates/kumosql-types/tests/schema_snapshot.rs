use std::io::Write;

use kumosql_types::schema_snapshot::AgeSource;
use kumosql_types::{
    check_schema_snapshot, infer_query, load_schema_snapshot, parse_schema_snapshot, GType,
    SnapshotFormat,
};

const CSV: &str = r#"table_catalog,table_schema,table_name,column_name,data_type,is_nullable,ordinal_position,is_partitioning_column,clustering_ordinal_position,exported_at
my-project,sales,orders,placed_at,TIMESTAMP,YES,2,YES,NULL,2026-11-20T10:00:00Z
my-project,sales,orders,order_id,INT64,NO,1,NO,1,2026-11-21T10:00:00Z
my-project,sales,orders,lines,"ARRAY<STRUCT<sku STRING, qty INT64>>",NO,3,NO,,2026-11-21T09:00:00Z
my-project,sales,customers,customer_id,STRING,NO,1,NO,1,
my-project,sales,customers,customer_id,STRING,NO,1,NO,1,
my-project,sales,customers,tier,,YES,2,NO,,
my-project,ops,orders,order_id,STRING,YES,1,NO,,
"#;

#[test]
fn reads_information_schema_csv() {
    let s = parse_schema_snapshot(CSV, None, "test", None).unwrap();
    assert_eq!(s.len(), 3);
    let keys: Vec<&String> = s.tables().keys().collect();
    assert_eq!(
        keys,
        [
            "my-project.ops.orders",
            "my-project.sales.customers",
            "my-project.sales.orders"
        ]
    );
    let orders = s.columns_of("my-project.sales.orders").unwrap();
    let names: Vec<&str> = orders.iter().map(|c| c.column.as_str()).collect();
    assert_eq!(
        names,
        ["order_id", "placed_at", "lines"],
        "ordered by ordinal_position"
    );
    assert_eq!(orders[0].is_nullable, Some(false));
    assert_eq!(orders[1].is_nullable, Some(true));
    assert_eq!(orders[1].is_partitioning, Some(true));
    assert_eq!(orders[0].clustering_position, Some(1));
    assert_eq!(orders[1].clustering_position, None);
    assert_eq!(
        orders[2].gtype().unwrap().to_sql_string(),
        "ARRAY<STRUCT<sku STRING, qty INT64>>"
    );
    assert_eq!(orders[0].table_name(), "my-project.sales.orders");
    assert!(s.has_partitioning && s.has_clustering);
    // a repeated column and a row without a type are skipped
    assert_eq!(s.skipped, 2);
    assert_eq!(s.columns_of("customers").unwrap().len(), 1);
}

#[test]
fn lookups_refuse_ambiguous_bare_names() {
    let s = parse_schema_snapshot(CSV, None, "test", None).unwrap();
    assert!(
        s.columns_of("orders").is_none(),
        "orders is in two datasets"
    );
    assert!(s.columns_of("sales.orders").is_some());
    assert!(s.columns_of("`my-project.sales.orders`").is_some());
    assert!(s.columns_of("MY-PROJECT.SALES.ORDERS").is_some());
    assert!(s.columns_of("customers").is_some());
    assert!(s.columns_of("nope").is_none());
    let types = s.types_of("sales.orders").unwrap();
    assert_eq!(types.get("order_id").map(String::as_str), Some("INT64"));
    assert_eq!(
        s.column_is_nullable("sales.orders", "ORDER_ID"),
        Some(false)
    );
    assert_eq!(s.column_is_nullable("ops.orders", "order_id"), Some(true));
    assert_eq!(s.column_is_nullable("sales.orders", "missing"), None);
}

#[test]
fn snapshot_analysis_warns_and_strict_freshness_fails_closed() {
    let mut snapshot = parse_schema_snapshot(CSV, None, "test", None).unwrap();
    let at = snapshot.exported_at.unwrap();
    assert_eq!(snapshot.freshness_warning(at + 60.0, 60.0), None);
    assert!(snapshot.require_freshness(at + 60.0, 60.0).is_ok());
    let warning = snapshot.freshness_warning(at + 61.0, 60.0).unwrap();
    assert!(warning.contains("stale schema snapshot"));
    assert_eq!(
        snapshot.require_freshness(at + 61.0, 60.0).unwrap_err().0,
        warning
    );
    assert!(snapshot.columns_of("sales.orders").is_some());
    assert!(snapshot.columns_of("orders").is_none());
    assert!(snapshot.require_freshness(at - 1.0, 60.0).is_err());
    assert!(snapshot.require_freshness(at, f64::NAN).is_err());
    snapshot.exported_at = None;
    assert!(snapshot.require_freshness(at, 60.0).is_err());
    snapshot.modified_at = Some(at);
    assert!(snapshot.require_freshness(at, 60.0).is_ok());
}

#[test]
fn export_time_and_age() {
    let s = parse_schema_snapshot(CSV, None, "test", None).unwrap();
    // the latest export timestamp in the file
    let latest = 1_795_255_200.0; // 2026-11-21T10:00:00Z
    assert_eq!(s.exported_at, Some(latest));
    let age = s.age(latest + 3.0 * 86_400.0).unwrap();
    assert_eq!(age.source, AgeSource::Exported);
    assert_eq!(age.seconds, 3.0 * 86_400.0);
    assert_eq!(
        age.description,
        "3 days old (exported 2026-11-21T10:00:00Z)"
    );
    assert_eq!(s.is_stale(latest + 3.0 * 86_400.0, 86_400.0), Some(true));
    assert_eq!(s.is_stale(latest + 60.0, 86_400.0), Some(false));
    let epoch = parse_schema_snapshot(
        "table,column,type,snapshot_timestamp\nt,a,INT64,1700000000000\n",
        None,
        "ms",
        None,
    )
    .unwrap();
    assert_eq!(epoch.exported_at, Some(1_700_000_000.0));
    let none =
        parse_schema_snapshot("table,column,type\nt,a,INT64\n", None, "plain", None).unwrap();
    assert!(none.exported_at.is_none() && none.age(0.0).is_none());
}

#[test]
fn file_modification_time_is_the_fallback() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("columns.csv");
    std::fs::write(&path, "table_name,column_name,data_type\nt,a,INT64\n").unwrap();
    let s = load_schema_snapshot(&path, None).unwrap();
    assert!(s.exported_at.is_none());
    let (_, source) = s.timestamp().unwrap();
    assert_eq!(source, AgeSource::FileModified);
    let age = s.age_now().unwrap();
    assert!(age.seconds < 3600.0, "{age:?}");
    assert!(age.description.contains("file modified"));
}

#[test]
fn json_lines_and_json_arrays() {
    let lines = "{\"table_schema\": \"ds\", \"table_name\": \"t\", \"column_name\": \"a\", \"data_type\": \"INT64\", \"is_nullable\": \"NO\"}\n\n{\"TABLE_SCHEMA\": \"ds\", \"Table_Name\": \"t\", \"column_name\": \"b\", \"data_type\": \"STRING\", \"is_nullable\": true}\n";
    let s = parse_schema_snapshot(lines, None, "jsonl", None).unwrap();
    let cols = s.columns_of("t").unwrap();
    assert_eq!(cols.len(), 2);
    assert_eq!(cols[0].is_nullable, Some(false));
    assert_eq!(cols[1].is_nullable, Some(true));
    let array = r#"[{"table":"t","column":"a","type":"DATE","ordinal_position":2},{"table":"t","column":"b","type":"BOOL","ordinal_position":1}]"#;
    let s = parse_schema_snapshot(array, Some(SnapshotFormat::Json), "array", None).unwrap();
    let names: Vec<&str> = s
        .columns_of("t")
        .unwrap()
        .iter()
        .map(|c| c.column.as_str())
        .collect();
    assert_eq!(names, ["b", "a"]);
    assert!(parse_schema_snapshot("{not json}\n", None, "bad", None).is_err());
    assert!(parse_schema_snapshot("[1, 2]", None, "bad", None).is_err());
}

#[test]
fn tab_separated_and_byte_order_mark() {
    let tsv = "\u{feff}table_name\tcolumn_name\tdata_type\nt\ta\tFLOAT\n";
    let s = parse_schema_snapshot(tsv, None, "tsv", None).unwrap();
    assert_eq!(s.columns_of("t").unwrap()[0].gtype(), Some(GType::Float64));
}

#[test]
fn keep_filters_tables_while_reading() {
    let keep = |_: &str, schema: &str, _: &str| schema == "sales";
    let s = parse_schema_snapshot(CSV, None, "test", Some(&keep)).unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!(s.ignored, 1);
    assert!(
        s.columns_of("orders").is_some(),
        "only one orders table is kept"
    );
}

#[test]
fn unreadable_files_are_errors_with_the_accepted_shape() {
    let err = parse_schema_snapshot("", None, "empty", None).unwrap_err();
    assert!(err.0.contains("the file is empty"), "{err}");
    let err =
        parse_schema_snapshot("table_name,column_name\nt,a\n", None, "no type", None).unwrap_err();
    assert!(
        err.0.contains("no column for data_type") && err.0.contains("INFORMATION_SCHEMA.COLUMNS"),
        "{err}"
    );
    let err = parse_schema_snapshot(
        "table_name,column_name,data_type\n",
        None,
        "header only",
        None,
    )
    .unwrap_err();
    assert!(err.0.contains("no row has a table"), "{err}");
    let err = parse_schema_snapshot(
        "table_name,column_name,data_type\n,,\n",
        None,
        "blank",
        None,
    )
    .unwrap_err();
    assert!(err.0.contains("no row has a table"), "{err}");
    assert!(load_schema_snapshot("definitely/not/here.csv", None).is_err());
}

#[test]
fn check_reads_only_the_start() {
    let dir = tempfile::TempDir::new().unwrap();
    let good = dir.path().join("ok.csv");
    let mut f = std::fs::File::create(&good).unwrap();
    writeln!(f, "table_name,column_name,data_type").unwrap();
    for i in 0..500 {
        writeln!(f, "t{i},c,INT64").unwrap();
    }
    drop(f);
    assert!(check_schema_snapshot(&good, 10).is_ok());
    let bad = dir.path().join("bad.csv");
    std::fs::write(&bad, "name,kind\nx,y\n").unwrap();
    assert!(check_schema_snapshot(&bad, 10).is_err());
}

#[test]
fn converts_to_a_type_catalog() {
    let s = parse_schema_snapshot(CSV, None, "test", None).unwrap();
    let catalog = s.to_type_catalog();
    let r = infer_query(
        "SELECT order_id, l.sku FROM sales.orders, UNNEST(lines) AS l",
        &catalog,
    );
    let cols: Vec<String> = r
        .columns
        .unwrap()
        .iter()
        .map(|c| c.ty.as_ref().unwrap().to_sql_string())
        .collect();
    assert_eq!(cols, ["INT64", "STRING"]);
    assert_eq!(
        catalog.column_nullable("sales.orders", "order_id"),
        Some(false)
    );
    // an ambiguous bare name stays unknown in the catalog too
    let r = infer_query("SELECT order_id FROM orders", &catalog);
    assert!(r.columns.unwrap()[0].ty.is_none());
}

#[test]
fn reads_the_require_partition_filter_option() {
    let csv = "table_schema,table_name,column_name,data_type,is_partitioning_column,require_partition_filter\n\
               sales,events,day,DATE,YES,true\n\
               sales,events,user_id,INT64,NO,true\n\
               sales,plain,id,INT64,NO,\n";
    let s = parse_schema_snapshot(csv, None, "test", None).unwrap();
    let events = s.columns_of("sales.events").unwrap();
    assert!(events
        .iter()
        .all(|c| c.require_partition_filter == Some(true)));
    assert_eq!(events[0].is_partitioning, Some(true));
    let plain = s.columns_of("sales.plain").unwrap();
    assert_eq!(plain[0].require_partition_filter, None);
    let rows: Vec<(String, String, Option<bool>, Option<bool>)> = events
        .iter()
        .map(|c| {
            (
                c.column.clone(),
                c.data_type.clone(),
                c.is_partitioning,
                c.require_partition_filter,
            )
        })
        .collect();
    let (found, says) = kumosql_types::partition_pruning::snapshot_partitioning(&rows);
    assert!(says);
    let found = found.unwrap();
    assert_eq!(
        (found.column.as_str(), found.require_filter),
        ("day", Some(true))
    );
}
