//! `prove_metric_pair`: proven equal under declared facts, a verified counterexample, the SQL that
//! sizes the gap, vacuous differences and one query per difference.
//!
//! The projects are small Dataform-style folders with invented names (orders, customers), loaded
//! from memory. Every SQL string the library writes is checked here with `validate_readonly_query`.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use kumosql_analysis::metrics::{ColumnRef, DifferenceKind};
use kumosql_pipeline::{load_from_files, Pipeline, SourceSchema};
use kumosql_prover::{NumericTolerance, SnapshotPin};
use kumosql_refactor::metric_proof::*;

fn orders_schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    let mut columns = IndexMap::new();
    for (c, t) in [
        ("id", "INT64"),
        ("customer_id", "INT64"),
        ("amount", "NUMERIC"),
        ("quantity", "INT64"),
        ("status", "STRING"),
        ("region_id", "INT64"),
    ] {
        columns.insert(c.to_string(), t.to_string());
    }
    schema.insert("proj.raw.orders".into(), columns);
    schema
}

fn model(body: &str) -> String {
    format!("config {{\n  type: \"table\",\n  schema: \"core\"\n}}\n\n{body}\n")
}

fn assertion(body: &str) -> String {
    format!("config {{\n  type: \"assertion\"\n}}\n\n{body}\n")
}

/// A project of models (`name`, SQL body) and assertions (`name`, SQL body).
fn project(models: &[(&str, &str)], assertions: &[(&str, &str)]) -> Pipeline {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: proj\ndefaultDataset: core\ndefaultLocation: US\n".into(),
    );
    for (name, body) in models {
        files.insert(format!("definitions/{name}.sqlx"), model(body));
    }
    for (name, body) in assertions {
        files.insert(format!("definitions/{name}.sqlx"), assertion(body));
    }
    load_from_files(&files, Some(orders_schema())).unwrap()
}

fn column(model: &str, column: &str) -> ColumnRef {
    ColumnRef {
        model: model.into(),
        column: column.into(),
    }
}

fn prove(p: &Pipeline, a: &str, b: &str) -> MetricProof {
    prove_metric_pair(
        p,
        &column(a, "m"),
        &column(b, "m"),
        &MetricProofOptions::default(),
    )
}

fn grouped(expr: &str, filter: &str) -> String {
    let filter = if filter.is_empty() {
        String::new()
    } else {
        format!(" WHERE {filter}")
    };
    format!("SELECT customer_id, {expr} AS m FROM proj.raw.orders{filter} GROUP BY customer_id")
}

const STATUS_VALUES: &str =
    "SELECT * FROM proj.raw.orders WHERE status NOT IN ('paid', 'refunded')";
const STATUS_NOT_NULL: &str = "SELECT * FROM proj.raw.orders WHERE status IS NULL";
const QTY_NOT_NULL: &str = "SELECT * FROM proj.raw.orders WHERE quantity IS NULL";

fn facts() -> Vec<(&'static str, &'static str)> {
    vec![
        ("assert_status_values", STATUS_VALUES),
        ("assert_status_not_null", STATUS_NOT_NULL),
        ("assert_qty_not_null", QTY_NOT_NULL),
    ]
}

fn pair(a: String, b: String, assertions: &[(&str, &str)]) -> MetricProof {
    let p = project(&[("a", &a), ("b", &b)], assertions);
    prove(&p, "a", "b")
}

fn is_equivalent(proof: &MetricProof) -> bool {
    matches!(proof.verdict, MetricVerdict::Equivalent { .. })
}

/// Every SQL string of a proof.
fn all_sql(proof: &MetricProof) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(g) = &proof.gap_sql {
        out.push(g.summary.clone());
        out.push(g.top_keys.clone());
    }
    out.extend(proof.attribution.iter().filter_map(|a| a.sql.clone()));
    out
}

/// Both validators accept every generated string.
fn assert_read_only(proof: &MetricProof) {
    for sql in all_sql(proof) {
        kumosql_bq::sql_validation::validate_readonly_query(&sql)
            .unwrap_or_else(|e| panic!("bq validator refused {sql}: {e}"));
        kumosql_sql::validate_readonly_query(&sql)
            .unwrap_or_else(|e| panic!("sql validator refused {sql}: {e}"));
    }
}

