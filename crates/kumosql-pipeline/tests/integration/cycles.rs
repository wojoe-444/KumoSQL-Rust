//! Cycle diagnostics: edges in order, their origins, the class, and only cycle members affected.

use std::collections::BTreeMap;

use kumosql_pipeline::cycles::{Cycle, CycleClass, OriginKind, MAX_CYCLES_PER_COMPONENT};
use kumosql_pipeline::*;

fn project(actions: &[(&str, &str)]) -> Pipeline {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: p\ndefaultDataset: d\ndefaultLocation: US\n".into(),
    );
    files.insert(
        "definitions/raw_events.sqlx".into(),
        "config {type: \"declaration\"}".into(),
    );
    for (path, text) in actions {
        files.insert(path.to_string(), text.to_string());
    }
    load_from_files(&files, None).unwrap()
}

fn sql_files(pairs: &[(&str, &str)]) -> Pipeline {
    let files: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    load_from_files(&files, None).unwrap()
}

fn only(cycles: &[Cycle]) -> &Cycle {
    assert_eq!(cycles.len(), 1, "{cycles:#?}");
    &cycles[0]
}

fn cycle_codes(p: &Pipeline) -> Vec<String> {
    p.all_diagnostics()
        .iter()
        .filter(|d| d.code == "cycle")
        .map(|d| d.model.clone())
        .collect()
}

#[test]
fn incremental_self_reference_is_benign_and_has_a_line() {
    let p = project(&[(
        "definitions/events.sqlx",
        "config {type: \"incremental\"}\nSELECT id FROM ${ref(\"raw_events\")}\n${when(incremental(), `WHERE id > (SELECT MAX(id) FROM ${self()})`)}\n",
    )]);
    let report = p.cycle_report();
    assert!(report.cycles.is_empty(), "{report:#?}");
    let cycle = only(&report.benign);
    assert_eq!(cycle.class, CycleClass::IncrementalSelfReference);
    assert_eq!(cycle.models, ["p.d.events"]);
    let edge = &cycle.edges[0];
    assert_eq!(
        (edge.model.as_str(), edge.depends_on.as_str()),
        ("p.d.events", "p.d.events")
    );
    let origin = &edge.origins[0];
    assert_eq!(origin.kind, OriginKind::IncrementalSelfReference);
    assert_eq!(origin.file.as_deref(), Some("definitions/events.sqlx"));
    assert_eq!(origin.line, Some(3));
    // not a dependency cycle: no diagnostic, nobody is "cyclic"
    assert!(p.cyclic_models().is_empty());
    assert!(cycle_codes(&p).is_empty());
}

#[test]
fn assertion_in_the_loop_is_classed_assertion_ref() {
    let p = project(&[
        (
            "definitions/orders.sqlx",
            "config {\n  type: \"table\",\n  dependencies: [\"check_orders\"]\n}\nSELECT id FROM ${ref(\"raw_events\")}\n",
        ),
        (
            "definitions/check_orders.sqlx",
            "config {type: \"assertion\"}\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL\n",
        ),
    ]);
    let report = p.cycle_report();
    assert!(report.cycles.is_empty(), "{report:#?}");
    let cycle = only(&report.benign);
    assert_eq!(cycle.class, CycleClass::AssertionRef);
    assert_eq!(cycle.edges.len(), 2);
    let dep = cycle
        .edges
        .iter()
        .find(|e| e.model == "p.d.orders")
        .unwrap();
    assert_eq!(dep.origins[0].kind, OriginKind::ConfigDependency);
    assert_eq!(dep.origins[0].line, Some(3));
    let read = cycle
        .edges
        .iter()
        .find(|e| e.model != "p.d.orders")
        .unwrap();
    assert_eq!(read.origins[0].kind, OriginKind::Ref);
    assert_eq!(read.origins[0].line, Some(2));
    assert_eq!(
        read.origins[0].file.as_deref(),
        Some("definitions/check_orders.sqlx")
    );
}

#[test]
fn a_post_operation_loop_is_classed_operations_dependency() {
    let p = project(&[
        (
            "definitions/daily.sqlx",
            "config {type: \"table\"}\nSELECT id FROM ${ref(\"raw_events\")}\npost_operations {\n  INSERT INTO ${ref(\"audit\")} SELECT id FROM ${ref(\"raw_events\")}\n}\n",
        ),
        (
            "definitions/audit.sqlx",
            "config {type: \"table\"}\nSELECT id FROM ${ref(\"daily\")}\n",
        ),
    ]);
    let report = p.cycle_report();
    assert!(report.cycles.is_empty(), "{report:#?}");
    let cycle = only(&report.benign);
    assert_eq!(cycle.class, CycleClass::OperationsDependency);
    let op = cycle.edges.iter().find(|e| e.model == "p.d.daily").unwrap();
    assert_eq!(op.depends_on, "p.d.audit");
    assert_eq!(op.origins[0].kind, OriginKind::PostOperation);
    assert_eq!(op.origins[0].line, Some(4));
}

