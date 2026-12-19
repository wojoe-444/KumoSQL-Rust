use kumosql_analysis::data_profile::{ColumnProfile, DataProfile, TopValue};
use kumosql_analysis::value_containment::*;
use serde_json::json;

fn column(name: &str, ty: &str, kind: &str) -> ColumnProfile {
    serde_json::from_value(json!({
        "name": name, "type": ty, "kind": kind,
        "non_null": 10, "null_count": 0, "null_fraction": 0.0
    }))
    .unwrap()
}

fn with_values(mut c: ColumnProfile, values: &[&str], complete: bool) -> ColumnProfile {
    c.values = Some(values.iter().map(|v| v.to_string()).collect());
    c.values_complete = complete;
    c.distinct = Some(values.len() as u64);
    c
}

fn with_top(mut c: ColumnProfile, values: &[&str], distinct: u64) -> ColumnProfile {
    c.top_values = values
        .iter()
        .map(|v| TopValue {
            value: v.to_string(),
            count: 1,
            fraction: None,
        })
        .collect();
    c.distinct = Some(distinct);
    c
}

fn profile(table: &str, columns: Vec<ColumnProfile>) -> DataProfile {
    serde_json::from_value(json!({
        "version": 1, "table": table, "dialect": "bigquery", "generated_at": "2026-01-01T00:00:00Z",
        "row_count": 10, "sample_percent": null, "row_filter": null, "approximate_distinct": false,
        "estimated_bytes": null, "bytes_billed": null, "notes": [], "skipped": [],
        "columns": columns,
    }))
    .unwrap()
}

#[test]
fn contained_when_both_sets_are_complete() {
    let a = with_values(column("region", "STRING", "string"), &["EU", "US"], true);
    let b = with_values(
        column("code", "STRING", "string"),
        &["APAC", "EU", "US"],
        true,
    );
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Contained, "{c:?}");
    assert_eq!(c.a_values, Some(2));
    assert_eq!(c.b_values, Some(3));
    assert!(c.missing_examples.is_empty());
    assert_eq!(c.comparison, "text");
}

#[test]
fn not_contained_with_missing_examples() {
    let a = with_values(
        column("region", "STRING", "string"),
        &["EU", "LATAM", "US"],
        true,
    );
    let b = with_values(column("code", "STRING", "string"), &["EU", "US"], true);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::NotContained);
    assert_eq!(c.missing_examples, vec!["LATAM"]);
    // strings compare exactly: case matters
    let a = with_values(column("region", "STRING", "string"), &["eu"], true);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::NotContained);
}

#[test]
fn a_top_value_absent_from_a_complete_b_proves_not_contained() {
    // A's set is incomplete, but LATAM is known to occur in A and B's set is complete.
    let a = with_top(column("region", "STRING", "string"), &["EU", "LATAM"], 40);
    let b = with_values(column("code", "STRING", "string"), &["EU", "US"], true);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::NotContained);
    assert_eq!(c.missing_examples, vec!["LATAM"]);
}

#[test]
fn more_distinct_values_than_b_proves_not_contained() {
    let a = with_top(column("region", "STRING", "string"), &["EU"], 5);
    let b = with_values(column("code", "STRING", "string"), &["EU", "US"], true);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::NotContained);
    assert!(c.reason.contains("5 distinct"), "{}", c.reason);
    assert!(c.missing_examples.is_empty());
    // an approximate distinct count proves nothing
    let pa = profile("ds.sales", vec![a.clone()]);
    let mut pa_approx = pa.clone();
    pa_approx.approximate_distinct = true;
    let pb = profile("ds.regions", vec![b.clone()]);
    let c = check_profile_containment(&pa_approx, &pa_approx.columns[0], &pb, &pb.columns[0]);
    assert_eq!(c.status, ContainmentStatus::Unknown);
}