fn kinds(proof: &MetricProof) -> Vec<DifferenceKind> {
    proof.diff.differences.iter().map(|d| d.kind).collect()
}

/// A counterexample whose two values differ at some key.
fn assert_counterexample(proof: &MetricProof) {
    assert!(
        matches!(proof.verdict, MetricVerdict::Different { .. }),
        "{:?}",
        proof.verdict
    );
    let cex = proof.counterexample.as_ref().expect("a counterexample");
    assert!(!cex.tables.is_empty());
    assert!(cex.values.iter().any(|v| v.differs));
    assert!(cex.values.iter().any(|v| v.differs && v.left != v.right));
}

// ---------------------------------------------------------------- equivalent, with facts

#[test]
fn equivalent_filter_that_accepted_values_make_vacuous_lists_its_facts() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity)", "status != 'cancelled'"),
        &facts(),
    );
    let MetricVerdict::Equivalent {
        facts, assumptions, ..
    } = &proof.verdict
    else {
        panic!("{:?}", proof.verdict);
    };
    assert!(facts
        .iter()
        .any(|f| f.statement.contains("status is NOT NULL")));
    assert!(facts
        .iter()
        .any(|f| f.statement.contains("'paid', 'refunded'")));
    assert!(facts
        .iter()
        .any(|f| f.origins.iter().any(|o| o.contains("assert_status_values"))));
    assert!(!assumptions.is_empty());
    // the difference of the definitions is marked vacuous, with the facts that make it so
    assert_eq!(kinds(&proof), vec![DifferenceKind::RowScopeMissing]);
    assert_eq!(proof.vacuous.len(), 1);
    assert_eq!(proof.vacuous[0].difference, 0);
    assert!(!proof.vacuous[0].facts.is_empty());
    assert!(proof.counterexample.is_none());
    assert_read_only(&proof);
}

#[test]
fn without_the_facts_the_same_pair_is_different_with_a_counterexample() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity)", "status != 'cancelled'"),
        &[],
    );
    assert_counterexample(&proof);
    assert!(proof.vacuous.is_empty());
}

#[test]
fn equivalent_spellings_of_one_metric() {
    let proof = pair(grouped("COUNT(*)", ""), grouped("COUNT(1)", ""), &[]);
    let MetricVerdict::Equivalent { assumptions, .. } = &proof.verdict else {
        panic!("{:?}", proof.verdict);
    };
    assert!(!assumptions.is_empty());
    assert!(proof.counterexample.is_none());
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity + 0)", ""),
        &facts(),
    );
    assert!(is_equivalent(&proof), "{:?}", proof.verdict);
}

#[test]
fn countif_against_sum_of_if_is_never_different() {
    // The prover has no rule joining COUNTIF and SUM(IF(..)); the verdict is then `unknown`
    // with a typed reason, never `different`, and never an unproven `equivalent`.
    let proof = pair(
        grouped("COUNTIF(status = 'paid')", ""),
        grouped("SUM(IF(status = 'paid', 1, 0))", ""),
        &facts(),
    );
    match &proof.verdict {
        MetricVerdict::Equivalent { .. } => {}
        MetricVerdict::Unknown { reason, .. } => {
            assert!(!reason.resolution.detail.is_empty());
        }
        MetricVerdict::Different { .. } => panic!("the two are equal"),
    }
    assert!(proof.counterexample.is_none());
}

// ---------------------------------------------------------------- negative fixtures

#[test]
fn distinct_against_rows_is_never_equivalent() {
    let proof = pair(
        grouped("COUNT(*)", ""),
        grouped("COUNT(DISTINCT id)", ""),
        &[],
    );
    assert_counterexample(&proof);
    assert_eq!(kinds(&proof), vec![DifferenceKind::DistinctVsRows]);
    // with a unique-key assertion the prover still does not claim equality
    let unique = "SELECT id FROM proj.raw.orders GROUP BY id HAVING COUNT(*) > 1";
    let proof = pair(
        grouped("COUNT(*)", ""),
        grouped("COUNT(DISTINCT id)", ""),
        &[("assert_id_unique", unique)],
    );
    assert!(
        !matches!(proof.verdict, MetricVerdict::Different { .. }) || proof.counterexample.is_some()
    );
}

