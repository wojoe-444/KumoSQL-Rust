//! #318: an analyst wants to remove an unused customer `LEFT JOIN` from an orders model.
//!
//! Everything here is synthetic and in memory: a Dataform project as file text, a Tableau
//! workbook as XML text and hand-made rows for the local evaluator. No warehouse, credentials,
//! files, index or network are used. Each step calls a public KumoSQL API and the assertions
//! check what that API actually returned. Run with `--nocapture` to print the evidence.
//! The analyst-facing explanation is `docs/join-removal-walkthrough.md`.

use std::collections::{BTreeMap, BTreeSet};

use kumosql::assets::bi_workbook::{find_field, read_workbook, tables_read, WorkbookView};
use kumosql::checks::{dataform_assertion, violation_sql, CheckOptions, TableRef};
use kumosql::contracts::{Contract, ContractSet, ProverBridge};
use kumosql::facts::propagation::Propagator;
use kumosql::facts::{
    col, AdmissionContext, EvidenceTable, Fact, FactGraph, Predicate, SelectionPolicy,
};
use kumosql::pipeline::boundary::reports::{
    ColumnCoverage, ColumnRole, ReportAsset, ReportColumn, ReportDependencies, ReportDependency,
    ReportProvenance,
};
use kumosql::pipeline::fact_propagation::propagate_pipeline;
use kumosql::pipeline::{
    assess_change_with_reports, load_from_files, ChangeKind, ImpactOptions, Pipeline, SourceSchema,
};
use kumosql::prover::containment::{ContainmentPolicy, ContainmentSemantics};
use kumosql::prover::{
    assess, certificate, check_containment_with, evaluate_sql, prove_equivalent, AdmissionCode,
    AdmissionPolicy, ContainmentStatus, Database, Discharge, EquivalenceResult, EquivalenceStatus,
    PremiseKind, ProofOutcome, ProveOptions, ProverSchema, SearchConfig, Table, TableSchema, Value,
};
use kumosql::refactor::change_report::{build_change_report, ReportOptions};
use kumosql::refactor::pipeline_equivalence::inlined;
use kumosql::rewrite::query_optimizer::{search_deletions_admitting, Catalog};
use serde_json::json;

// ------------------------------------------------------------------------------- the project

const PROJECT: &str = "synthetic-project";
const ORDERS: &str = "synthetic-project.raw.orders";
const RECORDS: &str = "synthetic-project.raw.customer_records";
const CUSTOMERS: &str = "synthetic-project.mart.customers";
const ENRICHED: &str = "synthetic-project.mart.orders_enriched";
const SUMMARY: &str = "synthetic-project.mart.revenue_summary";
const REGIONS: &str = "synthetic-project.mart.customer_regions";

/// Which customer relation the orders model joins before the edit.
#[derive(Clone, Copy)]
enum Join {
    /// `customers`: one row per `customer_id`, grouped from the raw records upstream.
    Grouped,
    /// The raw `customer_records`, which may hold several rows per customer.
    Raw,
    /// The join removed: the proposed edit.
    Removed,
}

fn orders_model(join: Join) -> String {
    let body = "config { type: \"table\", description: \"One row per order line\" }\n\
                SELECT o.order_id, o.customer_id, o.amount\n\
                FROM ${ref(\"orders\")} AS o\n";
    match join {
        Join::Grouped => format!(
            "{body}LEFT JOIN ${{ref(\"customers\")}} AS c\n  ON o.customer_id = c.customer_id\n"
        ),
        Join::Raw => format!(
            "{body}LEFT JOIN ${{ref(\"customer_records\")}} AS c\n  ON o.customer_id = c.customer_id\n"
        ),
        Join::Removed => body.to_string(),
    }
}

fn project_files(join: Join) -> BTreeMap<String, String> {
    let files = [
        (
            "workflow_settings.yaml",
            format!("defaultProject: {PROJECT}\ndefaultDataset: mart\ndefaultAssertionDataset: assertions\n"),
        ),
        (
            "definitions/sources/orders.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "orders" }"#.to_string(),
        ),
        (
            "definitions/sources/customer_records.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "customer_records" }"#
                .to_string(),
        ),
        (
            "definitions/customers.sqlx",
            "config { type: \"table\", description: \"One row per customer\" }\n\
             SELECT customer_id, MAX(region) AS region\n\
             FROM ${ref(\"customer_records\")}\n\
             GROUP BY customer_id\n"
                .to_string(),
        ),
        ("definitions/orders_enriched.sqlx", orders_model(join)),
        (
            "definitions/revenue_summary.sqlx",
            "config { type: \"table\" }\n\
             SELECT SUM(amount) AS revenue, COUNT(*) AS order_lines,\n\
             \x20      COUNT(DISTINCT order_id) AS order_count\n\
             FROM ${ref(\"orders_enriched\")}\n"
                .to_string(),
        ),
        (
            // the unaffected consumer: it reads the customers model, never the orders model
            "definitions/customer_regions.sqlx",
            "config { type: \"table\" }\n\
             SELECT region, COUNT(*) AS customers\n\
             FROM ${ref(\"customers\")}\n\
             GROUP BY region\n"
                .to_string(),
        ),
        (
            // a reader whose column use cannot be resolved: an opaque operation
            "definitions/finance_export.sqlx",
            "config { type: \"operations\", hasOutput: true }\n\
             EXECUTE IMMEDIATE CONCAT('CREATE OR REPLACE TABLE ${self()} AS SELECT * FROM ', '${ref(\"orders_enriched\")}')\n"
                .to_string(),
        ),
    ];
    files
        .into_iter()
        .map(|(path, text)| (path.to_string(), text))
        .collect()
}

fn source_schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    schema.insert(
        ORDERS.into(),
        [
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
        ]
        .into_iter()
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect(),
    );
    schema.insert(
        RECORDS.into(),
        [("customer_id", "INT64"), ("region", "STRING")]
            .into_iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect(),
    );
    schema
}

