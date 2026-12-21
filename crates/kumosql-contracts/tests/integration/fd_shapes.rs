//! FD contract additions (derivation from a source table, predicate picks, per-dependent null
//! semantics, aliases, related owners) and the header-less contract file shapes.

use std::collections::BTreeMap;

use kumosql_contracts::{
    document_shape, read_fd_document, read_stand_in_document, ColumnAlias, DependentNulls,
    DerivationMethod, DerivationRule, DocumentShape, FdContract, FdKind, KeyColumn, KeyCoverage,
    NullSemantics, RelatedOwner, RelatedOwnerSpec, ScopedAlias, SortDirection, StandInMode,
    TieBreakerKey,
};
use kumosql_sql::validate_generated_readonly_query;

fn entity() -> FdContract {
    FdContract {
        id: "customer_region".into(),
        table: "shop.customers".into(),
        kind: FdKind::Entity,
        determinant: vec!["customer_id".into()],
        dependents: vec!["region".into(), "segment".into()],
        ..FdContract::default()
    }
}

fn rollup_from_lines(method: DerivationMethod) -> FdContract {
    FdContract {
        id: "order_totals".into(),
        table: "shop.orders".into(),
        kind: FdKind::Rollup,
        determinant: vec!["order_id".into()],
        dependents: vec!["order_total".into()],
        source_table: Some("shop.order_lines".into()),
        rule: Some(DerivationRule {
            source_grain: vec!["order_id".into(), "line_no".into()],
            method: Some(method),
            scope_filter: Some("status != 'void'".into()),
            columns: BTreeMap::from([("order_total".into(), "amount".into())]),
            ..DerivationRule::default()
        }),
        ..FdContract::default()
    }
}

fn readonly(sql: &str) {
    validate_generated_readonly_query(sql).unwrap_or_else(|e| panic!("{e:?}\n{sql}"));
}

#[test]
fn basic_contracts_emit_the_sql_they_always_did() {
    let c = entity();
    assert!(c.is_basic());
    assert_eq!(
        c.violation_sql().unwrap(),
        "WITH _kumosql_base AS (\n  SELECT *\n  FROM `shop.customers`\n)\n\
         SELECT\n  `customer_id`,\n  'multiple_dependent_values' AS violation_reason,\n  COUNT(*) AS row_count\n\
         FROM _kumosql_base\n\
         WHERE `customer_id` IS NOT NULL\n\
         GROUP BY `customer_id`\n\
         HAVING (COUNT(DISTINCT `region`) > 1 OR (LOGICAL_OR(`region` IS NULL) AND COUNT(`region`) > 0))\n    \
         OR (COUNT(DISTINCT `segment`) > 1 OR (LOGICAL_OR(`segment` IS NULL) AND COUNT(`segment`) > 0))"
    );
    // a contract without the additions serializes without them
    let json = c.to_json().unwrap();
    for absent in [
        "source_table",
        "rule",
        "pick_predicate",
        "dependent_null_semantics",
        "aliases",
        "related_owners",
    ] {
        assert!(!json.contains(absent), "{absent} in {json}");
    }
}

#[test]
fn rollup_from_source_recomputes_and_compares() {
    let c = rollup_from_lines(DerivationMethod::Sum);
    assert!(!c.is_basic());
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("_kumosql_source AS ("), "{sql}");
    assert!(sql.contains("FROM `shop.order_lines`\n  WHERE (status != 'void')"));
    assert!(sql.contains("`amount` AS `order_total`"));
    assert!(sql.contains("SUM(`order_total`) AS `order_total`"));
    assert!(sql.contains("'derived_value_mismatch'"));
    assert!(sql.contains("'source_grain_not_unique'"));
    assert!(sql.contains("'multiple_dependent_values'"));
    assert!(sql.contains("o.`order_total` IS DISTINCT FROM d.`order_total`"));

    // counts compare a missing source as 0
    let sql = rollup_from_lines(DerivationMethod::Count)
        .violation_sql()
        .unwrap();
    readonly(&sql);
    assert!(sql.contains("COALESCE(d.`order_total`, 0)"));

    // any_value reports disagreeing source rows
    let sql = rollup_from_lines(DerivationMethod::AnyValue)
        .violation_sql()
        .unwrap();
    readonly(&sql);
    assert!(sql.contains("'ambiguous_source_value'"));

    // round trip
    let c = rollup_from_lines(DerivationMethod::Max);
    assert_eq!(FdContract::from_yaml(&c.to_yaml().unwrap()).unwrap(), c);
    assert_eq!(FdContract::from_json(&c.to_json().unwrap()).unwrap(), c);
}

