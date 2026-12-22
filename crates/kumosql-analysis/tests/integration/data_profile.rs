use std::collections::BTreeMap;

use kumosql_analysis::data_profile::*;
use kumosql_analysis::reconcile::SchemaExecutor;
use kumosql_pipeline::SchemaFile;

fn options() -> ProfileOptions {
    ProfileOptions {
        generated_at: Some("2026-01-01T00:00:00Z".into()),
        ..ProfileOptions::default()
    }
}

fn csv_executor(dir: &std::path::Path) -> LocalExecutor {
    let path = dir.join("orders.csv");
    std::fs::write(
        &path,
        "id,status,amount,day,note\n1,paid,10.5,2024-01-01,\n2,paid,20,2024-01-02,x\n3,open,,2024-01-03,\n4,paid,5.25,2024-01-03,\n",
    )
    .unwrap();
    let mut executor = LocalExecutor::new();
    executor.load_file("orders", &path).unwrap();
    executor
}

fn column<'a>(p: &'a DataProfile, name: &str) -> &'a ColumnProfile {
    p.columns.iter().find(|c| c.name == name).unwrap()
}

#[test]
fn profiles_a_csv_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut executor = csv_executor(dir.path());
    let profile = profile_table("orders", &mut executor, &options()).unwrap();
    assert_eq!(profile.row_count, 4);
    let id = column(&profile, "id");
    assert_eq!(id.kind, "numeric");
    assert_eq!(id.distinct, Some(4));
    assert!(id.flags.contains(&"unique".to_string()));
    assert!(
        id.top_values.is_empty(),
        "a unique column has no most common value"
    );
    let status = column(&profile, "status");
    assert_eq!(status.kind, "string");
    assert_eq!(status.distinct, Some(2));
    assert_eq!(status.top_values[0].value, "paid");
    assert_eq!(status.top_values[0].count, 3);
    assert_eq!(status.top_values[0].fraction, Some(0.75));
    let amount = column(&profile, "amount");
    assert_eq!(amount.null_count, 1);
    assert_eq!(amount.null_fraction, Some(0.25));
    assert_eq!(amount.min, serde_json::json!(5.25));
    assert!(amount.mean.is_some());
    let day = column(&profile, "day");
    assert_eq!(day.kind, "temporal");
    assert_eq!(day.min, serde_json::json!("2024-01-01"));
    let note = column(&profile, "note");
    assert_eq!(note.non_null, 1);
    assert!(note.flags.contains(&"constant".to_string()));
    let back = DataProfile::from_json(&profile.to_json()).unwrap();
    assert_eq!(back, profile);
}

#[test]
fn inline_text_matches_files_including_inference_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let csv = "id,qty,active,note\n1,2,true,\"a,b\"\n2,,false,\n";
    let array =
        r#"[{"id":1,"qty":2,"active":true,"note":"a,b"},{"id":2,"qty":null,"active":false}]"#;
    let lines = r#"{"id":1,"qty":2,"active":true,"note":"a,b"}