fn pipeline(join: Join) -> Pipeline {
    load_from_files(&project_files(join), Some(source_schema())).expect("synthetic project loads")
}

/// Declared types and complete column lists of the sources (bound inputs, not premises).
fn source_prover_schema() -> ProverSchema {
    let mut schema = ProverSchema::new();
    schema.add_table(
        ORDERS,
        TableSchema::new(["order_id", "customer_id", "amount"]).with_types([
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
        ]),
    );
    schema.add_table(
        RECORDS,
        TableSchema::new(["customer_id", "region"])
            .with_types([("customer_id", "INT64"), ("region", "STRING")]),
    );
    schema
}

fn customers_table() -> TableSchema {
    TableSchema::new(["customer_id", "region"])
        .with_types([("customer_id", "INT64"), ("region", "STRING")])
}

fn options(schema: ProverSchema) -> ProveOptions {
    ProveOptions {
        schema: Some(schema),
        ..ProveOptions::default()
    }
}

/// Accept the input facts for this operation. Runtime errors remain observable.
fn with_facts() -> AdmissionPolicy {
    AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: false,
        authorized_column_types: false,
    }
}

fn codes(admission: &kumosql::prover::Admission) -> Vec<AdmissionCode> {
    admission.summary().reasons
}

fn show(label: &str, left: &str, right: &str, result: &EquivalenceResult, opts: &ProveOptions) {
    let assessment = assess(left, right, result, opts);
    let strict = result.admission(left, right, opts, &AdmissionPolicy::default());
    let authorized = result.admission(left, right, opts, &with_facts());
    eprintln!(
        "\n[{label}]\n  status: {:?} via {:?}\n  outcome: {}\n  premises:",
        result.status,
        result.proof_method,
        assessment.outcome.as_str()
    );
    for p in &assessment.premises {
        eprintln!("    - {:?} / {:?}: {}", p.kind, p.discharge, p.text);
    }
    for c in &assessment.missing {
        eprintln!("  missing: {}", c.text);
    }
    eprintln!(
        "  default policy: permitted={} {:?}",
        strict.permitted,
        codes(&strict)
    );
    eprintln!(
        "  authorized facts only: permitted={} {:?}",
        authorized.permitted,
        codes(&authorized)
    );
}

// ------------------------------------------------------------------------------ evaluation

fn int(v: i64) -> Value {
    Value::Int(v)
}

fn database(orders: &[(i64, i64, i64)], records: &[(i64, &str)]) -> Database {
    let mut db = Database::new();
    db.insert(
        ORDERS,
        Table {
            columns: vec!["order_id".into(), "customer_id".into(), "amount".into()],
            rows: orders
                .iter()
                .map(|&(o, c, a)| vec![int(o), int(c), int(a)])
                .collect(),
        },
    );
    db.insert(
        RECORDS,
        Table {
            columns: vec!["customer_id".into(), "region".into()],
            rows: records
                .iter()
                .map(|&(c, r)| vec![int(c), Value::Str(r.into())])
                .collect(),
        },
    );
    db
}

/// The revenue summary of a project version, computed from source rows by inlining every
/// upstream model (the same SQL the proofs compare).
fn summary_rows(p: &Pipeline, db: &Database) -> Vec<Vec<Value>> {
    let (sql, _) = inlined(p, SUMMARY, &[]).expect("summary inlines");
    evaluate_sql(&sql, db).expect("summary evaluates").rows
}

// ------------------------------------------------------------------------------ the workbook

