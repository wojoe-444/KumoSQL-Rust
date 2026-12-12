//! Scoped row conditions in predicate and expression proofs (#64): positive proofs with the exact
//! premises they list, and adversarial cases (UNKNOWN-permitting conditions, scope mismatch,
//! null-extended aliases, `SAFE_DIVIDE` denominators, errors, volatility, result types).

use kumosql_prover::*;

fn orders() -> TableSchema {
    TableSchema::new([
        "id", "status", "paid_at", "amount", "qty", "start_d", "end_d", "cust",
    ])
    .with_types([
        ("id", "INT64"),
        ("status", "STRING"),
        ("paid_at", "INT64"),
        ("amount", "INT64"),
        ("qty", "INT64"),
        ("start_d", "INT64"),
        ("end_d", "INT64"),
        ("cust", "INT64"),
    ])
    .with_not_null(["id"])
}

fn customers() -> TableSchema {
    TableSchema::new(["id", "name", "tier"])
        .with_types([("id", "INT64"), ("name", "STRING"), ("tier", "STRING")])
        .with_not_null(["id"])
}

fn with(conditions: Vec<RowCondition>) -> ProverSchema {
    let mut o = orders();
    o.row_conditions = conditions;
    ProverSchema::new()
        .with_table("orders", o)
        .with_table("customers", customers())
}

fn paid_has_paid_at() -> RowCondition {
    RowCondition::new(
        "paid_has_paid_at",
        Some("status = 'paid'"),
        "paid_at IS NOT NULL",
    )
    .unwrap()
}

fn status_enum() -> RowCondition {
    RowCondition::new("status_enum", None, "status IN ('open', 'paid', 'void')").unwrap()
}

fn amount_range() -> RowCondition {
    RowCondition::new("amount_range", None, "amount >= 0 AND amount <= 100").unwrap()
}

fn prove(schema: &ProverSchema, a: &str, b: &str) -> SmtEquivalenceResult {
    let opts = SmtOptions {
        schema: Some(schema),
        counterexamples: false,
        conditional: false,
        ..SmtOptions::default()
    };
    prove_equivalent_smt(a, b, &opts)
}

fn proven(schema: &ProverSchema, a: &str, b: &str) -> SmtEquivalenceResult {
    let r = prove(schema, a, b);
    assert_eq!(
        r.status,
        SmtStatus::Proven,
        "{a}\n vs {b}\n {}\n {:?}",
        r.reason,
        r.diagnostics
    );
    r
}

fn not_proven(schema: &ProverSchema, a: &str, b: &str) {
    let r = prove(schema, a, b);
    assert_ne!(
        r.status,
        SmtStatus::Proven,
        "unsound: {a}\n vs {b}\n assumptions: {:?}",
        r.assumptions
    );
}

fn lists(r: &SmtEquivalenceResult, label: &str) -> bool {
    r.assumptions
        .iter()
        .any(|a| a.contains(&format!("row condition `{label}`")))
}

// ------------------------------------------------------------------ filter absorption

#[test]
fn filter_absorption_lists_exactly_the_condition_it_used() {
    let schema = with(vec![paid_has_paid_at(), status_enum(), amount_range()]);
    let r = proven(
        &schema,
        "SELECT id FROM orders WHERE status = 'paid' AND paid_at IS NOT NULL",
        "SELECT id FROM orders WHERE status = 'paid'",
    );
    assert!(lists(&r, "paid_has_paid_at"));
    assert!(!lists(&r, "status_enum"));
    assert!(!lists(&r, "amount_range"));
    // without the condition nothing is proven
    not_proven(
        &with(vec![status_enum(), amount_range()]),
        "SELECT id FROM orders WHERE status = 'paid' AND paid_at IS NOT NULL",
        "SELECT id FROM orders WHERE status = 'paid'",
    );
}

#[test]
fn enum_and_range_conditions_absorb_filters() {
    let schema = with(vec![status_enum(), amount_range()]);
    let r = proven(
        &schema,
        "SELECT id FROM orders WHERE status <> 'void' AND amount >= 0",
        "SELECT id FROM orders WHERE status IN ('open', 'paid')",
    );
    assert!(lists(&r, "status_enum"));
    assert!(lists(&r, "amount_range"));
    // boundary values: the range is closed at both ends
    not_proven(
        &schema,
        "SELECT id FROM orders WHERE amount > 0",
        "SELECT id FROM orders WHERE amount >= 0",
    );
    proven(
        &schema,
        "SELECT id FROM orders WHERE amount > 100 OR amount < 0",
        "SELECT id FROM orders WHERE FALSE",
    );
}