#[test]
fn latest_and_earliest_need_order_by_and_pick_the_ordered_row() {
    let mut c = rollup_from_lines(DerivationMethod::Latest);
    assert_eq!(c.validate().unwrap_err().field, "rule.order_by");
    c.rule.as_mut().unwrap().order_by = vec!["updated_at".into()];
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(
        sql.contains("ORDER BY _kumosql_o0 DESC NULLS LAST) = 1"),
        "{sql}"
    );
    assert!(sql.contains("'ambiguous_source_value'"));
    c.rule.as_mut().unwrap().method = Some(DerivationMethod::Earliest);
    assert!(c
        .violation_sql()
        .unwrap()
        .contains("ORDER BY _kumosql_o0 ASC NULLS LAST) = 1"));
    // order_by is refused for other methods
    c.rule.as_mut().unwrap().method = Some(DerivationMethod::Sum);
    assert_eq!(c.validate().unwrap_err().field, "rule.order_by");
}

#[test]
fn derivation_rules_are_validated() {
    // rule needs source_table and source_table needs rule
    let mut c = entity();
    c.kind = FdKind::Rollup;
    c.rule = Some(DerivationRule {
        method: Some(DerivationMethod::Sum),
        ..DerivationRule::default()
    });
    assert_eq!(c.validate().unwrap_err().field, "rule");
    c.rule = None;
    c.source_table = Some("shop.raw_customers".into());
    assert_eq!(c.validate().unwrap_err().field, "rule");
    // only rollup and pick
    let mut e = rollup_from_lines(DerivationMethod::Sum);
    e.kind = FdKind::Entity;
    assert_eq!(e.validate().unwrap_err().field, "source_table");
    // rollup needs a method
    let mut r = rollup_from_lines(DerivationMethod::Sum);
    r.rule.as_mut().unwrap().method = None;
    assert_eq!(r.validate().unwrap_err().field, "rule.method");
    // the source differs from the owner
    let mut same = rollup_from_lines(DerivationMethod::Sum);
    same.source_table = Some("SHOP.ORDERS".into());
    assert_eq!(same.validate().unwrap_err().field, "source_table");
    // the grain includes the determinant's source column
    let mut grain = rollup_from_lines(DerivationMethod::Sum);
    grain.rule.as_mut().unwrap().source_grain = vec!["line_no".into()];
    assert_eq!(grain.validate().unwrap_err().field, "rule.source_grain");
    // columns name contract columns, and expressions are read-only scalars
    let mut cols = rollup_from_lines(DerivationMethod::Sum);
    cols.rule
        .as_mut()
        .unwrap()
        .columns
        .insert("other".into(), "x".into());
    assert_eq!(cols.validate().unwrap_err().field, "rule.columns");
    let mut expr = rollup_from_lines(DerivationMethod::Sum);
    expr.rule
        .as_mut()
        .unwrap()
        .columns
        .insert("order_total".into(), "quantity * unit_price".into());
    let sql = expr.violation_sql().unwrap();
    readonly(&sql);
    assert!(
        sql.contains("(quantity * unit_price) AS `order_total`"),
        "{sql}"
    );
    expr.rule
        .as_mut()
        .unwrap()
        .columns
        .insert("order_total".into(), "SUM(amount)".into());
    assert_eq!(expr.validate().unwrap_err().field, "rule.columns");
    // the scope filter is a read-only predicate
    let mut scope = rollup_from_lines(DerivationMethod::Sum);
    scope.rule.as_mut().unwrap().scope_filter = Some("1; DROP TABLE x".into());
    assert_eq!(scope.validate().unwrap_err().field, "rule.scope_filter");
}