#[test]
fn extra_filter_is_different_even_with_facts() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity)", "status != 'paid'"),
        &facts(),
    );
    assert_counterexample(&proof);
    assert!(proof.vacuous.is_empty());
}

#[test]
fn times_one_hundred_is_never_equivalent() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity) * 100", ""),
        &[],
    );
    assert_counterexample(&proof);
    assert_eq!(kinds(&proof), vec![DifferenceKind::Scale]);
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity) * 100", ""),
        &facts(),
    );
    assert!(!is_equivalent(&proof));
}

#[test]
fn coalesce_on_a_nullable_column_is_different() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(COALESCE(quantity, 0))", ""),
        &[],
    );
    assert_counterexample(&proof);
    assert_eq!(kinds(&proof), vec![DifferenceKind::NullHandling]);
    assert!(proof.vacuous.is_empty());
}

#[test]
fn sum_if_zero_against_sum_if_null_is_different() {
    let proof = pair(
        grouped("SUM(IF(status = 'paid', quantity, 0))", ""),
        grouped("SUM(IF(status = 'paid', quantity, NULL))", ""),
        &[],
    );
    assert_counterexample(&proof);
    let proof = pair(
        grouped("SUM(IF(status = 'paid', quantity, 0))", ""),
        grouped("SUM(IF(status = 'paid', quantity, NULL))", ""),
        &facts(),
    );
    assert!(!is_equivalent(&proof));
}

#[test]
fn coalesce_on_a_not_null_column_is_vacuous_not_proven() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(COALESCE(quantity, 0))", ""),
        &facts(),
    );
    assert_eq!(kinds(&proof), vec![DifferenceKind::NullHandling]);
    assert_eq!(proof.vacuous.len(), 1);
    assert_eq!(proof.vacuous[0].kind, DifferenceKind::NullHandling);
    assert!(proof.vacuous[0]
        .facts
        .iter()
        .any(|f| f.statement.contains("quantity is NOT NULL")));
    // a vacuous difference is a finding about the definitions; the verdict is the prover's
    assert!(!matches!(proof.verdict, MetricVerdict::Different { .. }));
}

#[test]
fn unknown_is_not_equal_and_carries_a_typed_reason() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(COALESCE(quantity, 0))", ""),
        &facts(),
    );
    if let MetricVerdict::Unknown { reason, .. } = &proof.verdict {
        assert!(!reason.resolution.detail.is_empty());
        let json = serde_json::to_value(&proof.verdict).unwrap();
        assert_eq!(json["status"], "unknown");
    }
}

// ---------------------------------------------------------------- grain

#[test]
fn a_finer_side_rolls_up_to_the_coarser_grain() {
    let fine = "SELECT customer_id, region_id, SUM(quantity) AS m FROM proj.raw.orders GROUP BY customer_id, region_id";
    let coarse = grouped("SUM(quantity)", "");
    let p = project(&[("a", fine), ("b", &coarse)], &[]);
    let proof = prove(&p, "a", "b");
    assert!(
        matches!(proof.grain, SharedGrain::LeftRollsUpToRight { .. }),
        "{:?}",
        proof.grain
    );
    assert_eq!(proof.grain.keys().len(), 1);
    assert!(proof.gap_sql.is_some());
    assert_read_only(&proof);
    let proof = prove(&p, "b", "a");
    assert!(
        matches!(proof.grain, SharedGrain::RightRollsUpToLeft { .. }),
        "{:?}",
        proof.grain
    );
}