{"id":2,"active":false}"#;
    for (extension, format, text) in [
        ("csv", Format::Csv, csv),
        ("txt", Format::Csv, csv),
        (
            "tsv",
            Format::Tsv,
            "id\tqty\tactive\tnote\n1\t2\ttrue\ta,b\n2\t\tfalse\t\n",
        ),
        ("json", Format::Json, array),
        ("jsonl", Format::JsonLines, lines),
        ("ndjson", Format::JsonLines, lines),
        ("JSON", Format::JsonLines, lines),
        ("JSONL", Format::Json, array),
    ] {
        let mut inline = LocalExecutor::new();
        inline.load_text("items", text, format).unwrap();
        let profile = profile_table("items", &mut inline, &options()).unwrap();
        assert_eq!(profile.row_count, 2);
        assert_eq!(column(&profile, "id").distinct, Some(2));
        assert_eq!(column(&profile, "qty").r#type, "INT64");
        assert_eq!(column(&profile, "qty").null_count, 1);
        assert_eq!(column(&profile, "active").r#type, "BOOL");
        assert_eq!(column(&profile, "note").top_values[0].value, "a,b");
        assert_eq!(column(&profile, "note").null_count, 1);

        let path = dir.path().join(format!("items.{extension}"));
        std::fs::write(&path, text).unwrap();
        let mut file = LocalExecutor::new();
        file.load_file("items", &path).unwrap();
        assert_eq!(
            profile,
            profile_table("items", &mut file, &options()).unwrap()
        );
    }
}

#[test]
fn malformed_text_matches_file_errors_without_exposing_or_replacing_data() {
    let dir = tempfile::tempdir().unwrap();
    let mut executor = LocalExecutor::new();
    executor
        .load_text("items", "id,qty\n1,2\n2,3\n", Format::Csv)
        .unwrap();
    for (extension, format, text) in [
        ("json", Format::Json, r#"[{"id":1},"private-marker"]"#),
        ("jsonl", Format::JsonLines, "{}\n\n\"private-marker\""),
        ("ndjson", Format::JsonLines, "{\"id\":\"private-marker\""),
    ] {
        let path = dir.path().join(format!("items.{extension}"));
        std::fs::write(&path, text).unwrap();
        let error = executor.load_text("items", text, format).unwrap_err();
        assert_eq!(error, executor.load_file("items", &path).unwrap_err());
        assert!(!error.to_string().contains("private-marker"));
        assert!(error.to_string().contains("line"));
    }
    assert!(executor.load_text("items", "{}", Format::Json).is_err());
    assert!(executor
        .load_text("items", "[{}]", Format::JsonLines)
        .is_err());
    assert_eq!(
        profile_table("items", &mut executor, &options())
            .unwrap()
            .row_count,
        2
    );
}

#[test]
fn profiles_tsv_and_nested_json() {
    let dir = tempfile::tempdir().unwrap();
    let tsv = dir.path().join("t.tsv");
    std::fs::write(&tsv, "a\tb\n1\tx\n2\ty\n").unwrap();
    let json = dir.path().join("events.json");
    std::fs::write(
        &json,
        r#"[{"id": 1, "user": {"city": "Oslo", "age": 30}, "tags": ["a", "b"]},
            {"id": 2, "user": {"city": "Rome", "age": null}, "tags": []},
            {"id": 3, "user": {"city": "Oslo", "age": 41}, "tags": ["a"]}]"#,
    )
    .unwrap();
    let mut executor = LocalExecutor::new();
    executor.load_file("t", &tsv).unwrap();
    executor.load_file("events", &json).unwrap();
    let t = profile_table("t", &mut executor, &options()).unwrap();
    assert_eq!(t.row_count, 2);
    let events = profile_table("events", &mut executor, &options()).unwrap();
    assert_eq!(events.row_count, 3);
    let city = column(&events, "user.city");
    assert_eq!(city.distinct, Some(2));
    let age = column(&events, "user.age");
    assert_eq!(age.null_count, 1);
    let tags = column(&events, "tags");
    assert_eq!(tags.kind, "array");
    assert_eq!(tags.non_null, 2);
    assert_eq!(tags.max_length, Some(2));
    let elements = column(&events, "tags[]");
    assert_eq!(elements.unit, "elements");
    assert_eq!(elements.non_null, 3);
    assert!(events.notes.iter().any(|n| n.contains("array elements")));
}

#[test]
fn every_generated_query_is_read_only_and_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let executor = csv_executor(dir.path());
    let filtered = ProfileOptions {
        row_filter: Some("status = 'paid'".into()),
        sample_percent: Some(50.0),
        chunk_size: 2,
        ..options()
    };
    let queries = profile_queries("orders", &executor, &filtered).unwrap();
    assert!(queries.len() >= 4);
    for q in &queries {
        kumosql_sql::validate_readonly_query(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        assert!(q.len() <= kumosql_sql::validation::MAX_READONLY_QUERY_CHARS);
    }
    assert!(
        queries[0].contains("TABLESAMPLE SYSTEM (50 PERCENT)")
            && queries[0].contains("WHERE (status = 'paid')")
    );
    for bad in ["1; DROP TABLE x", "a IN (SELECT 1)", "(("] {
        let o = ProfileOptions {
            row_filter: Some(bad.into()),
            ..options()
        };
        assert!(profile_queries("orders", &executor, &o).is_err(), "{bad}");
    }
    let o = ProfileOptions {
        sample_percent: Some(0.0),
        ..options()
    };
    assert!(profile_queries("orders", &executor, &o).is_err());
}

#[test]
fn a_schema_file_gives_the_queries_of_a_warehouse_table() {
    let schema = SchemaFile::parse(
        "table_schema,table_name,column_name,data_type\n\
         Shop,Events,id,INT64\n\
         Shop,Events,tags,ARRAY<STRING>\n\
         Shop,Events,items,\"ARRAY<STRUCT<sku STRING, qty INT64>>\"\n\
         Shop,Events,place,STRUCT<city STRING>\n",
        "schema",
    )
    .unwrap();
    let mut executor = SchemaExecutor::new(&schema);
    let plan = profile_plan("Shop.Events", &executor, &options()).unwrap();
    let kinds: Vec<(&str, &str)> = plan
        .items
        .iter()
        .map(|i| (i.name.as_str(), i.kind.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("id", "numeric"),
            ("tags", "array"),
            ("tags[]", "string"),
            ("items", "array"),
            ("items[]", "other"),
            ("items[].sku", "string"),
            ("items[].qty", "numeric"),
            ("place", "other"),
            ("place.city", "string"),
        ]
    );
    // BigQuery table names are case-sensitive
    assert!(plan.queries[0].sql.contains("FROM `Shop.Events`"));
    let sql = profile_queries("Shop.Events", &executor, &options()).unwrap();
    assert_eq!(
        sql,
        plan.queries
            .iter()
            .map(|q| q.sql.clone())
            .collect::<Vec<_>>()
    );
    assert!(Executor::run(&mut executor, &sql[0]).is_err());

    // the same queries run on local rows, apart from BigQuery's own quantiles
    let mut local = LocalExecutor::new();
    local
        .load_text(
            "Shop.Events",
            r#"[{"id": 1, "tags": ["a", "b"], "items": [{"sku": "x", "qty": 2}], "place": {"city": "Oslo"}},
                {"id": 2, "tags": ["a"], "items": [{"sku": "y", "qty": 5}], "place": {"city": null}}]"#,
            Format::Json,
        )
        .unwrap();
    let mut figures = BTreeMap::new();
    let mut common = Vec::new();
    for query in &plan.queries {
        if query.sql.contains("APPROX_QUANTILES") {
            continue;
        }
        let rows = local.run(&query.sql).unwrap();
        match query.kind {
            ProfileQueryKind::Statistics => figures.extend(rows.into_iter().next().unwrap()),
            ProfileQueryKind::CommonValues => common.extend(rows),
        }
    }
    assert_eq!((&figures["c2_n"], &figures["c2_d"]), (&3.into(), &2.into()));
    let first = |column: &str| {
        let row = common.iter().find(|row| row["kumo_col"] == column).unwrap();
        (row["kumo_v"].clone(), row["kumo_n"].clone())
    };
    assert_eq!(first("2"), ("a".into(), 2.into()));
    assert_eq!(first("8"), ("Oslo".into(), 1.into()));
}