#[test]
fn cross_column_inequalities_are_read() {
    let c = RowCondition::new("window", None, "start_d <= end_d").unwrap();
    let schema = with(vec![c]);
    proven(
        &schema,
        "SELECT id FROM orders WHERE start_d > end_d",
        "SELECT id FROM orders WHERE FALSE",
    );
}

// ------------------------------------------------- TRUE versus UNKNOWN

#[test]
fn a_condition_that_permits_unknown_does_not_remove_null_rows() {
    let strict = with(vec![amount_range()]);
    let lenient = with(vec![RowCondition::new("amount_check", None, "amount >= 0")
        .unwrap()
        .unknown_permitted()]);
    // TRUE reading: no NULL amount exists, so the filter keeps every row
    proven(
        &strict,
        "SELECT id FROM orders WHERE amount >= 0",
        "SELECT id FROM orders",
    );
    // CHECK reading: rows with a NULL amount pass the check and are rejected by the filter
    not_proven(
        &lenient,
        "SELECT id FROM orders WHERE amount >= 0",
        "SELECT id FROM orders",
    );
    // what it does give: no negative amount, and NULL-or-nonnegative holds everywhere
    proven(
        &lenient,
        "SELECT id FROM orders WHERE amount < 0",
        "SELECT id FROM orders WHERE FALSE",
    );
    proven(
        &lenient,
        "SELECT id FROM orders WHERE amount IS NULL OR amount >= 0",
        "SELECT id FROM orders",
    );
    // and it never makes a column NOT NULL
    not_proven(
        &lenient,
        "SELECT id FROM orders WHERE amount IS NOT NULL",
        "SELECT id FROM orders",
    );
}

// ------------------------------------------------------------ select-list values

#[test]
fn unreachable_case_arms_and_coalesce_collapse_under_a_scoped_condition() {
    let schema = with(vec![paid_has_paid_at(), status_enum()]);
    // dead arm: status is one of three values
    let r = proven(
        &schema,
        "SELECT CASE WHEN status = 'refunded' THEN 1 WHEN status = 'paid' THEN 2 ELSE 3 END AS v FROM orders",
        "SELECT CASE WHEN status = 'paid' THEN 2 ELSE 3 END AS v FROM orders",
    );
    assert!(lists(&r, "status_enum"));
    // guarded COALESCE: in the paid arm paid_at is never NULL
    let r = proven(
        &schema,
        "SELECT CASE WHEN status = 'paid' THEN COALESCE(paid_at, 0) ELSE paid_at END AS v FROM orders",
        "SELECT paid_at AS v FROM orders",
    );
    assert!(lists(&r, "paid_has_paid_at"));
    assert!(!lists(&r, "status_enum"));
    // the query's own WHERE is a premise too, not an assumption
    let r = proven(
        &schema,
        "SELECT COALESCE(paid_at, 0) AS v FROM orders WHERE status = 'paid'",
        "SELECT paid_at AS v FROM orders WHERE status = 'paid'",
    );
    assert!(lists(&r, "paid_has_paid_at"));
}

#[test]
fn scope_mismatch_gives_the_condition_no_force() {
    let schema = with(vec![paid_has_paid_at()]);
    // unscoped COALESCE: paid_at can be NULL for an open order
    not_proven(
        &schema,
        "SELECT COALESCE(paid_at, 0) AS v FROM orders",
        "SELECT paid_at AS v FROM orders",
    );
    // another status is outside the scope
    not_proven(
        &schema,
        "SELECT COALESCE(paid_at, 0) AS v FROM orders WHERE status = 'open'",
        "SELECT paid_at AS v FROM orders WHERE status = 'open'",
    );
    // a scope that only overlaps (OR) is not covered either
    not_proven(
        &schema,
        "SELECT COALESCE(paid_at, 0) AS v FROM orders WHERE status = 'paid' OR amount > 5",
        "SELECT paid_at AS v FROM orders WHERE status = 'paid' OR amount > 5",
    );
    // a condition on another table says nothing about this one
    let mut c = customers();
    c.row_conditions = vec![RowCondition::new("c", None, "name IS NOT NULL").unwrap()];
    let other = ProverSchema::new()
        .with_table("orders", orders())
        .with_table("customers", c);
    not_proven(
        &other,
        "SELECT COALESCE(paid_at, 0) AS v FROM orders WHERE status = 'paid'",
        "SELECT paid_at AS v FROM orders WHERE status = 'paid'",
    );
}