const WORKBOOK: &str = r#"<?xml version='1.0' encoding='utf-8' ?>
<!-- A synthetic workbook for KumoSQL's join-removal walkthrough; it copies no real workbook. -->
<workbook version='18.1'>
  <datasources>
    <datasource caption='Revenue summary' inline='true' name='federated.revenue' version='18.1'>
      <connection class='federated'>
        <named-connections>
          <named-connection caption='bigquery' name='bigquery.synthetic'>
            <connection CATALOG='synthetic-project' class='bigquery' project='synthetic-project' schema='mart' />
          </named-connection>
        </named-connections>
        <relation connection='bigquery.synthetic' name='revenue_summary' table='[synthetic-project.mart].[revenue_summary]' type='table' />
        <cols>
          <map key='[order_count]' value='[revenue_summary].[order_count]' />
          <map key='[order_lines]' value='[revenue_summary].[order_lines]' />
          <map key='[revenue]' value='[revenue_summary].[revenue]' />
        </cols>
      </connection>
      <column caption='Revenue per Order' datatype='real' name='[Calculation_1]' role='measure' type='quantitative'>
        <calculation class='tableau' formula='SUM([revenue]) / SUM([order_count])' />
      </column>
      <column caption='Orders' datatype='integer' name='[order_count]' role='measure' type='quantitative' />
      <column caption='Order Lines' datatype='integer' name='[order_lines]' role='measure' type='quantitative' />
      <column caption='Revenue' datatype='integer' name='[revenue]' role='measure' type='quantitative' />
    </datasource>
    <datasource caption='Customer regions' inline='true' name='federated.regions' version='18.1'>
      <connection class='federated'>
        <named-connections>
          <named-connection caption='bigquery' name='bigquery.synthetic'>
            <connection CATALOG='synthetic-project' class='bigquery' project='synthetic-project' schema='mart' />
          </named-connection>
        </named-connections>
        <relation connection='bigquery.synthetic' name='customer_regions' table='[synthetic-project.mart].[customer_regions]' type='table' />
        <cols>
          <map key='[customers]' value='[customer_regions].[customers]' />
          <map key='[region]' value='[customer_regions].[region]' />
        </cols>
      </connection>
      <column caption='Customers' datatype='integer' name='[customers]' role='measure' type='quantitative' />
      <column caption='Region' datatype='string' name='[region]' role='dimension' type='nominal' />
    </datasource>
    <datasource caption='Regional targets' inline='true' name='federated.targets' version='18.1'>
      <connection class='federated'>
        <named-connections>
          <named-connection caption='bigquery' name='bigquery.synthetic'>
            <connection CATALOG='synthetic-project' class='bigquery' project='synthetic-project' schema='mart' />
          </named-connection>
        </named-connections>
        <relation connection='bigquery.synthetic' name='Targets' type='text'>SELECT region, target FROM &lt;Parameters.Target Table&gt;</relation>
      </connection>
      <column caption='Target' datatype='integer' name='[target]' role='measure' type='quantitative' />
    </datasource>
  </datasources>
  <worksheets>
    <worksheet name='Revenue KPI'>
      <table>
        <view>
          <datasources><datasource caption='Revenue summary' name='federated.revenue' /></datasources>
          <datasource-dependencies datasource='federated.revenue'>
            <column caption='Revenue' datatype='integer' name='[revenue]' role='measure' type='quantitative' />
            <column-instance column='[revenue]' derivation='Sum' name='[sum:revenue:qk]' pivot='key' type='quantitative' />
          </datasource-dependencies>
        </view>
        <rows />
        <cols>[federated.revenue].[sum:revenue:qk]</cols>
      </table>
    </worksheet>
    <worksheet name='Revenue per Order'>
      <table>
        <view>
          <datasources><datasource caption='Revenue summary' name='federated.revenue' /></datasources>
          <datasource-dependencies datasource='federated.revenue'>
            <column caption='Revenue per Order' datatype='real' name='[Calculation_1]' role='measure' type='quantitative'>
              <calculation class='tableau' formula='SUM([revenue]) / SUM([order_count])' />
            </column>
            <column caption='Orders' datatype='integer' name='[order_count]' role='measure' type='quantitative' />
            <column caption='Revenue' datatype='integer' name='[revenue]' role='measure' type='quantitative' />
            <column-instance column='[Calculation_1]' derivation='User' name='[usr:Calculation_1:qk]' pivot='key' type='quantitative' />
          </datasource-dependencies>
        </view>
        <rows />
        <cols>[federated.revenue].[usr:Calculation_1:qk]</cols>
      </table>
    </worksheet>
    <worksheet name='Order Lines'>
      <table>
        <view>
          <datasources><datasource caption='Revenue summary' name='federated.revenue' /></datasources>
          <datasource-dependencies datasource='federated.revenue'>
            <column caption='Order Lines' datatype='integer' name='[order_lines]' role='measure' type='quantitative' />
            <column-instance column='[order_lines]' derivation='Sum' name='[sum:order_lines:qk]' pivot='key' type='quantitative' />
          </datasource-dependencies>
        </view>
        <rows />
        <cols>[federated.revenue].[sum:order_lines:qk]</cols>
      </table>
    </worksheet>
    <worksheet name='Customers by Region'>
      <table>
        <view>
          <datasources><datasource caption='Customer regions' name='federated.regions' /></datasources>
          <datasource-dependencies datasource='federated.regions'>
            <column caption='Customers' datatype='integer' name='[customers]' role='measure' type='quantitative' />
            <column caption='Region' datatype='string' name='[region]' role='dimension' type='nominal' />
            <column-instance column='[customers]' derivation='Sum' name='[sum:customers:qk]' pivot='key' type='quantitative' />
            <column-instance column='[region]' derivation='None' name='[none:region:nk]' pivot='key' type='nominal' />
          </datasource-dependencies>
        </view>
        <rows>[federated.regions].[none:region:nk]</rows>
        <cols>[federated.regions].[sum:customers:qk]</cols>
      </table>
    </worksheet>
  </worksheets>
  <dashboards>
    <dashboard name='Executive Revenue'>
      <zones>
        <zone h='100000' id='1' type-v2='layout-basic' w='100000' x='0' y='0'>
          <zone h='33000' id='2' name='Revenue KPI' w='100000' x='0' y='0' />
          <zone h='33000' id='3' name='Revenue per Order' w='100000' x='0' y='33000' />
          <zone h='34000' id='4' name='Order Lines' w='100000' x='0' y='66000' />
        </zone>
      </zones>
    </dashboard>
    <dashboard name='Customer Footprint'>
      <zones>
        <zone h='100000' id='1' type-v2='layout-basic' w='100000' x='0' y='0'>
          <zone h='100000' id='2' name='Customers by Region' w='100000' x='0' y='0' />
        </zone>
      </zones>
    </dashboard>
  </dashboards>
</workbook>
"#;

fn workbook_view() -> WorkbookView {
    read_workbook(WORKBOOK.as_bytes(), "synthetic_revenue.twb")
        .expect("synthetic workbook reads")
        .view()
}

/// One report declaration per dashboard and warehouse table, built from the workbook's own field
/// references. The workbook lists fields, not every condition, so coverage is `partial`.
fn workbook_reports(view: &WorkbookView) -> (ReportDependencies, Vec<String>) {
    let mut by_asset: BTreeMap<(String, String), BTreeSet<ReportColumn>> = BTreeMap::new();
    let mut gaps = Vec::new();
    for source in tables_read(view) {
        for unparsed in &source.unparsed {
            gaps.push(format!(
                "data source {:?}: relation {:?} not read ({})",
                source.datasource, unparsed.relation, unparsed.reason
            ));
        }
        for read in &source.tables {
            let ds = view
                .datasources
                .iter()
                .find(|d| d.name == source.name)
                .expect("data source");
            for field in &ds.fields {
                let found = find_field(view, &field.caption, Some(&source.name));
                for m in &found.matches {
                    let Some(remote) = m.remote.as_deref() else {
                        continue;
                    };
                    let role = if m.read_by.is_empty() {
                        ColumnRole::Projection
                    } else {
                        ColumnRole::Calculation
                    };
                    let column = remote
                        .rsplit('.')
                        .next()
                        .unwrap_or(remote)
                        .trim_matches(['[', ']'])
                        .to_string();
                    let reached = m
                        .dashboards
                        .iter()
                        .map(|d| d.name.clone())
                        .collect::<BTreeSet<_>>();
                    for dashboard in reached {
                        by_asset
                            .entry((dashboard, read.table.clone()))
                            .or_default()
                            .insert(ReportColumn {
                                name: column.clone(),
                                role: Some(role),
                            });
                    }
                }
            }
        }
    }
    let declarations = by_asset
        .into_iter()
        .map(|((dashboard, table), columns)| ReportDependency {
            asset: ReportAsset {
                id: format!("synthetic_revenue.twb!{dashboard}"),
                kind: "dashboard".into(),
                name: dashboard,
            },
            table,
            coverage: ColumnCoverage::Partial,
            columns: columns.into_iter().collect(),
            provenance: ReportProvenance {
                source: "synthetic_revenue.twb".into(),
                captured_on: "2026-12-12".parse().unwrap(),
                catalog_entities: Vec::new(),
            },
        })
        .collect();
    (
        ReportDependencies::new(declarations).expect("valid report declarations"),
        gaps,
    )
}

