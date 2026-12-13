//! The in-memory project session is reachable through the `kumosql` facade.

use kumosql::pipeline::{BuildMode, ColumnRef, ProjectSession};

#[test]
fn project_session_through_the_facade() {
    let mut session: ProjectSession = kumosql::Kumo::project();
    session.add("stg.orders", "SELECT 1 AS amount").unwrap();
    session
        .add("totals", "SELECT SUM(amount) AS revenue FROM stg.orders")
        .unwrap();
    session.add("other", "SELECT 2 AS x").unwrap();
    session.snapshot();
    session
        .update("totals", "SELECT MAX(amount) AS revenue FROM stg.orders")
        .unwrap();
    let snapshot = session.snapshot();
    assert_eq!(snapshot.build_report().mode, BuildMode::Incremental);
    assert_eq!(snapshot.build_report().reused_models, vec!["other"]);
    let trace = snapshot.trace_column(&ColumnRef::new("totals", "revenue"));
    assert!(trace
        .upstream
        .contains(&ColumnRef::new("stg.orders", "amount")));
}