#[test]
fn removing_an_arm_must_not_change_the_result_type() {
    let schema = with(vec![status_enum()]);
    // CASE of 2.5 and 1 is FLOAT64; 1 alone is INT64
    not_proven(
        &schema,
        "SELECT CASE WHEN status = 'refunded' THEN 2.5 ELSE 1 END AS v FROM orders",
        "SELECT 1 AS v FROM orders",
    );
    // the same arms with matching kinds are fine
    proven(
        &schema,
        "SELECT CASE WHEN status = 'refunded' THEN 2.5 ELSE 1.5 END AS v FROM orders",
        "SELECT 1.5 AS v FROM orders",
    );
}

#[test]
fn expressions_that_can_raise_are_never_compared_as_values() {
    let schema = with(vec![status_enum()]);
    // the dead arm would raise only if reached, but arithmetic is outside the fragment
    not_proven(
        &schema,
        "SELECT CASE WHEN status = 'refunded' THEN amount + 1 ELSE amount END AS v FROM orders",
        "SELECT amount AS v FROM orders",
    );
    not_proven(
        &schema,
        "SELECT CASE WHEN status = 'refunded' THEN CAST(status AS INT64) ELSE amount END AS v FROM orders",
        "SELECT amount AS v FROM orders",
    );
}

#[test]
fn volatile_expressions_are_never_proven() {
    let schema = with(vec![status_enum()]);
    not_proven(
        &schema,
        "SELECT CASE WHEN status = 'refunded' THEN RAND() ELSE RAND() END AS v FROM orders",
        "SELECT RAND() AS v FROM orders",
    );
    not_proven(
        &schema,
        "SELECT id FROM orders WHERE status = 'void' AND RAND() > 2",
        "SELECT id FROM orders WHERE FALSE",
    );
}

// --------------------------------------------------------------------- outer joins

#[test]
fn a_condition_on_a_null_extended_alias_is_guarded() {
    let mut c = customers();
    c.row_conditions =
        vec![
            RowCondition::new("gold_has_name", Some("tier = 'gold'"), "name IS NOT NULL").unwrap(),
        ];
    let schema = ProverSchema::new()
        .with_table("orders", orders())
        .with_table("customers", c);
    // a real row of customers with tier = 'gold' has a name
    proven(
        &schema,
        "SELECT o.id FROM orders o INNER JOIN customers c ON o.cust = c.id WHERE c.tier = 'gold' AND c.name IS NOT NULL",
        "SELECT o.id FROM orders o INNER JOIN customers c ON o.cust = c.id WHERE c.tier = 'gold'",
    );
    // through a LEFT JOIN the unmatched row is null-extended: c.tier = 'gold' is not TRUE there, so
    // the WHERE keeps only matched rows, and the guarded condition (c.id is NOT NULL) still applies
    proven(
        &schema,
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust = c.id WHERE c.tier = 'gold' AND c.name IS NOT NULL",
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust = c.id WHERE c.tier = 'gold'",
    );
    // the select list sees null-extended rows: in an unscoped value, c.name can be NULL
    not_proven(
        &schema,
        "SELECT o.id, COALESCE(c.name, 'x') AS n FROM orders o LEFT JOIN customers c ON o.cust = c.id",
        "SELECT o.id, c.name AS n FROM orders o LEFT JOIN customers c ON o.cust = c.id",
    );
}

#[test]
fn a_not_null_condition_is_not_a_fact_about_the_null_extension() {
    // the condition says every customer has a name; a LEFT JOIN row without a customer has none
    let mut c = customers();
    c.row_conditions = vec![RowCondition::new("named", None, "name IS NOT NULL").unwrap()];
    let schema = ProverSchema::new()
        .with_table("orders", orders())
        .with_table("customers", c);
    not_proven(
        &schema,
        "SELECT o.id, c.name IS NULL AS missing FROM orders o LEFT JOIN customers c ON o.cust = c.id",
        "SELECT o.id, FALSE AS missing FROM orders o LEFT JOIN customers c ON o.cust = c.id",
    );
    not_proven(
        &schema,
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust = c.id WHERE c.name IS NULL",
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust = c.id WHERE FALSE",
    );
}