fn primary_address() -> FdContract {
    FdContract {
        id: "primary_address".into(),
        table: "shop.customer_addresses".into(),
        kind: FdKind::Pick,
        determinant: vec!["customer_id".into()],
        dependents: vec!["address_id".into()],
        pick_predicate: Some("is_primary = TRUE".into()),
        ..FdContract::default()
    }
}

#[test]
fn predicate_picks_check_single_picked_rows() {
    let c = primary_address();
    c.validate().unwrap();
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("'multiple_picked_rows'"), "{sql}");
    assert!(sql.contains("WHERE (is_primary = TRUE) AND `customer_id` IS NOT NULL"));
    // with a tie-breaker the predicate narrows the rows it orders
    let mut tb = primary_address();
    tb.tie_breaker = Some(vec![TieBreakerKey {
        column: "updated_at".into(),
        direction: SortDirection::Desc,
        nulls_first: None,
    }]);
    let sql = tb.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("'duplicate_tie_breaker'"));
    assert!(sql.contains("GROUP BY `customer_id`, `updated_at`"));
    // neither a tie-breaker nor a predicate
    let mut none = primary_address();
    none.pick_predicate = None;
    assert_eq!(none.validate().unwrap_err().field, "tie_breaker");
    // a predicate on another kind
    let mut e = entity();
    e.pick_predicate = Some("is_primary".into());
    assert_eq!(e.validate().unwrap_err().field, "pick_predicate");
    // not_null determinants are reported
    let mut nn = primary_address();
    nn.null_semantics = NullSemantics::NotNull;
    let sql = nn.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("'null_determinant'"));
}

#[test]
fn picks_from_a_source_compare_the_owner_with_the_picked_row() {
    let mut c = FdContract {
        id: "customer_primary_address".into(),
        table: "shop.customers".into(),
        kind: FdKind::Pick,
        determinant: vec!["customer_id".into()],
        dependents: vec!["address_id".into()],
        source_table: Some("shop.customer_addresses".into()),
        rule: Some(DerivationRule::default()),
        pick_predicate: Some("is_primary".into()),
        ..FdContract::default()
    };
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("(is_primary) AS _kumosql_picked"), "{sql}");
    assert!(sql.contains("ANY_VALUE(`address_id`) AS `address_id`"));
    assert!(sql.contains("'multiple_picked_rows'"));
    assert!(sql.contains("'derived_value_mismatch'"));
    c.pick_predicate = None;
    c.tie_breaker = Some(vec![TieBreakerKey {
        column: "updated_at".into(),
        direction: SortDirection::Desc,
        nulls_first: Some(false),
    }]);
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(
        sql.contains("ORDER BY _kumosql_o0 DESC NULLS LAST) = 1"),
        "{sql}"
    );
    assert!(sql.contains("'duplicate_tie_breaker'"));
    // a pick takes its value from the picked row, not a method
    c.rule.as_mut().unwrap().method = Some(DerivationMethod::Max);
    assert_eq!(c.validate().unwrap_err().field, "rule.method");
}