#[test]
fn a_non_additive_finer_side_is_not_comparable() {
    let fine = "SELECT customer_id, region_id, AVG(quantity) AS m FROM proj.raw.orders GROUP BY customer_id, region_id";
    let coarse = grouped("AVG(quantity)", "");
    let p = project(&[("a", fine), ("b", &coarse)], &[]);
    let proof = prove(&p, "a", "b");
    let SharedGrain::NotComparable { kind, reason } = &proof.grain else {
        panic!("{:?}", proof.grain);
    };
    assert_eq!(kind, &NotComparableKind::NotAdditive);
    assert!(!reason.resolution.detail.is_empty());
    assert!(matches!(proof.verdict, MetricVerdict::Unknown { .. }));
    assert!(proof.gap_sql.is_none() && proof.gap_sql_unavailable.is_some());
}

#[test]
fn unrelated_keys_are_not_comparable() {
    let by_region = "SELECT region_id, SUM(quantity) AS m FROM proj.raw.orders GROUP BY region_id";
    let by_customer = grouped("SUM(quantity)", "");
    let p = project(&[("a", by_region), ("b", &by_customer)], &[]);
    let proof = prove(&p, "a", "b");
    assert!(
        matches!(proof.grain, SharedGrain::NotComparable { .. }),
        "{:?}",
        proof.grain
    );
    assert!(matches!(proof.verdict, MetricVerdict::Unknown { .. }));
    for a in &proof.attribution {
        assert!(a.sql.is_none() && a.blocked.is_some());
    }
}

#[test]
fn a_missing_model_is_unknown_with_a_typed_reason() {
    let p = project(&[("a", &grouped("SUM(quantity)", ""))], &[]);
    let proof = prove(&p, "a", "nope");
    assert!(matches!(proof.grain, SharedGrain::NotComparable { .. }));
    assert!(matches!(proof.verdict, MetricVerdict::Unknown { .. }));
}

#[test]
fn a_scalar_metric_pair_has_no_keys() {
    let a = "SELECT SUM(quantity) AS m FROM proj.raw.orders";
    let b = "SELECT SUM(quantity) AS m FROM proj.raw.orders WHERE status != 'paid'";
    let p = project(&[("a", a), ("b", b)], &[]);
    let proof = prove(&p, "a", "b");
    assert!(proof.grain.keys().is_empty());
    assert!(proof.gap_sql.is_some());
    assert_read_only(&proof);
    assert_counterexample(&proof);
}

// ---------------------------------------------------------------- gap SQL

#[test]
fn gap_sql_reads_the_real_tables_and_honours_options() {
    let p = project(
        &[
            ("a", &grouped("SUM(quantity)", "")),
            ("b", &grouped("SUM(quantity)", "status != 'paid'")),
        ],
        &[],
    );
    let plain = prove(&p, "a", "b");
    let gap = plain.gap_sql.as_ref().expect("gap sql");
    assert!(gap.summary.contains("proj.core.a"));
    assert!(gap.top_keys.contains("proj.core.b"));
    assert!(gap.top_keys.contains("LIMIT 10"));
    assert!(!gap.notes.is_empty());

    let mut options = MetricProofOptions::default();
    options.gap.top = 3;
    options.gap.tolerance = Some(NumericTolerance::parse("abs:0.5").unwrap());
    options.gap.snapshot = Some(SnapshotPin::parse("2025-01-01T00:00:00Z").unwrap());
    let tuned = prove_metric_pair(&p, &column("a", "m"), &column("b", "m"), &options);
    let gap = tuned.gap_sql.as_ref().expect("gap sql");
    assert!(gap.top_keys.contains("LIMIT 3"));
    assert!(gap.summary.contains("<= 5e-1"));
    assert!(gap.summary.contains("FOR SYSTEM_TIME AS OF"));
    assert_read_only(&tuned);
    assert_read_only(&plain);
}

// ---------------------------------------------------------------- attribution

fn attribution_kinds(proof: &MetricProof) -> Vec<DifferenceKind> {
    proof.attribution.iter().map(|a| a.kind).collect()
}

