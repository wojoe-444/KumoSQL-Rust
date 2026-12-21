//! Contract table names resolved through a project's Dataform naming settings, logical names,
//! and the models that read an FD contract's dependents. Generic `shop.*` fixtures.

use std::fs;
use std::path::Path;

use kumosql_analysis::contract_tables::{
    logical_names_from_documents, resolve_contract_table, ContractTableResolver, ResolutionMethod,
    ResolutionStatus,
};
use kumosql_analysis::semantic_contracts::{
    check_stand_in_compliance, fd_contract_consumers, resolve_stand_in_tables,
};
use kumosql_contracts::fd::FdContract;
use kumosql_contracts::stand_in::StandInContract;
use kumosql_pipeline::{load_sqlx_project, Pipeline};
use tempfile::TempDir;

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A project whose datasets carry the suffix `dev`: `core.customers` is built as
/// `shop.core_dev.customers`. Declared sources keep their names.
fn suffixed_project() -> (TempDir, Pipeline) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(
        root,
        "workflow_settings.yaml",
        "defaultProject: shop\ndefaultDataset: core\ndefaultAssertionDataset: checks\ndatasetSuffix: dev\n",
    );
    write(
        root,
        "definitions/sources/orders.sqlx",
        r#"config { type: "declaration", schema: "raw", name: "orders" }"#,
    );
    write(
        root,
        "definitions/staging/stg_orders.sqlx",
        "config { type: \"table\", schema: \"staging\" }\nSELECT order_id, customer_id, region, amount FROM ${ref(\"orders\")}\n",
    );
    write(
        root,
        "definitions/scratch/stg_orders.sqlx",
        "config { type: \"table\", schema: \"scratch\" }\nSELECT order_id FROM ${ref(\"orders\")}\n",
    );
    write(
        root,
        "definitions/marts/customers.sqlx",
        "config { type: \"table\" }\nSELECT customer_id, ANY_VALUE(region) AS region, SUM(amount) AS total\nFROM ${ref(\"staging\", \"stg_orders\")}\nGROUP BY customer_id\n",
    );
    write(
        root,
        "definitions/archive/customers_v0.sqlx",
        "config { type: \"table\", schema: \"archive\" }\nSELECT customer_id, ANY_VALUE(region) AS cust_region\nFROM ${ref(\"staging\", \"stg_orders\")}\nGROUP BY customer_id\n",
    );
    write(
        root,
        "definitions/marts/region_report.sqlx",
        "config { type: \"view\" }\nSELECT region, SUM(total) AS total FROM ${ref(\"customers\")} GROUP BY region\n",
    );
    write(
        root,
        "definitions/marts/id_list.sqlx",
        "config { type: \"view\" }\nSELECT customer_id FROM ${ref(\"customers\")}\n",
    );
    write(
        root,
        "definitions/marts/archive_reader.sqlx",
        "config { type: \"view\" }\nSELECT customer_id, cust_region FROM ${ref(\"customers_v0\")}\n",
    );
    let pipeline = load_sqlx_project(root, None).unwrap();
    (dir, pipeline)
}

#[test]
fn names_resolve_through_the_dataset_suffix() {
    let (_dir, pipeline) = suffixed_project();
    assert!(
        pipeline.models.contains_key("shop.core_dev.customers"),
        "{:?}",
        pipeline.models.keys().collect::<Vec<_>>()
    );

    for written in [
        "core.customers",
        "shop.core.customers",
        "`shop.core.customers`",
    ] {
        let r = resolve_contract_table(&pipeline, written);
        assert_eq!(r.status, ResolutionStatus::Resolved, "{written}: {r:?}");
        assert_eq!(r.key.as_deref(), Some("shop.core_dev.customers"));
        assert_eq!(
            r.method,
            Some(ResolutionMethod::DataformNaming),
            "{written}"
        );
    }

    // The exact key and declared sources resolve the project's own way.
    let exact = resolve_contract_table(&pipeline, "shop.core_dev.customers");
    assert_eq!(exact.method, Some(ResolutionMethod::Project));
    let source = resolve_contract_table(&pipeline, "raw.orders");
    assert_eq!(source.key.as_deref(), Some("shop.raw.orders"));
    assert_eq!(source.method, Some(ResolutionMethod::Project));
}