#[test]
fn a_table_without_a_not_null_column_cannot_tell_real_rows_from_extended_ones() {
    let mut c = TableSchema::new(["id", "name"]);
    c.row_conditions = vec![RowCondition::new("named", None, "name IS NOT NULL").unwrap()];
    let schema = ProverSchema::new()
        .with_table("orders", orders())
        .with_table("customers", c);
    let r = prove(
        &schema,
        "SELECT o.id, CASE WHEN c.id IS NOT NULL THEN COALESCE(c.name, 'x') END AS n FROM orders o LEFT JOIN customers c ON o.cust = c.id",
        "SELECT o.id, CASE WHEN c.id IS NOT NULL THEN c.name END AS n FROM orders o LEFT JOIN customers c ON o.cust = c.id",
    );
    assert_ne!(r.status, SmtStatus::Proven);
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.contains("null-extended") && d.contains("named")),
        "{:?}",
        r.diagnostics
    );
}

// -------------------------------------------------------------------- SAFE_DIVIDE

#[test]
fn safe_divide_is_read_as_division_only_when_it_cannot_raise() {
    let positive = RowCondition::new("qty_positive", None, "qty > 0").unwrap();
    let schema = with(vec![positive]);
    let r = proven(
        &schema,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
    assert!(lists(&r, "qty_positive"));
    // a denominator that may be zero keeps SAFE_DIVIDE
    let nonneg = with(vec![
        RowCondition::new("qty_nonneg", None, "qty >= 0").unwrap()
    ]);
    not_proven(
        &nonneg,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
    // a denominator that is NULL-or-nonzero is fine: NULL divides to NULL both ways
    let lenient = with(vec![RowCondition::new("qty_not_zero", None, "qty <> 0")
        .unwrap()
        .unknown_permitted()]);
    proven(
        &lenient,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
    // a nonzero denominator alone does not justify removing SAFE_DIVIDE: a NUMERIC numerator can
    // overflow, and a FLOAT64 operand can too
    let mut o = orders().with_types([("amount", "NUMERIC")]);
    o.row_conditions = vec![RowCondition::new("qty_positive", None, "qty > 0").unwrap()];
    let numeric = ProverSchema::new().with_table("orders", o);
    not_proven(
        &numeric,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
    let mut o = orders().with_types([("qty", "FLOAT64")]);
    o.row_conditions = vec![RowCondition::new("qty_positive", None, "qty > 0").unwrap()];
    let float = ProverSchema::new().with_table("orders", o);
    not_proven(
        &float,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
    // an unguarded division is not rewritten into SAFE_DIVIDE either way round
    not_proven(
        &with(vec![]),
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
    // a user-written `/` over a possibly-zero denominator can raise: never read as a value
    not_proven(
        &nonneg,
        "SELECT CASE WHEN status = 'x' THEN amount / qty ELSE amount END AS v FROM orders",
        "SELECT amount AS v FROM orders WHERE status <> 'x' OR status IS NULL",
    );
}

#[test]
fn a_scoped_denominator_condition_needs_the_scope_to_cover_the_rows() {
    let scoped =
        RowCondition::new("paid_qty_positive", Some("status = 'paid'"), "qty > 0").unwrap();
    let schema = with(vec![scoped]);
    proven(
        &schema,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders WHERE status = 'paid'",
        "SELECT amount / qty AS v FROM orders WHERE status = 'paid'",
    );
    not_proven(
        &schema,
        "SELECT SAFE_DIVIDE(amount, qty) AS v FROM orders",
        "SELECT amount / qty AS v FROM orders",
    );
}

// ------------------------------------------------------------------ unsupported conditions

#[test]
fn conditions_outside_the_fragment_are_left_out_and_reported() {
    let mut o = orders();
    o.row_conditions = vec![RowCondition {
        label: "bad".into(),
        scope: None,
        predicate: "amount IN (SELECT 1)".into(),
        unknown_permitted: false,
    }];
    let schema = ProverSchema::new().with_table("orders", o);
    let r = prove(
        &schema,
        "SELECT id FROM orders WHERE amount > 5 AND amount IN (SELECT 1)",
        "SELECT id FROM orders WHERE amount IN (SELECT 1)",
    );
    assert_ne!(r.status, SmtStatus::Proven);
    assert!(r.diagnostics.iter().any(|d| d.contains("was not applied")));
}