#[test]
fn dependent_null_semantics_change_checks_and_proofs() {
    let mut c = entity();
    c.dependent_null_semantics = BTreeMap::from([
        ("region".into(), DependentNulls::IgnoreNulls),
        ("segment".into(), DependentNulls::NotNull),
    ]);
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("(COUNT(DISTINCT `region`) > 1)\n"), "{sql}");
    assert!(sql.contains("'null_dependent'"));
    assert!(sql.contains("WHERE `segment` IS NULL"));
    // the proof premise leaves out the dependent whose nulls are ignored
    let fd = c.to_prover_fd().unwrap();
    assert_eq!(fd.dependent, vec!["segment"]);
    c.to_fact().unwrap();
    c.dependent_null_semantics
        .insert("segment".into(), DependentNulls::IgnoreNulls);
    assert_eq!(
        c.to_prover_fd().unwrap_err().field,
        "dependent_null_semantics"
    );
    // keys must be dependents
    let mut bad = entity();
    bad.dependent_null_semantics
        .insert("customer_id".into(), DependentNulls::NotNull);
    assert_eq!(
        bad.validate().unwrap_err().field,
        "dependent_null_semantics"
    );
    // as_of windows compare with the same semantics
    let yaml = "schema: kumosql/fd-contract/v1\nid: price\ntable: shop.prices\nkind: as_of\n\
                determinant: [sku]\ndependents: [price]\nas_of: {effective_from: valid_from, effective_to: valid_to}\n\
                dependent_null_semantics: {price: ignore_nulls}\n";
    let sql = FdContract::from_yaml(yaml)
        .unwrap()
        .violation_sql()
        .unwrap();
    readonly(&sql);
    assert!(sql
        .contains("(a.`price` IS NOT NULL AND b.`price` IS NOT NULL AND a.`price` != b.`price`)"));
}

#[test]
fn aliases_name_columns_in_other_tables() {
    let mut c = rollup_from_lines(DerivationMethod::Sum);
    c.rule.as_mut().unwrap().columns.clear();
    c.rule.as_mut().unwrap().source_grain = vec!["ord_id".into(), "line_no".into()];
    c.aliases = BTreeMap::from([
        (
            "order_id".into(),
            vec![ColumnAlias::Scoped(ScopedAlias {
                column: "ord_id".into(),
                table: "shop.order_lines".into(),
            })],
        ),
        (
            "order_total".into(),
            vec![
                ColumnAlias::Name("total_amount".into()),
                ColumnAlias::Scoped(ScopedAlias {
                    column: "amount".into(),
                    table: "shop.order_lines".into(),
                }),
            ],
        ),
    ]);
    let sql = c.violation_sql().unwrap();
    readonly(&sql);
    assert!(sql.contains("`ord_id` AS `order_id`"), "{sql}");
    assert!(sql.contains("`amount` AS `order_total`"));
    assert_eq!(c.column_in("order_id", "shop.order_lines"), "ord_id");
    assert_eq!(c.column_in("order_id", "shop.orders"), "order_id");
    assert_eq!(
        c.names_in("order_total", "legacy.orders"),
        vec!["order_total", "total_amount"]
    );
    assert_eq!(
        c.names_in("order_total", "SHOP.ORDER_LINES"),
        vec!["order_total", "total_amount", "amount"]
    );
    assert_eq!(c.alias_tables(), vec!["shop.order_lines"]);
    assert_eq!(FdContract::from_yaml(&c.to_yaml().unwrap()).unwrap(), c);

    // keys must be contract columns; one alias per table; no shared alias in a table
    let mut bad = entity();
    bad.aliases
        .insert("other".into(), vec![ColumnAlias::Name("x".into())]);
    assert_eq!(bad.validate().unwrap_err().field, "aliases");
    let scoped = |c: &str| {
        ColumnAlias::Scoped(ScopedAlias {
            column: c.into(),
            table: "legacy.customers".into(),
        })
    };
    let mut twice = entity();
    twice
        .aliases
        .insert("region".into(), vec![scoped("reg"), scoped("rgn")]);
    assert_eq!(twice.validate().unwrap_err().field, "aliases");
    let mut shared = entity();
    shared.aliases.insert("region".into(), vec![scoped("x")]);
    shared.aliases.insert("segment".into(), vec![scoped("x")]);
    assert_eq!(shared.validate().unwrap_err().field, "aliases[0]");
    let mut bad_name = entity();
    bad_name
        .aliases
        .insert("region".into(), vec![ColumnAlias::Name("not valid".into())]);
    assert_eq!(bad_name.validate().unwrap_err().field, "aliases[0].column");
}

