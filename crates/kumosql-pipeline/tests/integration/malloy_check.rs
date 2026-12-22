//! check-malloy (port of KumoSQL's test_malloy_check.py): structural Malloy problems, and keys,
//! joins, columns and ratio measures judged against the evidence held. Offline.

use std::collections::BTreeMap;

use kumosql_pipeline::malloy_check::{
    check, check_path, Evidence, Finding, Report, CONFIRMED, CONTRADICTED, UNCONFIRMED,
};
use kumosql_pipeline::{load_from_files, Pipeline};

fn run(model: &str, evidence: &Evidence<'_>) -> Report {
    check(
        &[("m.malloy".to_string(), model.to_string())],
        evidence,
        None,
    )
}

fn contradicted(report: &Report) -> Vec<&Finding> {
    report
        .findings
        .iter()
        .filter(|f| f.status == CONTRADICTED)
        .collect()
}

fn only<'r>(report: &'r Report, check: &str) -> Vec<&'r Finding> {
    report
        .findings
        .iter()
        .filter(|f| f.check == check)
        .collect()
}

const CUSTOMERS: &str =
    "source: customers is duckdb.table('wh.customers') extend { primary_key: id }\n";

#[test]
fn each_model_malloy_rejects_has_one_contradicted_structural_finding() {
    let rejected: Vec<(&str, String, usize)> = vec![
        ("join_without_key", "source: customers is duckdb.table('wh.customers')\nsource: orders is duckdb.table('wh.orders') extend { join_one: customers with customer_id }\n".into(), 2),
        ("join_without_key", "source: orders is duckdb.table('wh.orders') extend { join_one: c is duckdb.table('wh.customers') with customer_id }\n".into(), 1),
        ("join_many_with", format!("{CUSTOMERS}source: orders is duckdb.table('wh.orders') extend {{ join_many: customers with customer_id }}\n"), 2),
        ("undefined_source", format!("source: orders is duckdb.table('wh.orders') extend {{ join_one: customers with customer_id }}\n{CUSTOMERS}"), 1),
        ("join_cycle", "source: orders is duckdb.table('wh.orders') extend { primary_key: order_id\n  join_one: o2 is orders with order_id }\n".into(), 1),
        ("join_cycle", "source: a is a extend { dimension: x is 1 }\n".into(), 1),
        ("undefined_source", "source: child is nope extend { dimension: a is 1 }\n".into(), 1),
        ("undefined_source", "run: nope -> { group_by: status }\n".into(), 1),
        ("duplicate_name", format!("{CUSTOMERS}{CUSTOMERS}"), 2),
        ("duplicate_name", "source: orders is duckdb.table('wh.orders') extend { dimension: a is 1\n  dimension: a is 2 }\n".into(), 2),
        ("duplicate_name", "source: orders is duckdb.table('wh.orders') extend { dimension: a is 1\n  measure: a is count() }\n".into(), 2),
        ("duplicate_name", "source: orders is duckdb.table('wh.orders') extend { measure: v is count()\n  view: v is { aggregate: v } }\n".into(), 2),
        ("duplicate_name", format!("{CUSTOMERS}source: orders is duckdb.table('wh.orders') extend {{ dimension: customers is 1\n  join_one: customers with customer_id }}\n"), 3),
        ("duplicate_name", "source: base is duckdb.table('wh.orders') extend { dimension: a is 1 }\nsource: child is base extend { dimension: a is 2 }\n".into(), 2),
        ("undefined_field", "source: orders is duckdb.table('wh.orders') extend { measure: revenue is amount.sum()\n  view: v is { aggregate: revenu } }\n".into(), 2),
        ("undefined_field", "source: orders is duckdb.table('wh.orders') extend { measure: revenue is amount.sum()\n  view: v is { group_by: status; nest: nope } }\n".into(), 2),
        ("undefined_field", "source: orders is duckdb.table('wh.orders') extend { measure: revenue is amount.sum() }\nrun: orders -> nope\n".into(), 2),
        ("undefined_field", "source: orders is duckdb.table('wh.orders') extend { measure: revenue is amount.sum()\n  view: v1 is { aggregate: revenue }\n  view: v3 is nope + { limit: 3 } }\n".into(), 3),
        ("undefined_field", "source: orders is duckdb.table('wh.orders') extend { dimension: d is amount * 2\n  view: v is { aggregate: d } }\n".into(), 2),
    ];
    let none = Evidence::default();
    for (check, model, line) in rejected {
        let report = run(&model, &none);
        let found = contradicted(&report);
        assert_eq!(found.len(), 1, "{check}: {model}\n{found:#?}");
        assert_eq!(found[0].check, check, "{model}");
        assert_eq!(found[0].at, format!("m.malloy:{line}"), "{model}");
        assert!(
            found[0].why.starts_with("contradicted by the model text") && found[0].next.is_some()
        );
    }
}