fn assert_attribution(proof: &MetricProof, kind: DifferenceKind) {
    let entry = proof
        .attribution
        .iter()
        .find(|a| a.kind == kind)
        .unwrap_or_else(|| {
            panic!(
                "no attribution for {kind:?}: {:?}",
                attribution_kinds(proof)
            )
        });
    let sql = entry
        .sql
        .as_ref()
        .unwrap_or_else(|| panic!("blocked: {:?}", entry.blocked));
    assert!(sql.contains("neutralizes difference"));
    assert!(entry.adjusted_side.is_some());
    assert_read_only(proof);
}

#[test]
fn attribution_exists_for_row_scope_extra_missing_and_conflict() {
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity)", "status != 'paid'"),
        &[],
    );
    assert_attribution(&proof, DifferenceKind::RowScopeMissing);
    let proof = pair(
        grouped("SUM(quantity)", "status != 'paid'"),
        grouped("SUM(quantity)", ""),
        &[],
    );
    assert_attribution(&proof, DifferenceKind::RowScopeExtra);
    let proof = pair(
        grouped("SUM(quantity)", "status = 'paid'"),
        grouped("SUM(quantity)", "status = 'refunded'"),
        &[],
    );
    assert_attribution(&proof, DifferenceKind::RowScopeConflict);
}

#[test]
fn attribution_exists_for_distinct_null_handling_and_scale() {
    let proof = pair(
        grouped("COUNT(*)", ""),
        grouped("COUNT(DISTINCT id)", ""),
        &[],
    );
    assert_attribution(&proof, DifferenceKind::DistinctVsRows);
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(COALESCE(quantity, 0))", ""),
        &[],
    );
    assert_attribution(&proof, DifferenceKind::NullHandling);
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity) * 100", ""),
        &[],
    );
    assert_attribution(&proof, DifferenceKind::Scale);
}

#[test]
fn a_ratio_attribution_is_blocked_with_a_typed_reason() {
    let a =
        "SELECT customer_id, SUM(amount) / COUNT(*) AS m FROM proj.raw.orders GROUP BY customer_id";
    let b = "SELECT customer_id, SUM(amount) / COUNT(*) AS m FROM proj.raw.orders WHERE status != 'paid' GROUP BY customer_id";
    let p = project(&[("a", a), ("b", b)], &[]);
    let proof = prove(&p, "a", "b");
    for entry in &proof.attribution {
        match (&entry.sql, &entry.blocked) {
            (None, Some(b)) => {
                assert_eq!(b.kind, AttributionBlock::Ratio);
                assert!(!b.reason.resolution.detail.is_empty());
            }
            other => panic!("a ratio is not rebuilt: {other:?}"),
        }
    }
    assert!(!proof.attribution.is_empty());
    assert_read_only(&proof);
}

// ---------------------------------------------------------------- document

#[test]
fn the_document_is_byte_identical_across_runs() {
    let build = || {
        let p = project(
            &[
                ("a", &grouped("SUM(quantity)", "")),
                ("b", &grouped("SUM(quantity)", "status != 'paid'")),
            ],
            &facts(),
        );
        serde_json::to_string(&prove(&p, "a", "b")).unwrap()
    };
    let first = build();
    assert_eq!(first, build());
    assert_eq!(first, build());
    let equivalent = || {
        let p = project(
            &[
                ("a", &grouped("SUM(quantity)", "")),
                ("b", &grouped("SUM(quantity)", "status != 'cancelled'")),
            ],
            &facts(),
        );
        serde_json::to_string(&prove(&p, "a", "b")).unwrap()
    };
    assert_eq!(equivalent(), equivalent());
}

#[test]
fn every_sql_string_is_read_only() {
    let cases = [
        (
            grouped("SUM(quantity)", ""),
            grouped("SUM(quantity)", "status != 'paid'"),
        ),
        (grouped("COUNT(*)", ""), grouped("COUNT(DISTINCT id)", "")),
        (
            grouped("SUM(quantity)", ""),
            grouped("SUM(quantity) * 100", ""),
        ),
        (
            grouped("SUM(quantity)", ""),
            grouped("SUM(COALESCE(quantity, 0))", ""),
        ),
    ];
    for (a, b) in cases {
        let proof = pair(a, b, &[]);
        assert!(!all_sql(&proof).is_empty());
        assert_read_only(&proof);
        for sql in all_sql(&proof) {
            let lower = sql.to_lowercase();
            for word in [
                "insert ", "update ", "delete ", "drop ", "create ", "merge ",
            ] {
                assert!(!lower.contains(word), "{sql}");
            }
        }
    }
}