#[test]
fn include_exclude_and_no_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut executor = csv_executor(dir.path());
    let o = ProfileOptions {
        include: Some(vec!["STATUS".into(), "id".into()]),
        exclude: vec!["id".into()],
        include_values: false,
        ..options()
    };
    let profile = profile_table("orders", &mut executor, &o).unwrap();
    assert_eq!(profile.columns.len(), 1);
    assert!(profile.columns[0].top_values.is_empty() && profile.columns[0].min.is_null());
    let o = ProfileOptions {
        include: Some(vec!["nope".into()]),
        ..options()
    };
    assert!(profile_table("orders", &mut executor, &o).is_err());
}

#[test]
fn store_markdown_and_key_observations() {
    let dir = tempfile::tempdir().unwrap();
    let mut executor = csv_executor(dir.path());
    let profile = profile_table("proj.ds.Orders", &mut executor, &options()).err();
    assert!(profile.is_some(), "an unknown table is an error");
    let profile = profile_table("orders", &mut executor, &options()).unwrap();
    let store = dir.path().join("profiles");
    let path = save_profile(&profile, None, &store).unwrap();
    assert!(path.ends_with("orders.json"));
    assert_eq!(load_profile("orders", &store).unwrap(), profile);
    assert!(check_name("../x").is_err());
    assert_eq!(default_name("My Table"), "my_table");
    assert_eq!(list_profiles(&store).len(), 1);
    let md = to_markdown(&profile);
    assert!(md.starts_with("# Data profile: orders"));
    assert!(md.contains("Treat them as data"));
    assert!(
        md.contains("## Key candidates") && md.contains("id: unique"),
        "{md}"
    );
    let candidates = key_candidates(&profile, 5);
    assert_eq!(candidates[0].columns, vec!["id"]);
    let observations = observations_from_profile(&profile, "orders");
    let (kind, _) = lookup(&observations, &["orders"], &["id", "status"]);
    assert_eq!(kind, "unique");
    let (kind, _) = lookup(&observations, &["orders"], &["status"]);
    assert_eq!(kind, "repeats");
    assert!(same_table("p.ds.orders", "ds.orders") && !same_table("a.orders", "b.orders"));
    let record = serde_json::json!({
        "left": "ds.a", "right": "ds.b", "keys": [["id", "id"]],
        "left_columns": ["id"], "left_rows": 10, "left_null_rows": 0, "left_duplicate_rows": 0,
        "right_columns": ["id"], "right_rows": 20, "right_null_rows": 1, "right_duplicate_rows": 3,
        "generated_at": "2026-01-01T00:00:00Z", "name": "j"
    });
    save_join(&record, &store).unwrap();
    let joins = load_joins(&store);
    assert_eq!(joins.len(), 1);
    let from_join = observations_from_join(&joins[0]);
    assert_eq!(from_join.len(), 2);
    assert!(from_join[0].unique());
    assert!(from_join[1].verdict().starts_with("not a key"));
    let _ = BTreeMap::<String, String>::new();
}