#[test]
fn a_line_ending_in_a_number_does_not_join_the_next_definition_onto_it() {
    let model = "source: orders is duckdb.table('wh.orders') extend {\n  dimension:\n    a is amount + 1\n    a is region\n}\n";
    let report = run(model, &Evidence::default());
    assert_eq!(only(&report, "duplicate_name").len(), 1, "{report:#?}");
}

#[test]
fn a_join_condition_on_its_own_line_is_part_of_the_join() {
    let model = format!("{CUSTOMERS}source: orders is duckdb.table('wh.orders') extend {{\n  join_one: customers\n    with customer_id\n}}\n");
    let report = run(&model, &Evidence::default());
    assert!(contradicted(&report).is_empty(), "{report:#?}");
}

#[test]
fn a_two_source_cycle_is_one_finding() {
    let model = "source: a is duckdb.table('wh.orders') extend { primary_key: order_id\n  join_one: b with customer_id }\nsource: b is duckdb.table('wh.customers') extend { primary_key: id\n  join_one: a with id }\n";
    let report = run(model, &Evidence::default());
    let found = contradicted(&report);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(
        (found[0].check.as_str(), found[0].what.as_str()),
        ("join_cycle", "cycle a -> b -> a")
    );
}

const ACCEPTED: &str = r#"
source: customers is duckdb.table('wh.customers') extend { primary_key: id
  measure: customer_count is count() }
source: c2 is customers extend { dimension: z is 1 }
source: orders is duckdb.table('wh.orders') extend {
  primary_key: order_id
  join_one: customers with customer_id
  join_one: c2 with customer_id
  join_many: items is duckdb.table('wh.items') on order_id = items.order_id
  join_cross: everyone is customers
  dimension:
    big is amount > 100
    kind is pick 'big' when amount > 100 else 'small'
    k is case when status = 'a' then 1 else 2 end
    m is status ~ r'^a'
    mf is status ~ f'paid%'
    mf_upper is status ~ F"open"
    mf_triple is status ~ f'''closed'''
    cname is concat(customers.name, '-', status)
    nn is customer_id is not null
  measure:
    revenue is amount.sum()
    rev2 is sum(amount)
    paid_revenue is revenue { where: status = 'paid' }
    customers_seen is count(customer_id)
    c_rev is customers.customer_count
    item_rows is items.count()
  view: by_status is {
    group_by: status, customers.region
    aggregate: revenue, n is count()
    order_by: revenue desc
    limit: 10
    nest: inner_v is { group_by: kind; aggregate: rev2 }
  }
  view: top5 is by_status + { limit: 5 }
}
source: lean is duckdb.table('wh.orders') extend { except: amount
  dimension: amount is 1 }
run: orders -> by_status
query: q is orders -> { group_by: status; aggregate: revenue }
source: from_q is q extend { dimension: zz is 1 }
"#;

const SNAPSHOT: &str = "table_catalog,table_schema,table_name,column_name,data_type\np,wh,orders,order_id,INT64\np,wh,orders,line_no,INT64\np,wh,orders,customer_id,INT64\np,wh,orders,amount,FLOAT64\np,wh,orders,status,STRING\np,wh,orders,margin_pct,FLOAT64\np,wh,orders,created_at,TIMESTAMP\np,wh,customers,id,INT64\np,wh,customers,name,STRING\np,wh,customers,region,STRING\np,wh,items,sku,STRING\np,wh,items,order_id,INT64\n";

#[test]
fn a_model_malloy_accepts_has_nothing_contradicted() {
    let snapshot = kumosql_types::parse_schema_snapshot(SNAPSHOT, None, "test", None).unwrap();
    let evidence = Evidence {
        snapshot: Some(&snapshot),
        ..Evidence::default()
    };
    let report = run(ACCEPTED, &evidence);
    assert!(
        contradicted(&report).is_empty(),
        "{:#?}",
        contradicted(&report)
    );
    let columns: Vec<&str> = only(&report, "missing_column")
        .iter()
        .map(|f| f.status.as_str())
        .collect();
    assert!(
        !columns.is_empty() && columns.iter().all(|s| *s == CONFIRMED),
        "{columns:?}"
    );
    assert!(
        report
            .unknown
            .iter()
            .any(|(w, r)| w.contains("from_q") && r.contains("built on q")),
        "{:?}",
        report.unknown
    );
    // without any evidence, the same keys are unconfirmed, never contradicted
    let bare = run(ACCEPTED, &Evidence::default());
    assert!(contradicted(&bare).is_empty());
    assert!(only(&bare, "primary_key")
        .iter()
        .all(|f| f.status == UNCONFIRMED));
}