#[test]
fn unknown_when_a_set_is_incomplete_and_nothing_is_proved() {
    // B incomplete: top values never prove a value is missing
    let a = with_values(column("region", "STRING", "string"), &["EU", "LATAM"], true);
    let b = with_top(column("code", "STRING", "string"), &["EU", "US"], 300);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Unknown);
    assert!(c.reason.contains("not complete"), "{}", c.reason);
    // both incomplete
    let a = with_top(column("region", "STRING", "string"), &["EU"], 3);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Unknown);
    // A incomplete, B complete, the known values of A all in B, counts consistent
    let b = with_values(
        column("code", "STRING", "string"),
        &["EU", "US", "APAC"],
        true,
    );
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Unknown);
}

#[test]
fn a_complete_set_inside_b_known_values_is_contained() {
    let a = with_values(column("region", "STRING", "string"), &["EU"], true);
    let b = with_top(column("code", "STRING", "string"), &["EU", "US"], 300);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Contained, "{c:?}");
}

#[test]
fn nulls_do_not_count_and_are_reported() {
    let mut a = with_values(column("region", "STRING", "string"), &["EU"], true);
    a.null_count = 4;
    let b = with_values(column("code", "STRING", "string"), &["EU"], true);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Contained);
    assert_eq!(c.nulls_in_a, 4);
}

#[test]
fn numbers_compare_by_value_and_kinds_must_match() {
    let a = with_values(column("region_id", "INT64", "numeric"), &["1", "2"], true);
    let b = with_values(
        column("id", "NUMERIC", "numeric"),
        &["1.0", "2.00", "3"],
        true,
    );
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Contained, "{c:?}");
    assert_eq!(c.comparison, "number");
    let s = with_values(column("id", "STRING", "string"), &["1", "2"], true);
    let c = check_containment(&a, &s);
    assert_eq!(c.status, ContainmentStatus::Unknown);
    assert!(c.reason.contains("cast"), "{}", c.reason);
}

#[test]
fn profile_context_reads_complete_sets_from_top_values() {
    // every distinct value is a top value, on an exact unsampled profile: complete
    let a = with_top(column("region", "STRING", "string"), &["EU", "US"], 2);
    let b = with_top(column("code", "STRING", "string"), &["EU", "US", "APAC"], 3);
    let pa = profile("proj.ds.sales", vec![a]);
    let pb = profile("proj.ds.regions", vec![b]);
    let c = check_profile_containment(&pa, &pa.columns[0], &pb, &pb.columns[0]);
    assert_eq!(c.status, ContainmentStatus::Contained, "{c:?}");
    // the same columns alone: top values are never a complete set
    let c = check_containment(&pa.columns[0], &pb.columns[0]);
    assert_eq!(c.status, ContainmentStatus::Unknown);
    // a sampled profile is not complete either: a sample may miss values of A
    let mut sampled = pa.clone();
    sampled.sample_percent = Some(10.0);
    let c = check_profile_containment(&sampled, &sampled.columns[0], &pb, &pb.columns[0]);
    assert_eq!(c.status, ContainmentStatus::Unknown);
    // while a sampled B still shows values that occur in it
    let mut sampled_b = pb.clone();
    sampled_b.sample_percent = Some(10.0);
    let c = check_profile_containment(&pa, &pa.columns[0], &sampled_b, &sampled_b.columns[0]);
    assert_eq!(c.status, ContainmentStatus::Contained);
}

#[test]
fn file_helper_with_selectors_and_old_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let sales = profile(
        "proj.ds.sales",
        vec![with_values(
            column("region", "STRING", "string"),
            &["EU", "XX"],
            true,
        )],
    );
    let regions = profile(
        "proj.ds.regions",
        vec![with_values(
            column("code", "STRING", "string"),
            &["EU", "US"],
            true,
        )],
    );
    let path = dir.path().join("profiles.json");
    std::fs::write(
        &path,
        serde_json::to_string(&json!([sales.to_json(), regions.to_json()])).unwrap(),
    )
    .unwrap();
    let c = check_containment_file(&path, "sales.region", "ds.regions.code").unwrap();
    assert_eq!(c.status, ContainmentStatus::NotContained);
    assert_eq!(c.missing_examples, vec!["XX"]);
    assert!(check_containment_file(&path, "sales.nope", "regions.code").is_err());

    // a folder of saved profiles, one written before value sets existed (no new fields)
    let folder = dir.path().join("saved");
    std::fs::create_dir(&folder).unwrap();
    let mut old = regions.to_json();
    let col = old["columns"][0].as_object_mut().unwrap();
    col.remove("values");
    col.remove("values_complete");
    std::fs::write(folder.join("regions.json"), old.to_string()).unwrap();
    std::fs::write(folder.join("sales.json"), sales.to_json().to_string()).unwrap();
    let profiles = load_profiles(&folder).unwrap();
    assert_eq!(profiles.len(), 2);
    assert!(profiles.iter().all(|p| p.columns.len() == 1));
    let c = check_containment_in(&profiles, "sales.region", "regions.code").unwrap();
    assert_eq!(c.status, ContainmentStatus::Unknown);
}