#[test]
fn ambiguous_and_unresolved_names_are_reported_precisely() {
    let (_dir, pipeline) = suffixed_project();

    let ambiguous = resolve_contract_table(&pipeline, "stg_orders");
    assert_eq!(
        ambiguous.status,
        ResolutionStatus::Ambiguous,
        "{ambiguous:?}"
    );
    assert_eq!(ambiguous.key, None);
    assert_eq!(
        ambiguous.candidates,
        vec![
            "shop.scratch_dev.stg_orders".to_string(),
            "shop.staging_dev.stg_orders".to_string()
        ]
    );
    let said = ambiguous.describe();
    assert!(
        said.contains("ambiguous") && said.contains("shop.scratch_dev.stg_orders"),
        "{said}"
    );

    let missing = resolve_contract_table(&pipeline, "nowhere.thing");
    assert_eq!(missing.status, ResolutionStatus::Unresolved);
    assert!(missing.candidates.is_empty());
    assert!(
        missing.describe().contains("matches no model"),
        "{}",
        missing.describe()
    );
}

#[test]
fn unqualified_fallback_is_reported_and_strict_mode_refuses_it() {
    let (_dir, pipeline) = suffixed_project();
    // The dataset is wrong, the table name is unique: resolved, and marked as such.
    let loose = resolve_contract_table(&pipeline, "legacy.customers_v0");
    assert_eq!(loose.key.as_deref(), Some("shop.archive_dev.customers_v0"));
    assert_eq!(loose.method, Some(ResolutionMethod::Unqualified));

    let strict = ContractTableResolver::new(&pipeline)
        .strict()
        .resolve("legacy.customers_v0");
    assert_eq!(strict.status, ResolutionStatus::Unresolved, "{strict:?}");
    // Strict mode still applies the naming settings.
    let named = ContractTableResolver::new(&pipeline)
        .strict()
        .resolve("archive.customers_v0");
    assert_eq!(named.key.as_deref(), Some("shop.archive_dev.customers_v0"));
}

#[test]
fn logical_names_resolve_to_their_tables() {
    let (_dir, pipeline) = suffixed_project();
    let names = logical_names_from_documents(&[
        "source: dim_customer\ntable: core.customers\ndescription: one row per customer\n"
            .to_string(),
        "{\"fact_orders\": \"staging.stg_orders\", \"orders_raw\": \"raw.orders\"}".to_string(),
        "- not a mapping\n".to_string(),
        "title: [not, a, name]\nother: 3\n".to_string(),
    ]);
    assert_eq!(
        names,
        vec![
            ("dim_customer".to_string(), "core.customers".to_string()),
            ("fact_orders".to_string(), "staging.stg_orders".to_string()),
            ("orders_raw".to_string(), "raw.orders".to_string()),
        ]
    );
    let resolver = ContractTableResolver::new(&pipeline).with_logical_names(names);
    let r = resolver.resolve("DIM_CUSTOMER");
    assert_eq!(r.key.as_deref(), Some("shop.core_dev.customers"), "{r:?}");
    assert_eq!(r.logical_table.as_deref(), Some("core.customers"));
    assert!(r.describe().contains("logical name for core.customers"));
    // A name that is not logical resolves as before.
    assert_eq!(resolver.resolve("core.customers").logical_table, None);
}

const CUSTOMER_REGION: &str = "schema: kumosql/fd-contract/v1
id: customer_region
table: core.customers
kind: entity
determinant: [customer_id]
dependents: [region]
aliases:
  region:
    - column: cust_region
      table: archive.customers_v0
";