#[test]
fn imports_are_followed_inside_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("base.malloy"), CUSTOMERS).unwrap();
    std::fs::write(
        dir.path().join("use.malloy"),
        "import \"base.malloy\"\nsource: orders is duckdb.table('wh.orders') extend { join_one: customers with customer_id }\n",
    )
    .unwrap();
    let report = check_path(&dir.path().join("use.malloy"), &Evidence::default()).unwrap();
    assert!(contradicted(&report).is_empty(), "{:#?}", report.findings);
    assert!(report.unknown.is_empty(), "{:?}", report.unknown);
    std::fs::write(
        dir.path().join("use.malloy"),
        "import \"missing.malloy\"\nsource: orders is duckdb.table('wh.orders') extend { join_one: customers with customer_id }\n",
    )
    .unwrap();
    let report = check_path(&dir.path().join("use.malloy"), &Evidence::default()).unwrap();
    assert!(contradicted(&report).is_empty());
    assert!(report.unknown[0]
        .1
        .contains("the imported file was not read"));
    assert!(check_path(&dir.path().join("nothing"), &Evidence::default()).is_err());
}

fn project() -> Pipeline {
    let files: BTreeMap<String, String> = [
        ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
        ("definitions/orders.js", "declare({schema: \"wh\", name: \"orders\", uniqueKey: [\"order_id\", \"line_no\"]});\n"),
        ("definitions/customers.js", "declare({schema: \"wh\", name: \"customers\"});\n"),
        (
            "definitions/daily.sqlx",
            "config { type: \"table\" }\nSELECT customer_id, order_day, SUM(amount) AS revenue, SUM(discount) / SUM(amount) AS discount_rate\nFROM ${ref(\"wh\", \"orders\")} GROUP BY customer_id, order_day\n",
        ),
        (
            "definitions/customer_dim.sqlx",
            "config { type: \"table\", assertions: { uniqueKey: [\"customer_id\"] } }\nSELECT customer_id, name, region FROM ${ref(\"wh\", \"customers\")}\n",
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    load_from_files(&files, None).unwrap()
}

#[test]
fn keys_are_judged_against_the_grains_the_project_states() {
    let pipeline = project();
    let evidence = Evidence::for_pipeline(&pipeline);
    let narrow = run(
        "source: o is duckdb.table('wh.orders') extend { primary_key: order_id }\n",
        &evidence,
    );
    let key = only(&narrow, "primary_key");
    assert_eq!(key[0].status, CONTRADICTED, "{key:#?}");
    assert!(
        key[0]
            .why
            .contains("declared uniqueKey in the declaration of orders"),
        "{}",
        key[0].why
    );
    let filtered = run(
        "source: o is duckdb.table('wh.orders') extend { primary_key: order_id\n  where: line_no = 1 }\n",
        &evidence,
    );
    assert_eq!(
        only(&filtered, "primary_key")[0].status,
        UNCONFIRMED,
        "a where: keeps a subset"
    );
    let right = run(
        "source: c is duckdb.table('d.customer_dim') extend { primary_key: customer_id }\n",
        &evidence,
    );
    assert_eq!(
        only(&right, "primary_key")[0].status,
        CONFIRMED,
        "{:#?}",
        right.findings
    );
    let missing = run(
        "source: c is duckdb.table('d.customer_dim') extend { primary_key: customer_id\n  dimension: x is nmae }\n",
        &evidence,
    );
    let columns = only(&missing, "missing_column");
    assert_eq!(columns[0].status, CONTRADICTED, "{columns:#?}");
    assert!(columns[0].why.contains("nmae"));
}

#[test]
fn sums_of_ratio_columns_are_found_from_lineage() {
    let pipeline = project();
    let evidence = Evidence::for_pipeline(&pipeline);
    let report = run(
        "source: d is duckdb.table('d.daily') extend {\n  measure: rate is discount_rate.avg()\n  measure: total is revenue.sum()\n}\n",
        &evidence,
    );
    let ratios = only(&report, "ratio_measure");
    assert_eq!(ratios.len(), 1, "{ratios:#?}");
    assert_eq!(ratios[0].status, CONTRADICTED);
    assert!(
        ratios[0].why.contains("SUM(discount) / SUM(amount)"),
        "{}",
        ratios[0].why
    );
    // a dimension written as a division of one row's values may convert a unit: unconfirmed
    let row = run(
        "source: o is duckdb.table('wh.orders') extend {\n  dimension: unit_price is amount / qty\n  measure: avg_price is unit_price.avg()\n}\n",
        &evidence,
    );
    let found = only(&row, "ratio_measure");
    assert_eq!(found[0].status, UNCONFIRMED, "{found:#?}");
    let scaled = run(
        "source: o is duckdb.table('wh.orders') extend {\n  dimension: dollars is amount / 100\n  measure: total is dollars.sum()\n}\n",
        &evidence,
    );
    assert!(
        only(&scaled, "ratio_measure").is_empty(),
        "a division by a constant is a scaling"
    );
}

#[test]
fn the_report_renders_as_text_and_json() {
    let report = run(&format!("{CUSTOMERS}{CUSTOMERS}"), &Evidence::default());
    assert!(report.contradicted());
    let text = report.to_text();
    assert!(text.starts_with("check-malloy: 1 contradicted"), "{text}");
    let json = report.to_json();
    assert_eq!(json["counts"]["contradicted"], 1);
    assert_eq!(json["findings"][0]["check"], "duplicate_name");
}

#[test]
fn synthetic_concat_primary_key_matches_composite_grain_and_join_one() {
    let pipeline = project();
    let evidence = Evidence::for_pipeline(&pipeline);
    let model = r#"
source: order_lines is bigquery.table('wh.orders') extend {
  dimension: pk is concat(coalesce(cast(order_id as string), ''), '|', coalesce(cast(line_no as string), ''))
  primary_key: pk
}
source: buyer_orders is bigquery.table('d.customer_dim') extend {
  primary_key: customer_id
  dimension: line_key is concat(cast(customer_id as string), '|', '1')
  join_one: order_lines with line_key
}
"#;
    let report = run(model, &evidence);
    assert!(
        contradicted(&report).is_empty(),
        "unexpected contradicted: {:#?}",
        contradicted(&report)
    );
    let pk = only(&report, "primary_key")
        .into_iter()
        .find(|f| f.source == "order_lines")
        .unwrap();
    assert_eq!(pk.status, CONFIRMED, "{pk:#?}");
    assert!(pk.what.contains("order_id, line_no"), "{}", pk.what);

    let join = only(&report, "join_fan_out");
    assert_eq!(join.len(), 1, "{join:#?}");
    assert_eq!(join[0].status, CONFIRMED, "{join:#?}");
    assert!(
        join[0].what.contains("order_id, line_no"),
        "{}",
        join[0].what
    );

    // Without evidence, the unconfirmed suggestion names the physical columns, not `pk`.
    let bare = run(model, &Evidence::default());
    let bare_pk = only(&bare, "primary_key")
        .into_iter()
        .find(|f| f.source == "order_lines")
        .unwrap();
    assert_eq!(bare_pk.status, UNCONFIRMED);
    assert!(
        bare_pk
            .next
            .as_deref()
            .is_some_and(|n| n.contains("order_id,line_no")),
        "{:?}",
        bare_pk.next
    );
}

#[test]
fn exports_distinguish_canonical_sources_and_malloy_ignore_skips_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("comparison")).unwrap();
    std::fs::create_dir_all(root.join("scratch")).unwrap();
    std::fs::write(
        root.join("orders.malloy"),
        "source: orders is bigquery.table('shop.orders') extend { primary_key: order_id }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("index.malloy"),
        "import \"orders.malloy\"\nexport { orders }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("comparison/orders_alt.malloy"),
        "source: orders is bigquery.table('shop.orders_alt') extend { primary_key: order_id }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("scratch/draft.malloy"),
        "source: broken is nope extend { dimension: x is 1 }\n",
    )
    .unwrap();

    // Without malloy_ignore: comparison/orders_alt.malloy is noted as a non-exported duplicate,
    // while canonical orders.malloy is NOT flagged as duplicate_name.
    let files = kumosql_pipeline::malloy_check::read_files(root).unwrap();
    let report = check(
        &files,
        &Evidence::default(),
        Some(&kumosql_pipeline::malloy_check::import_loader(root)),
    );
    let dups = only(&report, "duplicate_name");
    assert_eq!(dups.len(), 1, "{dups:#?}");
    assert_eq!(dups[0].status, UNCONFIRMED);
    assert!(dups[0].at.starts_with("comparison/orders_alt.malloy:"));
    assert!(dups[0].why.contains("orders.malloy"), "{}", dups[0].why);

    // With malloy_ignore: both comparison/** and scratch/*.malloy are skipped.
    let filtered = kumosql_pipeline::malloy_check::check_path_with_root_ignoring(
        root,
        None,
        &["comparison/**".into(), "scratch/*.malloy".into()],
        &Evidence::default(),
    )
    .unwrap();
    assert!(
        contradicted(&filtered).is_empty(),
        "{:#?}",
        filtered.findings
    );
    assert!(only(&filtered, "duplicate_name").is_empty());
    assert_eq!(filtered.files, vec!["index.malloy", "orders.malloy"]);

    assert!(kumosql_pipeline::malloy_check::read_files_ignoring(root, &["[bad".into()]).is_err());
}