/// The lines of the orders model the edit removes: the proposed source edit.
fn removed_lines(before: &Pipeline, after: &Pipeline) -> Vec<String> {
    let kept: BTreeSet<&str> = after.models[ENRICHED].raw_text.lines().collect();
    before.models[ENRICHED]
        .raw_text
        .lines()
        .filter(|l| !kept.contains(l))
        .map(str::to_string)
        .collect()
}

// ================================================================================== the tests

/// Criterion 1: the compiled dependency graph is not the column and measure impact.
#[test]
fn compiled_graph_is_not_column_impact() {
    let before = pipeline(Join::Grouped);
    let after = pipeline(Join::Removed);
    assert!(
        before.models.contains_key(ENRICHED) && before.models.contains_key(REGIONS),
        "{:?}",
        before.models.keys().collect::<Vec<_>>()
    );

    // Graph: the orders model depends on the customers model, and the edit drops that edge.
    let deps = |p: &Pipeline| -> Vec<String> {
        p.models[ENRICHED]
            .dependencies
            .iter()
            .map(|t| format!("{}.{}.{}", t.database, t.schema, t.name))
            .collect()
    };
    eprintln!(
        "orders_enriched depends on: before {:?}, after {:?}",
        deps(&before),
        deps(&after)
    );
    assert!(deps(&before).iter().any(|d| d == CUSTOMERS));
    assert!(!deps(&after).iter().any(|d| d == CUSTOMERS));

    // Columns: no output column of the orders model comes from the customers model, and the
    // output columns are the same after the edit.
    let mut traced = BTreeSet::new();
    for (column, record) in before.explain_lineage() {
        if column.table == ENRICHED {
            let sources: Vec<String> = record
                .sources
                .iter()
                .map(|s| format!("{}.{}", s.table, s.dotted()))
                .collect();
            eprintln!("  orders_enriched.{} <- {sources:?}", column.dotted());
            assert_eq!(sources, [format!("{ORDERS}.{}", column.dotted())]);
            traced.insert(column.dotted());
        }
    }
    assert_eq!(traced.len(), 3);
    assert_eq!(
        before.output_columns(ENRICHED),
        after.output_columns(ENRICHED)
    );

    // The change report reads the same graph: one read removed, readers listed.
    let report = build_change_report(
        &before,
        &after,
        &ReportOptions {
            skip_overlaps: true,
            generated_at: Some("2026-12-12T00:00:00Z".into()),
            ..ReportOptions::default()
        },
    );
    let change = report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == "mart.orders_enriched")
        .expect("the orders model changed")
        .clone();
    eprintln!(
        "change report: reads removed {}, consumers {}, verification {}",
        change["contract"]["reads_removed"], change["consumers"], change["verification"]["label"]
    );
    assert_eq!(change["contract"]["reads_removed"], json!([CUSTOMERS]));
    let consumers = change["consumers"]["models"].as_array().unwrap();
    assert!(consumers.contains(&json!("mart.revenue_summary")));
    assert!(!consumers.contains(&json!("mart.customer_regions")));
    // Without a key or a proof the rewrite gate does not call the edit proven.
    assert_ne!(change["verification"]["label"], "proven");

    // The unaffected consumer: it reads the customers model, which the edit does not change,
    // and it is the only model a change to `customers.region` reaches.
    let impact = assess_change_with_reports(
        &before,
        ChangeKind::DropColumn,
        CUSTOMERS,
        Some("region"),
        &[],
        &ImpactOptions::default(),
        &ReportDependencies::default(),
    )
    .unwrap();
    let reached: Vec<&str> = impact.affected.iter().map(|a| a.model.as_str()).collect();
    eprintln!("customers.region reaches {reached:?}");
    assert_eq!(reached, [REGIONS]);
}