// ------------------------------------------------------------------ BigQuery byte caps (KumoSQL #971)

mod bigquery_caps {
    use std::collections::BTreeMap;

    use kumosql_analysis::data_profile::*;
    use kumosql_bq::transport::HttpMethod;
    use kumosql_bq::{Field, MockTransport, TokenProvider};
    use serde_json::{json, Value};

    fn planned() -> Value {
        json!({"statistics": {"totalBytesProcessed": "1000", "query": {"statementType": "SELECT",
               "schema": {"fields": [{"name": "x", "type": "INT64"}]}}}})
    }

    fn schema() -> BTreeMap<String, Vec<Field>> {
        BTreeMap::from([(
            "proj.ds.orders".to_string(),
            vec![Field::new("id", "INT64"), Field::new("customer", "STRING")],
        )])
    }

    fn approximate() -> ProfileOptions {
        ProfileOptions {
            approximate: true,
            generated_at: Some("2026-11-28T00:00:00Z".into()),
            ..ProfileOptions::default()
        }
    }

    /// The three forms a real refusal over `maximumBytesBilled` takes: BigQuery's reason with its
    /// usual message, the reason with any message, and the message alone.
    fn refusals() -> Vec<Value> {
        vec![
            json!({"error": {"message": "Query exceeded limit for bytes billed: 10000000.",
                             "errors": [{"reason": "bytesBilledLimitExceeded"}]}}),
            json!({"error": {"message": "Custom limit error",
                             "errors": [{"reason": "bytesBilledLimitExceeded"}]}}),
            json!({"error": {"message": "Query exceeded limit for bytes billed: 10000000."}}),
        ]
    }