#[test]
fn values_read_numbers_by_hand_and_serialize_only_when_set() {
    let c: ColumnProfile = serde_json::from_value(json!({
        "name": "id", "type": "INT64", "kind": "numeric", "non_null": 2, "null_count": 0,
        "null_fraction": 0.0, "values": [1, 2.5, null], "values_complete": true
    }))
    .unwrap();
    assert_eq!(
        c.values.as_deref(),
        Some(&["1".to_string(), "2.5".to_string()][..])
    );
    let plain = column("x", "STRING", "string");
    let text = serde_json::to_value(&plain).unwrap();
    assert!(text.get("values").is_none());
    assert!(text.get("values_complete").is_none());
}

#[test]
fn local_profiles_record_complete_value_sets() {
    use kumosql_analysis::data_profile::{profile_table, LocalExecutor, ProfileOptions};
    let dir = tempfile::tempdir().unwrap();
    let sales = dir.path().join("sales.csv");
    std::fs::write(&sales, "region\nEU\nEU\nUS\n\n").unwrap();
    let regions = dir.path().join("regions.csv");
    std::fs::write(&regions, "code\nEU\nUS\nAPAC\n").unwrap();
    let mut ex = LocalExecutor::new();
    ex.load_file("sales", &sales).unwrap();
    ex.load_file("regions", &regions).unwrap();
    let options = ProfileOptions::default();
    let ps = profile_table("sales", &mut ex, &options).unwrap();
    let pr = profile_table("regions", &mut ex, &options).unwrap();
    let region = &ps.columns[0];
    assert!(region.values_complete, "{region:?}");
    assert_eq!(
        region.values.as_deref(),
        Some(&["EU".to_string(), "US".to_string()][..])
    );
    // a unique key column keeps no most common values, but its value set is kept
    let code = &pr.columns[0];
    assert!(code.top_values.is_empty());
    assert!(code.values_complete);
    let c = check_profile_containment(&ps, region, &pr, code);
    assert_eq!(c.status, ContainmentStatus::Contained, "{c:?}");
    let back = DataProfile::from_json(&ps.to_json()).unwrap();
    assert_eq!(back, ps);
}

#[test]
fn a_complete_list_with_a_shortened_value_is_not_complete() {
    // a value over the profile's text limit that ends in an ellipsis may have been cut: the list
    // no longer shows the column's whole value set
    let long = format!("{}…", "x".repeat(250));
    let a = with_values(
        column("region", "STRING", "string"),
        &["EU", long.as_str()],
        true,
    );
    let b = with_values(column("code", "STRING", "string"), &["EU", "US"], true);
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Unknown, "{c:?}");
    let full = "x".repeat(260);
    let a = with_values(
        column("region", "STRING", "string"),
        &["EU", full.as_str()],
        true,
    );
    let b = with_values(
        column("code", "STRING", "string"),
        &["EU", long.as_str()],
        true,
    );
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Unknown, "{c:?}");
}

#[test]
fn temporal_values_of_an_unknown_type_are_not_compared() {
    let a = with_values(column("day", "", "temporal"), &["2024-01-01"], true);
    let b = with_values(
        column("ts", "TIMESTAMP", "temporal"),
        &["2024-01-01 00:00:00+00"],
        true,
    );
    let c = check_containment(&a, &b);
    assert_eq!(c.status, ContainmentStatus::Unknown, "{c:?}");
    assert_eq!(c.comparison, "none");
}