/// Criterion 2: the safe case, with the customer key coming from the upstream `GROUP BY`.
#[test]
fn safe_case_key_from_upstream_grouping() {
    let before = pipeline(Join::Grouped);
    let after = pipeline(Join::Removed);

    // Proposed edit (text only; nothing is written).
    let removed = removed_lines(&before, &after);
    eprintln!("proposed edit removes: {removed:#?}");
    assert_eq!(removed.len(), 2);
    assert!(removed[0].starts_with("LEFT JOIN ${ref(\"customers\")}"));

    // Unused joined columns: the customers model offers these, the orders model outputs none.
    let joined = before.output_columns(CUSTOMERS);
    eprintln!("joined columns {joined:?}; only `customer_id` is read, in the ON condition");
    assert_eq!(joined, ["customer_id", "region"]);

    // Premise source: fact propagation derives the key of `customers` from its GROUP BY.
    let mut graph = FactGraph::new();
    let (_, report) = propagate_pipeline(&before, &mut graph, &Propagator::new());
    let key = Fact::unique(CUSTOMERS)
        .columns(["customer_id"])
        .build()
        .unwrap();
    assert!(
        graph.supported().contains(&key.id()),
        "the GROUP BY key should propagate: {report:#?}"
    );
    let explanation = graph.explain(&key.id()).unwrap();
    let rules: Vec<&str> = explanation
        .steps
        .iter()
        .flat_map(|s| s.derivations.iter().map(|d| d.rule.as_str()))
        .collect();
    eprintln!("key of customers derived by {rules:?}, from no assumed fact");
    assert!(rules.contains(&"group/key_unique"));

    // Multiplicity argument, as a replayable local certificate (grouping, not a declared key).
    let opts = options(source_prover_schema());
    let cert_left = format!(
        "SELECT o.order_id FROM `{ORDERS}` AS o LEFT JOIN (SELECT customer_id FROM `{RECORDS}` GROUP BY customer_id) AS c ON o.customer_id = c.customer_id"
    );
    let cert_right = format!("SELECT o.order_id FROM `{ORDERS}` AS o");
    let recorded = certificate::record(&cert_left, &cert_right, &opts).expect("supported shape");
    let steps: Vec<String> = recorded
        .steps
        .iter()
        .map(|s| format!("{:?}", s.rule))
        .collect();
    eprintln!("certificate steps (one projected column): {steps:?}");
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[2], "RemoveUnusedLeftJoin");
    certificate::replay(&recorded, &cert_left, &cert_right, &opts).expect("replays");

    // Verification of the whole edited query: every upstream model inlined to the sources.
    let (left, _) = inlined(&before, ENRICHED, &[]).expect("before inlines");
    let (right, _) = inlined(&after, ENRICHED, &[]).expect("after inlines");
    let whole = prove_equivalent(&left, &right, &opts);
    show(
        "whole edited query, grouping inlined",
        &left,
        &right,
        &whole,
        &opts,
    );
    let outcome = assess(&left, &right, &whole, &opts).outcome;
    let strict = whole.admission(&left, &right, &opts, &AdmissionPolicy::default());
    assert!(!strict.permitted || outcome == ProofOutcome::Unconditional);
    assert_eq!(
        outcome,
        ProofOutcome::Unresolved,
        "The prover does not yet read uniqueness from this inlined GROUP BY. \
         Update docs/join-removal-walkthrough.md when this changes."
    );
    assert_eq!(
        certificate::record(&left, &right, &opts).err(),
        Some(certificate::ReplayError::Unsupported),
        "GAP: the v1 certificate shape is one projected column over a plain grouped key. \
         Update the walkthrough."
    );

    // A propagation trace alone cannot authorize the key. The strict bridge
    // has no SQL plan with which to check the group/key_unique step.
    assert!(!graph.is_given(&key.id()));
    let bridge = ProverBridge::build(
        &graph,
        &EvidenceTable::new(),
        SelectionPolicy::strict(),
        &AdmissionContext::new(),
    );
    assert!(!bridge.admission().authorizes(&key.id()));

    // Check this fixture's exact producer independently. MAX(region) adds
    // one value per group and cannot split a customer into two groups.
    // No raw or stale producer may inherit the key from this trace.
    let expected_sql =
        format!("SELECT customer_id, MAX(region) AS region FROM `{RECORDS}` GROUP BY customer_id");
    let expected = kumosql::sql::parse_query(&expected_sql).unwrap();
    let matches_producer = |sql: &str| kumosql::sql::parse_query(sql).is_ok_and(|q| q == expected);
    for project in [&before, &after] {
        let sql = &project.models[CUSTOMERS].sql;
        assert!(matches_producer(sql), "{sql}");
    }
    assert!(!matches_producer(&format!("{expected_sql}, region")));
    assert!(!matches_producer(&format!(
        "SELECT customer_id, region FROM `{RECORDS}`"
    )));
    let Some(Fact::Unique(derived)) = graph.fact(&key.id()) else {
        panic!("missing the checked customer key")
    };
    let mut keyed = source_prover_schema();
    keyed.add_table(
        CUSTOMERS,
        customers_table().with_unique_key(&derived.columns),
    );
    let keyed = options(keyed);
    let model_left = before.models[ENRICHED].sql.clone();
    let model_right = after.models[ENRICHED].sql.clone();
    let with_key = prove_equivalent(&model_left, &model_right, &keyed);
    show(
        "orders model, propagated key as a schema fact",
        &model_left,
        &model_right,
        &with_key,
        &keyed,
    );
    assert!(with_key.proven(), "{}", with_key.reason);
    let assessment = assess(&model_left, &model_right, &with_key, &keyed);
    // A schema fact is a declaration to the prover, whatever produced it.
    assert_eq!(assessment.outcome, ProofOutcome::Conditional);
    assert!(assessment
        .premises
        .iter()
        .any(|p| p.kind == PremiseKind::DeclaredFact && p.discharge == Discharge::External));
    let decision = kumosql::rewrite::verify_rewrite_admitting(
        &model_left,
        &model_right,
        None,
        &keyed,
        &with_facts(),
    );
    assert!(decision.trusted(), "{decision:#?}");

    // Rows: an unmatched order and two raw records for one customer (grouped away upstream).
    let db = database(
        &[(1, 10, 100), (2, 20, 50), (3, 99, 70)],
        &[(10, "east"), (10, "east"), (20, "west")],
    );
    let mut left_rows = evaluate_sql(&left, &db).unwrap().rows;
    let mut right_rows = evaluate_sql(&right, &db).unwrap().rows;
    left_rows.sort_by_key(|row| format!("{row:?}"));
    right_rows.sort_by_key(|row| format!("{row:?}"));
    eprintln!("rows before {left_rows:?}\nrows after  {right_rows:?}");
    assert_eq!(left_rows, right_rows);
    assert!(right_rows.iter().any(|row| row[1] == int(99)));
    let measures = summary_rows(&before, &db);
    eprintln!("revenue, order_lines, order_count: {measures:?} before and after");
    assert_eq!(measures, [vec![int(220), int(3), int(3)]]);
    assert_eq!(measures, summary_rows(&after, &db));
}