    fn sent(mock: &MockTransport) -> Vec<String> {
        mock.requests_to("/queries")
            .iter()
            .map(|r| {
                r.body.as_ref().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn a_real_bytes_billed_limit_refusal_stops_without_retrying() {
        let token: String = "test-token".into();
        let token: &dyn TokenProvider = &token;
        for refusal in refusals() {
            // every query is refused: the first refusal ends the profile, nothing is retried
            let mock = MockTransport::new();
            mock.on(HttpMethod::Post, "/jobs", 200, planned());
            mock.on(HttpMethod::Post, "/queries", 400, refusal.clone());
            let mut executor =
                BigQueryExecutor::new("bill-proj", &mock, token, 50_000_000, schema());
            let error = profile_table("proj.ds.orders", &mut executor, &approximate()).unwrap_err();
            assert!(
                matches!(error, ProfileError::ByteCapExceeded(_)),
                "{refusal}: {error:?}"
            );
            assert_eq!(
                sent(&mock).len(),
                1,
                "{refusal}: never retried after a byte-cap refusal"
            );

            // an earlier error that is not a cap splits the chunk into single columns; the first
            // of them refused over the cap is not retried exact, and the next is never sent
            let mock = MockTransport::new();
            mock.on(HttpMethod::Post, "/jobs", 200, planned());
            let cap = refusal.clone();
            mock.set_handler(move |request| {
                if !request.path().ends_with("/queries") {
                    return None;
                }
                let sql = request.body.as_ref()?["query"].as_str()?.to_string();
                let body = if sql.contains("`id`") && sql.contains("`customer`") {
                    json!({"error": {"message": "unsupported expression", "errors": [{"reason": "invalidQuery"}]}})
                } else {
                    cap.clone()
                };
                Some(Ok(kumosql_bq::transport::HttpResponse::new(400, body)))
            });
            let mut executor =
                BigQueryExecutor::new("bill-proj", &mock, token, 50_000_000, schema());
            let error = profile_table("proj.ds.orders", &mut executor, &approximate()).unwrap_err();
            assert!(
                matches!(error, ProfileError::ByteCapExceeded(_)),
                "{refusal}: {error:?}"
            );
            let queries = sent(&mock);
            assert_eq!(queries.len(), 2, "{refusal}: {queries:#?}");
            assert!(queries[0].contains("`customer`") && !queries[1].contains("`customer`"));
        }
    }

    #[test]
    fn another_refusal_is_still_retried_column_by_column() {
        let token: String = "test-token".into();
        let token: &dyn TokenProvider = &token;
        let mock = MockTransport::new();
        mock.on(HttpMethod::Post, "/jobs", 200, planned());
        mock.on(
            HttpMethod::Post,
            "/queries",
            400,
            json!({"error": {"message": "Capacity planning: unsupported expression",
                             "errors": [{"reason": "invalidQuery"}]}}),
        );
        let mut executor = BigQueryExecutor::new("bill-proj", &mock, token, 50_000_000, schema());
        let error = profile_table("proj.ds.orders", &mut executor, &approximate()).unwrap_err();
        assert!(matches!(error, ProfileError::Invalid(_)), "{error:?}");
        // the chunk, then each column approximate and exact, then the row count alone
        assert_eq!(sent(&mock).len(), 6, "{:#?}", sent(&mock));
    }

    #[test]
    fn the_byte_cap_must_be_above_zero() {
        let token: String = "test-token".into();
        let token: &dyn TokenProvider = &token;
        let mock = MockTransport::new();
        let mut executor = BigQueryExecutor::new("bill-proj", &mock, token, 0, schema());
        let error = executor.check_cap().unwrap_err();
        assert!(error.to_string().contains("above 0"), "{error}");
        let error = profile_table("proj.ds.orders", &mut executor, &approximate()).unwrap_err();
        assert!(
            matches!(&error, ProfileError::Invalid(m) if m.contains("above 0")),
            "{error:?}"
        );
        assert_eq!(mock.request_count(), 0, "nothing is sent under a cap of 0");
        assert!(
            BigQueryExecutor::new("bill-proj", &mock, token, 1, schema())
                .check_cap()
                .is_ok()
        );
    }
}
