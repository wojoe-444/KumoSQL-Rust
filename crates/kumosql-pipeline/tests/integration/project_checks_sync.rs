//! The checks project_checks gained in KumoSQL #959, #962 and #969: partition pruning from the
//! repository's config, a re-aggregated ratio, and definition conflicts (through table profiles).

use std::collections::BTreeMap;

use kumosql_pipeline::definition_conflicts::{AttributeProfile, Profiles, TableProfileFacts};
use kumosql_pipeline::project_checks::{
    findings, findings_with, summarize_checks, ProjectFacts, CHECKS,
};
use kumosql_pipeline::{load_from_files, Pipeline};

fn project() -> Pipeline {
    let files: BTreeMap<String, String> = [
        ("workflow_settings.yaml", "defaultProject: p\ndefaultDataset: d\n"),
        ("definitions/raw.sqlx", "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }"),
        (
            "definitions/events.sqlx",
            "config { type: \"table\", bigquery: { partitionBy: \"day\", requirePartitionFilter: true } }\nSELECT DATE '2024-01-01' AS day, 1 AS user_id, 2.0 AS amount, 1.0 AS budget",
        ),
        (
            "definitions/reader.sqlx",
            "config { type: \"view\" }\nSELECT user_id FROM ${ref(\"events\")} WHERE CAST(day AS STRING) = '2024-01-01'",
        ),
        (
            "definitions/fine.sqlx",
            "config { type: \"view\" }\nSELECT user_id FROM ${ref(\"events\")} WHERE day = DATE '2024-01-01'",
        ),
        (
            "definitions/daily.sqlx",
            "config { type: \"table\" }\nSELECT user_id, SAFE_DIVIDE(SUM(amount), SUM(budget)) AS utilization FROM ${ref(\"events\")} WHERE day >= DATE '2024-01-01' GROUP BY user_id",
        ),
        (
            "definitions/rollup.sqlx",
            "config { type: \"table\" }\nSELECT AVG(utilization) AS avg_utilization FROM ${ref(\"daily\")}",
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    load_from_files(&files, None).unwrap()
}

#[test]
fn the_new_checks_are_listed_in_order() {
    let codes: Vec<&str> = CHECKS.iter().map(|(c, _, _)| *c).collect();
    assert_eq!(
        codes,
        [
            "declared_and_built",
            "disabled_read_by_enabled",
            "declared_in_several_datasets",
            "defined_twice",
            "partition_filter_required",
            "partition_not_pruned",
            "partition_check_incomplete",
            "ratio_reaggregated",
            "join_key_type_mismatch",
            "definition_conflicts",
        ]
    );
}

#[test]
fn partition_and_ratio_findings_from_the_project_alone() {
    let pipeline = project();
    let items = findings(&pipeline);
    let partition: Vec<_> = items
        .iter()
        .filter(|f| f.check == "partition_filter_required")
        .collect();
    assert_eq!(partition.len(), 1, "{items:#?}");
    assert_eq!(partition[0].table, "p.d.reader");
    assert!(
        partition[0].line.contains("partitioned on day"),
        "{}",
        partition[0].line
    );
    assert!(
        partition[0].line.contains("(function)"),
        "{}",
        partition[0].line
    );
    assert!(!items.iter().any(|f| f.table == "p.d.fine"));
    let ratios: Vec<_> = items
        .iter()
        .filter(|f| f.check == "ratio_reaggregated")
        .collect();
    assert_eq!(ratios.len(), 1, "{items:#?}");
    assert_eq!(ratios[0].table, "p.d.rollup");
    assert!(
        ratios[0].line.contains("the ratio is from d.daily"),
        "{}",
        ratios[0].line
    );
    assert_eq!(ratios[0].related, vec!["p.d.daily".to_string()]);
    let summary = summarize_checks(&pipeline, None);
    assert!(summary
        .iter()
        .any(|s| s.check == "partition_filter_required" && s.count == 1));
    // a partitioning that says otherwise (no partitioning known) is silence
    let facts = ProjectFacts {
        partitioning: Some(Box::new(|_| None)),
        ..ProjectFacts::default()
    };
    assert!(!findings_with(&pipeline, &facts)
        .iter()
        .any(|f| f.check.starts_with("partition_")));
}

struct FakeProfiles;

impl Profiles for FakeProfiles {
    fn model(&self, key: &str) -> Option<TableProfileFacts> {
        let attribute = |column: &str, meaning: &str| AttributeProfile {
            column: column.into(),
            meaning: Some(meaning.into()),
            reason: None,
            transform: "computed".into(),
        };
        match key {
            "p.d.daily" => Some(TableProfileFacts {
                attributes: vec![attribute("revenue", "agg:SUM(col:p.d.events.amount)")],
                filters: vec!["col:p.d.events.day >= DATE '2024-01-01'".into()],
                grain: Some("user_id".into()),
            }),
            "p.d.rollup" => Some(TableProfileFacts {
                attributes: vec![attribute("revenue", "agg:SUM(col:p.d.events.amount)")],
                filters: Vec::new(),
                grain: Some("single row".into()),
            }),
            _ => None,
        }
    }
}

#[test]
fn definition_conflicts_need_the_profiles() {
    let pipeline = project();
    assert!(!findings(&pipeline)
        .iter()
        .any(|f| f.check == "definition_conflicts"));
    let facts = ProjectFacts {
        profiles: Some(&FakeProfiles),
        ..ProjectFacts::default()
    };
    let items = findings_with(&pipeline, &facts);
    let conflicts: Vec<_> = items
        .iter()
        .filter(|f| f.check == "definition_conflicts")
        .collect();
    assert_eq!(conflicts.len(), 1, "{items:#?}");
    assert!(
        conflicts[0]
            .line
            .starts_with("revenue: 2 definitions in 2 tables (computed)"),
        "{}",
        conflicts[0].line
    );
    assert!(
        conflicts[0].line.contains("differ only in WHERE"),
        "{}",
        conflicts[0].line
    );
    assert_eq!(
        conflicts[0].related,
        vec!["p.d.daily".to_string(), "p.d.rollup".to_string()]
    );
}