/// Criterion 3: only a declared uniqueness contract, kept conditional and scoped.
#[test]
fn declared_contract_only() {
    let before = pipeline(Join::Grouped);
    let after = pipeline(Join::Removed);
    let left = before.models[ENRICHED].sql.clone();
    let right = after.models[ENRICHED].sql.clone();
    let with_inputs = |mut schema: ProverSchema| {
        // Types and column lists are bound inputs a contract does not carry.
        schema.add_table(CUSTOMERS, customers_table());
        for (table, ts) in source_prover_schema().tables {
            schema.add_table(&table, ts);
        }
        options(schema)
    };

    let key = Fact::unique(CUSTOMERS)
        .columns(["customer_id"])
        .build()
        .unwrap();
    let mut set = ContractSet::named("walkthrough contracts");
    set.add(Contract::declared(key.clone()).label("customers_key"))
        .unwrap();
    let bridge = ProverBridge::from_contracts(
        &set,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    let (schema, applied) = bridge.to_schema();
    let notes = bridge.notes(&applied);
    eprintln!("contract notes: {:?}", notes.assumptions);
    assert_eq!(bridge.converted().len(), 1);
    assert!(notes
        .assumptions
        .iter()
        .any(|n| n.contains("not established")));
    let opts = with_inputs(schema);
    let proof = prove_equivalent(&left, &right, &opts);
    show("declared contract only", &left, &right, &proof, &opts);
    assert!(proof.proven(), "{}", proof.reason);
    let assessment = assess(&left, &right, &proof, &opts);
    assert_eq!(assessment.outcome, ProofOutcome::Conditional);
    let strict = proof.admission(&left, &right, &opts, &AdmissionPolicy::default());
    assert!(!strict.permitted);
    assert!(strict
        .reasons
        .iter()
        .any(|r| r.code == AdmissionCode::ExternalPremise && r.detail.contains("is unique in")));
    let authorized = proof.admission(&left, &right, &opts, &with_facts());
    assert!(authorized.permitted, "{authorized:?}");
    assert!(codes(&authorized).contains(&AdmissionCode::AuthorizedPremise));
    assert!(
        !bridge.converted()[0].authorized,
        "a declaration is still an assumption"
    );

    // The proposed-edit search keeps the join unless the caller accepts the key.
    let mut catalog = Catalog::default();
    for (table, cols) in [
        (ORDERS, ["order_id", "customer_id", "amount"].as_slice()),
        (CUSTOMERS, ["customer_id", "region"].as_slice()),
    ] {
        let table = table.to_lowercase();
        catalog
            .columns
            .insert(table.clone(), cols.iter().map(|c| c.to_string()).collect());
        catalog.types.insert(
            table,
            cols.iter()
                .map(|c| {
                    let t = if *c == "region" { "STRING" } else { "INT64" };
                    (c.to_string(), t.to_string())
                })
                .collect(),
        );
    }
    catalog
        .keys
        .insert(CUSTOMERS.to_lowercase(), vec![vec!["customer_id".into()]]);
    let (_, refused) =
        search_deletions_admitting(&left, &catalog, 20, None, &AdmissionPolicy::default());
    assert!(refused.is_empty());
    let (edited, steps) = search_deletions_admitting(&left, &catalog, 20, None, &with_facts());
    eprintln!("deletions admitted under authorized facts: {steps:?}");
    assert_eq!(steps, ["drop_join"]);
    assert!(!edited.to_uppercase().contains("LEFT JOIN"), "{edited}");
    assert!(
        kumosql::rewrite::verify_rewrite_admitting(&left, &edited, None, &opts, &with_facts(),)
            .trusted()
    );

    // A scoped contract (rows with a region) is a scoped key, never widened to a table key:
    // the unfiltered join may match customers without a region, so it stays.
    let scoped = Fact::unique(CUSTOMERS)
        .columns(["customer_id"])
        .filter(Predicate::is_not_null(col("region")))
        .build()
        .unwrap();
    let mut scoped_set = ContractSet::named("scoped contracts");
    scoped_set
        .add(Contract::declared(scoped).label("customers_key_with_region"))
        .unwrap();
    let scoped_bridge = ProverBridge::from_contracts(
        &scoped_set,
        SelectionPolicy::contractual(),
        &AdmissionContext::new(),
    );
    assert!(scoped_bridge.carried().is_empty());
    assert_eq!(scoped_bridge.converted().len(), 1);
    assert!(matches!(
        scoped_bridge.converted()[0].target,
        kumosql::contracts::ProverFact::ScopedUniqueKey { .. }
    ));
    let (scoped_schema, scoped_applied) = scoped_bridge.to_schema();
    assert!(scoped_schema
        .table(CUSTOMERS)
        .unwrap()
        .unique_keys
        .is_empty());
    let scoped_opts = with_inputs(scoped_schema);
    let scoped_proof = prove_equivalent(&left, &right, &scoped_opts);
    show(
        "scoped contract only",
        &left,
        &right,
        &scoped_proof,
        &scoped_opts,
    );
    assert!(!scoped_proof.proven());
    assert!(
        !scoped_proof
            .admission(&left, &right, &scoped_opts, &with_facts())
            .permitted
    );
    // A join filtered to exactly that scope can go, and the proof names the contract (#401).
    let filtered = left.replace(
        "ON o.customer_id = c.customer_id",
        "ON o.customer_id = c.customer_id AND c.region IS NOT NULL",
    );
    assert_ne!(filtered, left, "{left}");
    let filtered_proof = prove_equivalent(&filtered, &right, &scoped_opts);
    show(
        "join filtered to the contract's scope",
        &filtered,
        &right,
        &filtered_proof,
        &scoped_opts,
    );
    assert!(filtered_proof.proven(), "{}", filtered_proof.reason);
    let relied: Vec<_> = filtered_proof
        .assumptions
        .iter()
        .flat_map(|a| scoped_applied.sources_of(a))
        .collect();
    assert_eq!(relied.len(), 1, "{:?}", filtered_proof.assumptions);
    assert_eq!(relied[0].fact, scoped_set.contracts()[0].fact.id());
    assert!(
        filtered_proof
            .admission(&filtered, &right, &scoped_opts, &with_facts())
            .permitted
    );

    // What would establish the key: a zero-row violation query and a Dataform assertion.
    let check = violation_sql(
        &key,
        &CheckOptions::new().bind(CUSTOMERS, TableRef::table(CUSTOMERS)),
    )
    .unwrap();
    let assertion = dataform_assertion(
        &key,
        &CheckOptions::new().bind(CUSTOMERS, TableRef::dataform("customers")),
    )
    .unwrap();
    eprintln!(
        "\nviolation query:\n{}\n\n{}:\n{}",
        check.sql, assertion.file_name, assertion.source
    );
    assert!(check.sql.contains("HAVING COUNT(*) > 1"));
    assert_eq!(assertion.fact, key.id());
    assert!(assertion.source.contains("type: \"assertion\""));
    assert!(assertion.source.contains("${ref(\"customers\")}"));

    // Without any contract the prover names the same obligation and its own check query.
    let unkeyed = prove_equivalent(&left, &right, &with_inputs(ProverSchema::new()));
    let needed: Vec<&str> = unkeyed.conditions.iter().map(|c| c.text.as_str()).collect();
    eprintln!("without a contract: {:?}, needs {needed:?}", unkeyed.status);
    assert!(!unkeyed.proven());
    assert!(needed
        .iter()
        .any(|t| t.contains("(customer_id) is unique in synthetic-project.mart.customers")));
}

/// Criterion 4: one order with two matching customer records.
#[test]
fn fanout_blocks_removal() {
    let before = pipeline(Join::Raw);
    let after = pipeline(Join::Removed);
    let (left, _) = inlined(&before, ENRICHED, &[]).unwrap();
    let (right, _) = inlined(&after, ENRICHED, &[]).unwrap();
    let opts = options(source_prover_schema());
    let proof = prove_equivalent(&left, &right, &opts);
    show("raw customer records, no key", &left, &right, &proof, &opts);
    assert_eq!(proof.status, EquivalenceStatus::NotEquivalent);
    for policy in [AdmissionPolicy::default(), with_facts()] {
        let admission = proof.admission(&left, &right, &opts, &policy);
        assert!(!admission.permitted);
        assert_eq!(codes(&admission), [AdmissionCode::Witness]);
    }
    let witness = proof.counterexample.as_ref().expect("a checked witness");
    eprintln!(
        "prover witness: {}",
        serde_json::to_string(witness).unwrap()
    );
    assert_eq!(witness.tables[RECORDS].len(), 2);

    // The analyst's case, checked on the evaluator: revenue doubles, the distinct count holds.
    let db = database(&[(1, 10, 100)], &[(10, "east"), (10, "east (duplicate)")]);
    let measures_before = summary_rows(&before, &db);
    let measures_after = summary_rows(&after, &db);
    eprintln!(
        "revenue, order_lines, order_count: before {measures_before:?}, after {measures_after:?}"
    );
    assert_eq!(measures_before, [vec![int(200), int(2), int(1)]]);
    assert_eq!(measures_after, [vec![int(100), int(1), int(1)]]);

    // Per measure, over the whole inlined summary.
    let (summary_left, _) = inlined(&before, SUMMARY, &[]).unwrap();
    let (summary_right, _) = inlined(&after, SUMMARY, &[]).unwrap();
    let all = "SELECT SUM(amount) AS revenue, COUNT(*) AS order_lines, COUNT(DISTINCT order_id) AS order_count";
    assert!(summary_left.starts_with(all), "{summary_left}");
    for (measure, expr, expected) in [
        (
            "revenue",
            "SUM(amount) AS revenue",
            ProofOutcome::WitnessedDifference,
        ),
        (
            "order_count",
            "COUNT(DISTINCT order_id) AS order_count",
            ProofOutcome::Conditional,
        ),
    ] {
        let l = summary_left.replacen(all, &format!("SELECT {expr}"), 1);
        let r = summary_right.replacen(all, &format!("SELECT {expr}"), 1);
        let result = prove_equivalent(&l, &r, &opts);
        show(&format!("measure {measure}"), &l, &r, &result, &opts);
        let outcome = assess(&l, &r, &result, &opts).outcome;
        assert!(!result.admission(&l, &r, &opts, &with_facts()).permitted);
        assert_eq!(
            outcome, expected,
            "{measure}: a distinct count cannot observe fanout, but the prover proves it only \
             under the key (GAP). Update the walkthrough when this changes."
        );
    }

    // As bags of rows the edit is refuted. As sets it is not, though the check is inconclusive.
    for semantics in [ContainmentSemantics::Bag, ContainmentSemantics::Set] {
        let schema = source_prover_schema();
        let result = check_containment_with(
            &left,
            &right,
            Some(&schema),
            semantics,
            &SearchConfig::default(),
        );
        let decision = result.decision(
            &left,
            &right,
            Some(&schema),
            &ContainmentPolicy {
                semantics,
                columns_by_position: true,
                admission: AdmissionPolicy::default(),
            },
        );
        eprintln!(
            "before within after as {semantics:?}: {:?}, permitted {} {:?}",
            result.status,
            decision.admission.permitted,
            decision.admission.summary().reasons
        );
        assert!(!decision.admission.permitted);
        match semantics {
            ContainmentSemantics::Bag => assert_eq!(result.status, ContainmentStatus::NotContained),
            ContainmentSemantics::Set => assert_ne!(result.status, ContainmentStatus::NotContained),
        }
    }
}

/// Criterion 5: impacted models and dashboard fields with evidence paths; cost only from
/// caller-supplied evidence. Also the lineage the tools cannot resolve.
#[test]
fn impacted_models_dashboards_and_cost() {
    let before = pipeline(Join::Raw);
    let after = pipeline(Join::Removed);
    let view = workbook_view();
    let (reports, gaps) = workbook_reports(&view);
    for d in reports.declarations() {
        let cols: Vec<&str> = d.columns.iter().map(|c| c.name.as_str()).collect();
        eprintln!("workbook: {} reads {} {cols:?}", d.asset.name, d.table);
    }
    eprintln!("workbook gaps: {gaps:#?}");
    assert_eq!(gaps.len(), 1, "the custom SQL data source stays unresolved");

    // Hop 1: a fanout change touches every output column of the orders model, so the impact
    // API is asked per column. Readers it cannot analyze are listed, not guessed.
    let mut models: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut unknown = BTreeSet::new();
    let mut possibly = BTreeSet::new();
    for column in before.output_columns(ENRICHED) {
        let impact = assess_change_with_reports(
            &before,
            ChangeKind::ChangeExpression,
            ENRICHED,
            Some(&column),
            &[],
            &ImpactOptions::default(),
            &reports,
        )
        .unwrap();
        for a in &impact.affected {
            models
                .entry(a.model.clone())
                .or_default()
                .insert(format!("{column} ({:?}, path {:?})", a.severity, a.path));
        }
        for u in &impact.unknown {
            unknown.insert(format!("{}: {}", u.model, u.reason));
        }
        for r in &impact.reports {
            possibly.insert(format!(
                "{} via {}: {:?}",
                r.asset.name, r.via_table, r.effect
            ));
        }
    }
    eprintln!("models reached: {models:#?}\nunresolved readers: {unknown:?}");
    eprintln!("dashboards from hop 1: {possibly:?}");
    assert!(models.contains_key(SUMMARY));
    assert!(!models.contains_key(REGIONS));
    assert!(unknown
        .iter()
        .any(|u| u.starts_with("synthetic-project.mart.finance_export")));
    assert!(!possibly.is_empty());
    assert!(possibly
        .iter()
        .all(|p| p.starts_with("Executive Revenue") && p.ends_with("PossiblyAffected")));

    // Hop 2: which summary columns trace to the orders model, and what actually changes on the
    // fanout rows. Column lineage cannot see a row count, so the evaluator decides.
    let db = database(&[(1, 10, 100)], &[(10, "east"), (10, "east (duplicate)")]);
    let measured_before = summary_rows(&before, &db);
    let measured_after = summary_rows(&after, &db);
    let summary_columns = before.output_columns(SUMMARY);
    let mut changed_fields = BTreeMap::new();
    for (i, column) in summary_columns.iter().enumerate() {
        let trace = before.trace_column(&kumosql::pipeline::ColumnRef::new(SUMMARY, column));
        let traced: Vec<String> = trace
            .sources
            .iter()
            .map(|s| format!("{}.{}", s.table, s.dotted()))
            .collect();
        let changed = measured_before[0][i] != measured_after[0][i];
        eprintln!(
            "revenue_summary.{column}: lineage {traced:?}, changed on the fanout rows: {changed}"
        );
        if !changed {
            continue;
        }
        let impact = assess_change_with_reports(
            &before,
            ChangeKind::ChangeExpression,
            SUMMARY,
            Some(column),
            &[],
            &ImpactOptions::default(),
            &reports,
        )
        .unwrap();
        for r in &impact.reports {
            for m in &r.matched_columns {
                // Evidence path: workbook field, sheets (directly or through calculations).
                let field = find_field(&view, &m.name, None);
                for f in &field.matches {
                    let mut path: Vec<String> = f.sheets.clone();
                    path.extend(
                        f.sheets_through_calculations
                            .iter()
                            .map(|t| format!("{} (through {})", t.sheet, t.via.join(" > "))),
                    );
                    changed_fields.insert(
                        format!("{} / {}", r.asset.name, f.caption),
                        format!(
                            "{ENRICHED} -> {SUMMARY}.{column} -> [{}] {} -> {path:?} ({:?})",
                            f.datasource, f.caption, r.effect
                        ),
                    );
                }
            }
        }
    }
    eprintln!("dashboard fields: {changed_fields:#?}");
    assert_eq!(
        changed_fields
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "Executive Revenue / Order Lines",
            "Executive Revenue / Revenue"
        ]
    );
    assert!(changed_fields["Executive Revenue / Revenue"].contains("Revenue per Order"));
    let order_lines =
        before.trace_column(&kumosql::pipeline::ColumnRef::new(SUMMARY, "order_lines"));
    assert!(
        order_lines.sources.is_empty(),
        "COUNT(*) reads no column: lineage alone misses this measure"
    );

    // Cost: nothing supplied, nothing claimed. A caller's figures are echoed with their basis.
    let base = ReportOptions {
        skip_overlaps: true,
        generated_at: Some("2026-12-12T00:00:00Z".into()),
        ..ReportOptions::default()
    };
    let cost_of = |options: &ReportOptions| {
        build_change_report(&before, &after, options)["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["model"] == "mart.orders_enriched")
            .unwrap()["cost"]
            .clone()
    };
    let unavailable = cost_of(&base);
    assert_eq!(unavailable["basis"], json!("unavailable"));
    assert!(unavailable["missing_input"]
        .as_str()
        .is_some_and(|m| !m.is_empty()));
    let supplied = json!({"basis": "estimate", "before": 12.5, "after": 7.5});
    let with_costs = ReportOptions {
        costs: BTreeMap::from([("mart.orders_enriched".to_string(), supplied.clone())]),
        ..base.clone()
    };
    assert_eq!(cost_of(&with_costs), supplied);
}