/// `rename: new is old` frees `old`: a field defined under the old name afterwards is not a
/// duplicate. Renaming onto a name that is already taken still is.
#[test]
fn rename_frees_the_old_name_but_not_a_taken_one() {
    let snapshot = kumosql_types::parse_schema_snapshot(SNAPSHOT, None, "test", None).unwrap();
    let evidence = Evidence {
        snapshot: Some(&snapshot),
        ..Evidence::default()
    };
    let dups = |model: &str, evidence: &Evidence<'_>| -> Vec<String> {
        only(&run(model, evidence), "duplicate_name")
            .iter()
            .map(|f| format!("{} {} {}", f.at, f.status, f.what))
            .collect()
    };
    let none = Evidence::default();
    let accepted = [
        // a column renamed, then a dimension under the column's old name
        "source: orders is duckdb.table('wh.orders') extend { rename: order_amount is amount\n  dimension: amount is order_amount * 2 }\n",
        // the rename may come after the dimension: Malloy applies it first
        "source: orders is duckdb.table('wh.orders') extend { dimension: amount is order_amount * 2\n  rename: order_amount is amount }\n",
        // several renames in one statement
        "source: orders is duckdb.table('wh.orders') extend { rename:\n    order_amount is amount\n    order_status is status\n  dimension: amount is 1\n  dimension: status is 'x' }\n",
        // an inherited field renamed in the child, then redefined under its old name
        "source: base is duckdb.table('wh.orders') extend { dimension: a is 1 }\nsource: child is base extend { rename: b is a\n  dimension: a is 2 }\n",
        // the grandchild sees the renamed name, not the old one
        "source: base is duckdb.table('wh.orders') extend { dimension: a is 1 }\nsource: child is base extend { rename: b is a }\nsource: grandchild is child extend { dimension: a is 3 }\n",
    ];
    for model in accepted {
        assert!(
            dups(model, &evidence).is_empty(),
            "{model}\n{:?}",
            dups(model, &evidence)
        );
        assert!(dups(model, &none).is_empty(), "{model}");
    }
    let rejected: [(&str, &str); 5] = [
        // renaming onto a column that is still there
        ("source: orders is duckdb.table('wh.orders') extend { rename: status is amount }\n", "m.malloy:1"),
        // renaming onto a field defined in the same source
        ("source: orders is duckdb.table('wh.orders') extend { dimension: b is 1\n  rename: b is amount }\n", "m.malloy:2"),
        // renaming onto an inherited field
        ("source: base is duckdb.table('wh.orders') extend { dimension: a is 1\n  dimension: b is 2 }\nsource: child is base extend { rename: b is a }\n", "m.malloy:3"),
        // two renames onto one name
        ("source: orders is duckdb.table('wh.orders') extend { rename: x is amount\n  rename: x is status }\n", "m.malloy:2"),
        // a true duplicate next to an unrelated rename
        ("source: orders is duckdb.table('wh.orders') extend { rename: order_amount is amount\n  dimension: a is 1\n  dimension: a is 2 }\n", "m.malloy:3"),
    ];
    for (model, at) in rejected {
        let found = dups(model, &evidence);
        assert_eq!(found.len(), 1, "{model}\n{found:?}");
        assert!(
            found[0].starts_with(&format!("{at} contradicted")),
            "{model}\n{found:?}"
        );
    }
    // the inherited and same-source duplicates need no snapshot
    assert_eq!(dups(rejected[1].0, &none).len(), 1);
    assert_eq!(dups(rejected[2].0, &none).len(), 1);
    assert_eq!(dups(rejected[4].0, &none).len(), 1);
}

#[test]
fn null_tests_in_two_dimensions_are_not_a_duplicate_name() {
    let report = run(
        "source: games is duckdb.table('wh.games') extend {\n\
         \x20 dimension:\n\
         \x20   a is pick 1 when\n\
         \x20     score is not null else 0\n\
         \x20   b is pick 1 when\n\
         \x20     score is null else 0\n}\n",
        &Evidence::default(),
    );
    assert!(contradicted(&report).is_empty(), "{:?}", report.findings);
}