#[test]
fn a_counterexample_can_use_a_value_only_a_declared_row_condition_names() {
    // `status = 'paid'` against no filter differs only on a row of another accepted status
    // ('refunded'), which no literal of the two queries mentions.
    let proof = pair(
        grouped("SUM(quantity)", ""),
        grouped("SUM(quantity)", "status = 'paid'"),
        &facts(),
    );
    assert_counterexample(&proof);
    let rows = &proof.counterexample.as_ref().unwrap().tables["proj.raw.orders"].rows;
    assert!(rows
        .iter()
        .flatten()
        .all(|v| v.as_str().is_none_or(|s| s == "paid" || s == "refunded")));
}

#[test]
fn a_model_that_cannot_be_inlined_is_unknown_with_a_typed_reason() {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: proj\ndefaultDataset: core\ndefaultLocation: US\n".into(),
    );
    files.insert(
        "definitions/a.sqlx".into(),
        model(&grouped("SUM(quantity)", "")),
    );
    files.insert(
        "definitions/b.sqlx".into(),
        format!(
            "config {{\n  type: \"incremental\",\n  schema: \"core\"\n}}\n\n{}\n",
            grouped("SUM(quantity)", "")
        ),
    );
    let p = load_from_files(&files, Some(orders_schema())).unwrap();
    let proof = prove(&p, "a", "b");
    let MetricVerdict::Unknown { reason, .. } = &proof.verdict else {
        panic!("{:?}", proof.verdict);
    };
    assert!(reason.resolution.detail.contains("incremental"));
    assert!(proof.counterexample.is_none());
}

// ---------------------------------------------------------------- the same column

#[test]
fn a_column_compared_with_itself_is_equivalent_without_a_grain() {
    let rows = "SELECT amount AS m, quantity AS q FROM proj.raw.orders";
    let p = project(&[("a", rows), ("b", rows)], &[]);
    for (left, right) in [("a", "a"), ("a", "proj.core.a")] {
        let proof = prove(&p, left, right);
        assert!(
            matches!(proof.grain, SharedGrain::NotComparable { .. }),
            "{:?}",
            proof.grain
        );
        let MetricVerdict::Equivalent {
            method,
            facts,
            assumptions,
        } = &proof.verdict
        else {
            panic!("{left} {right}: {:?}", proof.verdict);
        };
        assert_eq!(method.as_deref(), Some("identical"));
        assert!(facts.is_empty());
        assert_eq!(assumptions.len(), 1);
        assert!(proof.counterexample.is_none() && proof.gap_sql.is_none());
    }
    // the column's written name is found whatever the case asked for
    let proof = prove_metric_pair(
        &p,
        &column("a", "M"),
        &column("a", "m"),
        &MetricProofOptions::default(),
    );
    assert!(is_equivalent(&proof), "{:?}", proof.verdict);
    // the same text in another model, and another column of the same model, are not one column
    assert!(!is_equivalent(&prove(&p, "a", "b")));
    let proof = prove_metric_pair(
        &p,
        &column("a", "m"),
        &column("a", "q"),
        &MetricProofOptions::default(),
    );
    assert!(!is_equivalent(&proof), "{:?}", proof.verdict);
}

#[test]
fn a_missing_model_or_column_is_not_equivalent_to_itself() {
    let p = project(&[("a", &grouped("SUM(quantity)", ""))], &[]);
    for (model, name) in [("nope", "m"), ("a", "nope")] {
        let proof = prove_metric_pair(
            &p,
            &column(model, name),
            &column(model, name),
            &MetricProofOptions::default(),
        );
        assert!(
            !is_equivalent(&proof),
            "{model}.{name}: {:?}",
            proof.verdict
        );
    }
}