#[test]
fn related_owners_are_checked_with_their_aliases_or_only_reported() {
    let mut c = entity();
    c.aliases.insert(
        "region".into(),
        vec![ColumnAlias::Scoped(ScopedAlias {
            column: "cust_region".into(),
            table: "legacy.customers".into(),
        })],
    );
    c.related_owners = vec![
        RelatedOwner::Table("legacy.customers".into()),
        RelatedOwner::Detailed(RelatedOwnerSpec {
            table: "crm.accounts".into(),
            filter: Some("active".into()),
            check: true,
        }),
        RelatedOwner::Detailed(RelatedOwnerSpec {
            table: "archive.customers".into(),
            filter: None,
            check: false,
        }),
    ];
    // the owner's own check is unchanged by related owners
    assert_eq!(
        c.violation_sql().unwrap(),
        entity().violation_sql().unwrap()
    );
    let checks = c.related_owner_checks().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].0, "legacy.customers");
    readonly(&checks[0].1);
    assert!(checks[0].1.contains("COUNT(DISTINCT `cust_region`)"));
    assert!(checks[1].1.contains("WHERE (active)"));
    let back = FdContract::from_yaml(&c.to_yaml().unwrap()).unwrap();
    assert_eq!(back, c);

    let mut dup = entity();
    dup.related_owners = vec![
        RelatedOwner::Table("a.b".into()),
        RelatedOwner::Table("A.B".into()),
    ];
    assert_eq!(dup.validate().unwrap_err().field, "related_owners[1]");
    let mut own = entity();
    own.related_owners = vec![RelatedOwner::Table("shop.customers".into())];
    assert_eq!(own.validate().unwrap_err().field, "related_owners[0]");

    // table names can be swapped for the names a project uses
    let renamed = c.with_table_names(|t| {
        (t == "legacy.customers").then(|| "p.legacy_dev.customers".to_owned())
    });
    assert_eq!(renamed.related_owners[0].table(), "p.legacy_dev.customers");
    assert_eq!(
        renamed.column_in("region", "p.legacy_dev.customers"),
        "cust_region"
    );
    renamed.validate().unwrap();
}

#[test]
fn v1_documents_with_unknown_members_are_still_refused() {
    let doc = "schema: kumosql/fd-contract/v1\nid: a\ntable: t\nkind: entity\ndeterminant: [k]\n\
               dependents: [v]\nwhere: \"k > 0\"\n";
    let err = FdContract::from_str_auto("a.yaml", doc).unwrap_err();
    assert!(err.message.contains("unknown field"), "{err}");
    // new members are part of the model
    let ok = "schema: kumosql/fd-contract/v1\nid: a\ntable: t\nkind: entity\ndeterminant: [k]\n\
              dependents: [v]\naliases: {v: [w]}\nrelated_owners: [other.t]\n";
    FdContract::from_str_auto("a.yaml", ok).unwrap();
}

const SPEC_PICK: &str = "version: 1
id: store_location
kind: pick
source: dim_store
determinant:
  - store_id
dependent:
  - location
where: \"store_id IS NOT NULL\"
tie_breaker: \"site_id ASC, updated_at DESC NULLS LAST\"
description: >-
  Each store keeps one location.
";