#[test]
fn two_and_three_model_cycles_are_true_cycles_with_ordered_edges() {
    let p = project(&[
        (
            "definitions/a.sqlx",
            "config {type: \"table\"}\nSELECT id FROM ${ref(\"b\")}\n",
        ),
        (
            "definitions/b.sqlx",
            "config {type: \"table\"}\nSELECT id FROM ${ref(\"a\")}\n",
        ),
        (
            "definitions/x.sqlx",
            "config {type: \"table\"}\nSELECT id FROM ${ref(\"y\")}\n",
        ),
        (
            "definitions/y.sqlx",
            "config {type: \"table\"}\nSELECT id FROM ${ref(\"z\")}\n",
        ),
        (
            "definitions/z.sqlx",
            "config {type: \"table\"}\n\nSELECT id FROM ${ref(\"x\")}\n",
        ),
    ]);
    let report = p.cycle_report();
    assert!(report.benign.is_empty(), "{report:#?}");
    assert_eq!(report.cycles.len(), 2, "{report:#?}");
    assert!(report
        .cycles
        .iter()
        .all(|c| c.class == CycleClass::TrueCycle));
    let two = &report.cycles[0];
    assert_eq!(two.models, ["p.d.a", "p.d.b"]);
    assert_eq!(two.edge_count, 2);
    let three = &report.cycles[1];
    assert_eq!(three.models, ["p.d.x", "p.d.y", "p.d.z"]);
    // each edge starts where the previous one ends, and the last returns to the first model
    for (i, edge) in three.edges.iter().enumerate() {
        assert_eq!(edge.depends_on, three.edges[(i + 1) % 3].model);
        assert_eq!(edge.origins[0].kind, OriginKind::Ref);
    }
    let z = three.edges.iter().find(|e| e.model == "p.d.z").unwrap();
    assert_eq!(z.origins[0].line, Some(3));
    assert_eq!(z.origins[0].file.as_deref(), Some("definitions/z.sqlx"));
    // the diagnostic names the class and the path
    let message = p
        .all_diagnostics()
        .into_iter()
        .find(|d| d.code == "cycle" && d.model == "p.d.a")
        .unwrap()
        .message;
    assert!(
        message.contains("true_cycle: p.d.a -> p.d.b -> p.d.a"),
        "{message}"
    );
    // the same report every time
    assert_eq!(report, p.cycle_report());
}

#[test]
fn models_outside_a_cycle_keep_their_lineage() {
    let p = sql_files(&[
        ("up.sql", "SELECT 1 AS id"),
        ("a.sql", "SELECT id FROM up UNION ALL SELECT id FROM b"),
        ("b.sql", "SELECT id FROM a"),
        ("down.sql", "SELECT id FROM b"),
        ("far.sql", "SELECT id FROM down"),
    ]);
    // only the members of the cycle are on it
    assert_eq!(p.cyclic_models(), ["a", "b"]);
    assert_eq!(cycle_codes(&p).len(), 2);
    // readers of the cycle come after it, in order, and are traced
    let order = p.topological_order();
    let pos = |k: &str| order.iter().position(|o| o == k).unwrap();
    assert!(pos("up") < pos("a") && pos("up") < pos("b"));
    assert!(pos("b") < pos("down") && pos("down") < pos("far"));
    for model in ["up", "down", "far"] {
        let record = &p.explain_lineage()[&ColumnRef::new(model, "id")];
        assert_ne!(record.status, LineageStatus::Unknown, "{model}: {record:?}");
    }
    let down = p.upstream_columns(&ColumnRef::new("down", "id"));
    assert!(down.contains(&ColumnRef::new("b", "id")), "{down:?}");
    assert!(!p.completeness().view("graph"));
}

#[test]
fn a_busy_component_lists_a_bounded_number_of_cycles_and_says_so() {
    // six models that each read all the others: far more simple cycles than the cap
    let names = ["m1", "m2", "m3", "m4", "m5", "m6"];
    let files: Vec<(String, String)> = names
        .iter()
        .map(|n| {
            let reads: Vec<String> = names
                .iter()
                .filter(|o| *o != n)
                .map(|o| format!("SELECT id FROM {o}"))
                .collect();
            (format!("{n}.sql"), reads.join(" UNION ALL "))
        })
        .collect();
    let pairs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    let p = sql_files(&pairs);
    let report = p.cycle_report();
    assert_eq!(report.cycles.len(), MAX_CYCLES_PER_COMPONENT);
    assert_eq!(report.capped.len(), 1);
    assert_eq!(report.capped[0].listed, MAX_CYCLES_PER_COMPONENT);
    assert_eq!(report.capped[0].component.len(), 6);
    // the shortest cycle through the first model is a two-model one
    assert!(report.cycles.iter().any(|c| c.edge_count == 2));
    assert_eq!(report, p.cycle_report());
}
