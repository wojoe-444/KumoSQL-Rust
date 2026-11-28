use std::collections::BTreeMap;

use kumosql_analysis::data_profile::*;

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