#[test]
fn header_less_fd_specs_map_onto_v1() {
    assert_eq!(document_shape("a.yaml", SPEC_PICK), DocumentShape::FdSpec);
    let loaded = read_fd_document("a.yaml", SPEC_PICK).unwrap();
    assert_eq!(loaded.shape, DocumentShape::FdSpec);
    let c = loaded.contract;
    assert_eq!(c.table, "dim_store");
    assert_eq!(c.kind, FdKind::Pick);
    assert_eq!(c.dependents, vec!["location"]);
    assert_eq!(c.filter.as_deref(), Some("store_id IS NOT NULL"));
    let tb = c.tie_breaker.clone().unwrap();
    assert_eq!(tb.len(), 2);
    assert_eq!(tb[1].direction, SortDirection::Desc);
    assert_eq!(tb[1].nulls_first, Some(false));
    assert_eq!(
        c.description.as_deref(),
        Some("Each store keeps one location.")
    );
    readonly(&c.violation_sql().unwrap());
    assert_eq!(FdContract::from_str_auto("a.yaml", SPEC_PICK).unwrap(), c);

    let entity_spec = "{\"version\": 1, \"id\": \"e\", \"kind\": \"entity\", \"source\": \"hr.employees\",
        \"determinant\": [\"employee_id\"], \"dependent\": [\"unit_id\", \"active\"], \"description\": \"d\"}";
    let e = FdContract::from_str_auto("e.json", entity_spec).unwrap();
    assert_eq!(e.kind, FdKind::Entity);
    e.to_prover_fd().unwrap();

    // unknown members, other versions and unreadable tie-breakers are refused precisely
    let extra = SPEC_PICK.replace("version: 1", "version: 1\nowner: x");
    let err = read_fd_document("a.yaml", &extra).unwrap_err();
    assert!(err.message.contains("unknown member"), "{err}");
    assert!(!err.message.contains("owner: x"));
    let v2 = SPEC_PICK.replace("version: 1", "version: 2");
    assert_eq!(
        read_fd_document("a.yaml", &v2).unwrap_err().field,
        "version"
    );
    let expr = SPEC_PICK.replace("site_id ASC, updated_at DESC NULLS LAST", "COALESCE(a, b)");
    assert_eq!(
        read_fd_document("a.yaml", &expr).unwrap_err().field,
        "tie_breaker"
    );
    let bad_where = SPEC_PICK.replace("store_id IS NOT NULL", "1; DROP TABLE t");
    assert_eq!(
        read_fd_document("a.yaml", &bad_where).unwrap_err().field,
        "where"
    );
    let bad_dep = SPEC_PICK.replace("  - location", "  - store_id");
    assert_eq!(
        read_fd_document("a.yaml", &bad_dep).unwrap_err().field,
        "dependent[0]"
    );
    // a document with the v1 header is never read as a spec
    let headed = format!("schema: kumosql/fd-contract/v1\n{SPEC_PICK}");
    assert_eq!(
        document_shape("a.yaml", &headed),
        DocumentShape::FdContractV1
    );
    assert!(FdContract::from_str_auto("a.yaml", &headed).is_err());
}

const EQUIVALENCES: &str = "version: 1
contracts:
  - id: team_summary_to_teams
    stand_in: reporting.team_summary
    canonical: org.teams
    mode: equivalent
    key_coverage: both
    keys: [team_id]
    column_map:
      team_id: team_id
      team_name: name
      region: region
    grouped: true
    preconditions:
      - \"org.teams.team_id is unique\"
    rationale: The summary groups by every team attribute.
  - id: stores_to_sites
    stand_in: staging.stores
    canonical: raw.sites
    mode: consistent
    key_coverage: both
    keys: [store_id]
    column_map:
      store_id: parent_id
      store_name: store_name
    canonical_scope:
      - \"parent_id IS NOT NULL\"
    rationale: Stores roll up sites.
  - id: daily_to_planned
    stand_in: reporting.daily_sales
    canonical: analytics.planned_sales
    mode: equivalent
    key_coverage: stand_in_in_canonical
    keys: [sale_date, store_id]
    column_map:
      planned_units: planned_units
    stand_in_scope:
      - \"store_id in active stores\"
    rationale: Reconciled by an assertion.
";