#[test]
fn fd_consumers_read_a_dependent_by_name_or_alias() {
    let (_dir, pipeline) = suffixed_project();
    let contract = FdContract::from_str_auto("c.yaml", CUSTOMER_REGION).unwrap();
    let resolver = ContractTableResolver::new(&pipeline);
    let report = fd_contract_consumers(&contract, &pipeline, &resolver);

    assert_eq!(report.owner.key.as_deref(), Some("shop.core_dev.customers"));
    assert_eq!(report.alias_tables.len(), 1);
    assert_eq!(
        report.alias_tables[0].key.as_deref(),
        Some("shop.archive_dev.customers_v0")
    );
    // The models that build the owner and the alias table are not consumers.
    assert_eq!(
        report.builders,
        vec![
            "shop.archive_dev.customers_v0".to_string(),
            "shop.core_dev.customers".to_string()
        ]
    );

    let found: Vec<(&str, &str, Vec<String>, Vec<String>)> = report
        .consumers
        .iter()
        .map(|c| {
            (
                c.model.as_str(),
                c.role.as_str(),
                c.columns.clone(),
                c.via_alias.clone(),
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            (
                "shop.core_dev.archive_reader",
                "alias_table",
                vec!["customer_id".to_string(), "region".to_string()],
                vec!["cust_region -> region".to_string()],
            ),
            (
                "shop.core_dev.region_report",
                "owner",
                vec!["region".to_string()],
                Vec::new(),
            ),
        ],
        "{report:?}"
    );
    // id_list reads only the determinant: not a consumer.
    assert!(report
        .consumers
        .iter()
        .all(|c| !c.model.ends_with("id_list")));

    // Check SQL runs against the resolved key.
    let sql = report.resolved_contract(&contract).violation_sql().unwrap();
    assert!(sql.contains("core_dev"), "{sql}");
    let unresolved = contract.violation_sql().unwrap();
    assert!(!unresolved.contains("core_dev"));
}

#[test]
fn fd_consumers_of_an_unresolved_owner_are_empty() {
    let (_dir, pipeline) = suffixed_project();
    let contract = FdContract::from_str_auto(
        "c.yaml",
        &CUSTOMER_REGION.replace("table: core.customers", "table: nowhere.no_such_table"),
    )
    .unwrap();
    let report =
        fd_contract_consumers(&contract, &pipeline, &ContractTableResolver::new(&pipeline));
    assert_eq!(report.owner.status, ResolutionStatus::Unresolved);
    // Only the alias table resolves; its reader is still listed.
    assert!(report.consumers.iter().all(|c| c.role == "alias_table"));
}

#[test]
fn stand_in_tables_resolve_through_naming_and_logical_names() {
    let (_dir, pipeline) = suffixed_project();
    let mut contracts = vec![StandInContract::from_yaml(
        "schema: kumosql/stand-in/v1
id: archive_customers
stand_in: archived_customers
canonical: core.customers
mode: consistent
key_coverage: subset
keys: [customer_id]
column_map:
  - stand_in: cust_region
    canonical: region
",
    )
    .unwrap()];
    let resolver = ContractTableResolver::new(&pipeline).with_logical_names([(
        "archived_customers".to_string(),
        "archive.customers_v0".to_string(),
    )]);
    let resolutions = resolve_stand_in_tables(&mut contracts, &resolver);
    assert_eq!(resolutions.len(), 2);
    assert!(
        resolutions.iter().all(|(_, _, r)| r.key.is_some()),
        "{resolutions:?}"
    );
    assert_eq!(contracts[0].stand_in, "shop.archive_dev.customers_v0");
    assert_eq!(contracts[0].canonical, "shop.core_dev.customers");

    let report = check_stand_in_compliance(&contracts, &pipeline);
    assert_eq!(report.contracts_checked, 1, "{report:?}");
    assert_eq!(report.compliant_consumers, 1, "{report:?}");
    assert_eq!(
        report.findings[0].consumer_model,
        "shop.core_dev.archive_reader"
    );
}

#[test]
fn predicate_picks_are_not_judged_by_tie_breaker() {
    use kumosql_analysis::semantic_contracts::check_pick_fd_ties;
    let contract = FdContract::from_str_auto(
        "c.yaml",
        "schema: kumosql/fd-contract/v1
id: primary_region
table: shop.core.customer_regions
kind: pick
determinant: [customer_id]
dependents: [region]
pick_predicate: is_primary
",
    )
    .unwrap();
    let res = check_pick_fd_ties(&contract, None, None).unwrap();
    assert!(!res.deterministic);
    assert!(res.query_sql.is_empty());
    let why = res.unsupported.unwrap();
    assert!(why.contains("multiple_picked_rows"), "{why}");
    // The check SQL is what decides it.
    assert!(contract
        .violation_sql()
        .unwrap()
        .contains("multiple_picked_rows"));
}