#[test]
fn equivalence_files_map_each_entry_onto_stand_in_v1() {
    assert_eq!(
        document_shape("equivalences.yaml", EQUIVALENCES),
        DocumentShape::StandInEquivalences
    );
    let loaded = read_stand_in_document("equivalences.yaml", EQUIVALENCES).unwrap();
    assert_eq!(loaded.len(), 3);

    let team = &loaded[0];
    assert_eq!(team.shape, DocumentShape::StandInEquivalences);
    assert_eq!(team.contract.mode, StandInMode::Equivalent);
    assert_eq!(team.contract.key_coverage, KeyCoverage::Exact);
    assert_eq!(team.contract.keys, vec![KeyColumn::Same("team_id".into())]);
    let pairs: Vec<(&str, &str)> = team
        .contract
        .column_map
        .iter()
        .map(|m| (m.stand_in.as_str(), m.canonical.as_str()))
        .collect();
    assert_eq!(pairs, vec![("team_name", "name"), ("region", "region")]);
    assert!(team.contract.preconditions.is_empty());
    assert!(team.notes.iter().any(|n| n.contains("precondition")));
    assert!(team.notes.iter().any(|n| n.contains("grouped")));
    assert_eq!(
        team.contract.description.as_deref(),
        Some("The summary groups by every team attribute.")
    );
    readonly(&team.contract.violation_sql().unwrap());

    // a key mapped to another canonical column becomes a renamed key; SQL scopes are kept
    let stores = &loaded[1].contract;
    assert_eq!(stores.keys[0].stand_in(), "store_id");
    assert_eq!(stores.keys[0].canonical(), "parent_id");
    assert_eq!(stores.canonical_scope, vec!["parent_id IS NOT NULL"]);
    assert!(loaded[1].notes.is_empty(), "{:?}", loaded[1].notes);

    // partial coverage and prose scopes make the entry consistent, with notes
    let daily = &loaded[2];
    assert_eq!(daily.contract.mode, StandInMode::Consistent);
    assert_eq!(daily.contract.key_coverage, KeyCoverage::Subset);
    assert!(daily.contract.stand_in_scope.is_empty());
    assert!(daily
        .notes
        .iter()
        .any(|n| n.contains("partial key_coverage")));
    assert!(daily
        .notes
        .iter()
        .any(|n| n.contains("stand_in_scope[0] is prose")));

    // v1 documents still read as one contract
    let v1 = team.contract.to_yaml().unwrap();
    let back = read_stand_in_document("a.yaml", &v1).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].shape, DocumentShape::StandInV1);
    assert_eq!(back[0].contract, team.contract);
}

#[test]
fn equivalence_files_refuse_unknown_members_and_missing_coverage() {
    let extra = EQUIVALENCES.replace("    grouped: true", "    grouped: true\n    owner: x");
    let err = read_stand_in_document("e.yaml", &extra).unwrap_err();
    assert_eq!(err.field, "contracts[0].$");
    assert!(err.message.contains("unknown member"));
    let file_extra = format!("{EQUIVALENCES}notes: x\n");
    assert_eq!(
        read_stand_in_document("e.yaml", &file_extra)
            .unwrap_err()
            .field,
        "$"
    );
    let no_cov = EQUIVALENCES.replace(
        "    mode: consistent\n    key_coverage: both\n",
        "    mode: consistent\n",
    );
    assert_eq!(
        read_stand_in_document("e.yaml", &no_cov).unwrap_err().field,
        "contracts[1].key_coverage"
    );
    let bad_mode = EQUIVALENCES.replace("mode: consistent", "mode: similar");
    assert_eq!(
        read_stand_in_document("e.yaml", &bad_mode)
            .unwrap_err()
            .field,
        "contracts[1].mode"
    );
    // an equivalence file is not an FD document
    assert!(document_shape("e.yaml", EQUIVALENCES).is_stand_in());
    assert!(!document_shape("e.yaml", EQUIVALENCES).is_fd());
    assert_eq!(
        document_shape("e.yaml", "just: text\n"),
        DocumentShape::Unknown
    );
    assert_eq!(
        document_shape("e.yaml", "schema: kumosql/contracts/v1\n"),
        DocumentShape::OtherSchema("kumosql/contracts/v1".into())
    );
}
