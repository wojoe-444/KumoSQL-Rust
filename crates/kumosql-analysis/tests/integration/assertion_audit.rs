//! Computed row conditions, a reason for every unmined assertion, documented keys and the
//! round trip of expected checks against declared assertions (#584, on top of #59).

use std::collections::BTreeMap;

use kumosql_analysis::assertion_audit::{
    audit, parse_documented_keys, AuditInput, DiffStatus, Expected, ExpectedFrom, KeyStatus,
};
use kumosql_analysis::assertion_facts::*;
use kumosql_facts::{
    add, col, lit, row, sub, EvalError, Fact, Instance, Matching, Predicate, Term, Value,
};
use kumosql_pipeline::load_from_files;

fn resolve(t: &str) -> Option<String> {
    Some(t.to_lowercase())
}

fn condition(text: &str) -> Result<Fact, UnminedCode> {
    // The inline claim and the standalone check Dataform generates for it must read alike.
    let inline = format!(
        "config {{ type: \"table\", assertions: {{ rowConditions: [\"{}\"] }} }}\nSELECT 1 AS a",
        text.replace('"', "\\\"")
    );
    let p = load(&[("definitions/t.sqlx", &inline)]);
    let (report, entries) = mine_pipeline_entries(&p);
    assert_eq!(entries.len(), 1, "{text}");
    let violation = format!("SELECT 'c' AS failing_row_condition, * FROM t WHERE NOT ({text})");
    let standalone = mine_violation_sql(&violation, &resolve);
    match report.mined.as_slice() {
        [m] => {
            assert_eq!(entries[0].status, EntryStatus::Mined);
            let Fact::RowPredicate(inline_fact) = &m.fact else {
                panic!("a row predicate");
            };
            assert_eq!(
                inline_fact.unknown,
                kumosql_facts::UnknownHandling::Permitted
            );
            let [r] = standalone.recognized.as_slice() else {
                panic!("the generated check must be read too: {text}");
            };
            let Fact::RowPredicate(sa) = &r.fact else {
                panic!("a row predicate");
            };
            assert_eq!(sa.predicate, inline_fact.predicate, "{text}");
            assert_eq!(sa.unknown, inline_fact.unknown);
            Ok(m.fact.clone())
        }
        [] => {
            assert!(standalone.recognized.is_empty(), "{text}");
            assert_eq!(entries[0].status, EntryStatus::Unmined);
            Err(report.unmined[0].code)
        }
        _ => panic!("one claim, one fact"),
    }
}

fn predicate_of(text: &str) -> Predicate {
    match condition(text).unwrap_or_else(|c| panic!("{text}: declined as {c:?}")) {
        Fact::RowPredicate(f) => f.predicate,
        other => panic!("{other}"),
    }
}

/// The fact predicate of a condition equals `expected` (facts are stored normalized).
macro_rules! assert_pred {
    ($text:expr, $expected:expr $(,)?) => {
        assert_eq!(predicate_of($text), ($expected).normalized())
    };
}

fn holds(text: &str, rows: &[&[(&str, Value)]]) -> Result<bool, EvalError> {
    let fact = condition(text).unwrap();
    let inst = Instance::new().with_rows(
        "shop.core.t",
        rows.iter().map(|r| row(r.iter().cloned())).collect(),
    );
    fact.holds_in(&inst)
}

fn n(v: i64) -> Value {
    Value::Int(v)
}

#[test]
fn comparisons_between_columns_and_literals() {
    assert_pred!("a <= b", Predicate::le(col("a"), col("b")));
    assert_pred!("a >= 0", Predicate::ge(col("a"), lit(0)));
    assert_pred!("a <> b", Predicate::ne(col("a"), col("b")));
    // only FALSE violates: a NULL side never does
    let a_le_b: [&[(&str, Value)]; 3] = [
        &[("a", n(1)), ("b", n(2))],
        &[("a", Value::Null), ("b", n(2))],
        &[("a", n(5)), ("b", Value::Null)],
    ];
    assert_eq!(holds("a <= b", &a_le_b), Ok(true));
    assert_eq!(holds("a <= b", &[&[("a", n(3)), ("b", n(2))]]), Ok(false));
}

#[test]
fn in_lists_keep_their_null_behaviour() {
    assert_pred!(
        "status IN ('open', 'closed')",
        Predicate::in_list(col("status"), ["open", "closed"])
    );
    assert_pred!(
        "code NOT IN (1, 2)",
        Predicate::in_list(col("code"), [1, 2]).negate()
    );
    let s = |v: &str| Value::Str(v.to_string());
    assert_eq!(
        holds("status IN ('open', 'closed')", &[&[("status", s("open"))]]),
        Ok(true)
    );
    assert_eq!(
        holds("status IN ('open', 'closed')", &[&[("status", s("held"))]]),
        Ok(false)
    );
    // NULL is UNKNOWN, which does not violate
    assert_eq!(
        holds(
            "status IN ('open', 'closed')",
            &[&[("status", Value::Null)]]
        ),
        Ok(true)
    );
    // `NOT IN` with a NULL in the list: FALSE for a listed value, UNKNOWN for any other
    assert_eq!(
        holds("code NOT IN (1, NULL)", &[&[("code", n(1))]]),
        Ok(false)
    );
    assert_eq!(
        holds("code NOT IN (1, NULL)", &[&[("code", n(7))]]),
        Ok(true)
    );
}

#[test]
fn is_null_or_patterns() {
    assert_pred!(
        "refund_reason IS NULL OR refund_amount > 0",
        Predicate::any([
            Predicate::is_null(col("refund_reason")),
            Predicate::gt(col("refund_amount"), lit(0)),
        ])
    );
    assert_pred!(
        "a IS NOT NULL OR b IS NULL",
        Predicate::any([
            Predicate::is_not_null(col("a")),
            Predicate::is_null(col("b")),
        ])
    );
    let t = "refund_reason IS NULL OR refund_amount > 0";
    let reason = Value::Str("late".into());
    assert_eq!(
        holds(
            t,
            &[&[("refund_reason", Value::Null), ("refund_amount", n(0))]]
        ),
        Ok(true)
    );
    assert_eq!(
        holds(
            t,
            &[&[("refund_reason", reason.clone()), ("refund_amount", n(5))]]
        ),
        Ok(true)
    );
    assert_eq!(
        holds(
            t,
            &[&[("refund_reason", reason.clone()), ("refund_amount", n(0))]]
        ),
        Ok(false)
    );
    // the second operand is UNKNOWN, the first FALSE: UNKNOWN, so no violation
    assert_eq!(
        holds(
            t,
            &[&[("refund_reason", reason), ("refund_amount", Value::Null)]]
        ),
        Ok(true)
    );
}

#[test]
fn simple_arithmetic() {
    assert_pred!(
        "a + b = c",
        Predicate::eq(add(col("a"), col("b")), col("c"))
    );
    assert_pred!("a - b >= 0", Predicate::ge(sub(col("a"), col("b")), lit(0)));
    assert_pred!(
        "total = (net + tax) - discount",
        Predicate::eq(
            col("total"),
            sub(add(col("net"), col("tax")), col("discount"))
        )
    );
    assert_pred!(
        "a + 1 > b",
        Predicate::gt(
            Term::arith(kumosql_facts::ArithOp::Add, col("a"), lit(1)),
            col("b")
        )
    );
    let row3 = |a, b, c| [("a", a), ("b", b), ("c", c)];
    let ok = row3(n(1), n(2), n(3));
    let bad = row3(n(1), n(2), n(4));
    assert_eq!(holds("a + b = c", &[&ok]), Ok(true));
    assert_eq!(holds("a + b = c", &[&bad]), Ok(false));
    // a NULL operand makes the sum NULL, the comparison UNKNOWN: not a violation
    assert_eq!(
        holds("a + b = c", &[&row3(Value::Null, n(2), n(9))]),
        Ok(true)
    );
    assert_eq!(
        holds("a + b = c", &[&row3(n(1), n(2), Value::Null)]),
        Ok(true)
    );
    assert_eq!(
        holds("a - b >= 0", &[&[("a", n(1)), ("b", n(2))]]),
        Ok(false)
    );
    // BigQuery fails the query on overflow instead of listing the row
    assert_eq!(
        holds("a + b = c", &[&row3(n(i64::MAX), n(1), n(0))]),
        Err(EvalError::Overflow)
    );
}

#[test]
fn near_misses_are_declined_never_approximated() {
    let declined = [
        ("a * b = c", "multiplication"),
        ("a / b > 1", "division"),
        ("ABS(a) >= 0", "a function"),
        ("LOWER(status) = status", "a function"),
        ("CASE WHEN a > 0 THEN b ELSE c END > 1", "CASE"),
        ("CAST(a AS STRING) = b", "a cast"),
        ("name LIKE 'a%'", "LIKE"),
        ("a + 1.5 > b", "a float literal"),
        ("a + 'x' = b", "arithmetic on a string literal"),
        ("a + NULL = b", "arithmetic on NULL"),
        ("a + TRUE = b", "arithmetic on a boolean"),
        ("a + b", "a sum is not a condition"),
        ("a IN (b, 1)", "an IN list of columns"),
        ("a IN (SELECT x FROM u)", "a subquery"),
        ("a BETWEEN b AND c + d * 2", "nested multiplication"),
        ("DATE_ADD(d, INTERVAL 1 DAY) > e", "a date function"),
    ];
    for (text, why) in declined {
        assert_eq!(
            condition(text),
            Err(UnminedCode::UnsupportedPredicate),
            "{why}: {text}"
        );
    }
}

#[test]
fn a_bad_condition_is_unparsable_and_a_reason_code_says_so() {
    assert_eq!(condition("a >="), Err(UnminedCode::UnparsableSql));
}

// ------------------------------------------------------------------ reason codes

fn load(pairs: &[(&str, &str)]) -> kumosql_pipeline::Pipeline {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: shop\ndefaultDataset: core\n".into(),
    );
    for (k, v) in pairs {
        files.insert(k.to_string(), v.to_string());
    }
    load_from_files(&files, None).unwrap()
}

#[test]
fn every_declared_assertion_is_mined_or_has_a_reason() {
    let files = [
        (
            "definitions/orders.sqlx",
            "config { type: \"table\", assertions: { nonNull: [\"order_id\", vars.second], uniqueKey: [\"order_id\"], rowConditions: [\"total >= 0\", \"LOWER(status) = status\", \"a >=\"] } }\nSELECT 1 AS order_id",
        ),
        (
            "definitions/inc.sqlx",
            "config { type: \"incremental\", uniqueKey: [\"id\"] }\nSELECT 1 AS id",
        ),
        (
            "definitions/blocky.sqlx",
            "config { type: \"table\", assertions: base }\nSELECT 1 AS id",
        ),
        (
            "definitions/off.sqlx",
            "config { type: \"table\", disabled: true, assertions: { nonNull: [\"x\"] } }\nSELECT 1 AS x",
        ),
        (
            "definitions/maybe.sqlx",
            "config { type: \"table\", disabled: vars.off, assertions: { nonNull: [\"y\"] } }\nSELECT 1 AS y",
        ),
        (
            "definitions/assert_ok.sqlx",
            "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} GROUP BY id HAVING COUNT(*) > 1",
        ),
        (
            "definitions/assert_limit.sqlx",
            "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL LIMIT 5",
        ),
        (
            "definitions/assert_join.sqlx",
            "config { type: \"assertion\" }\nSELECT a.id FROM ${ref(\"orders\")} a, ${ref(\"inc\")} b WHERE id IS NULL",
        ),
        (
            "definitions/assert_fn.sqlx",
            "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"orders\")} WHERE LOWER(status) = 'x'",
        ),
        (
            "definitions/assert_var.sqlx",
            "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"orders\")} WHERE ${vars.c} IS NULL",
        ),
        (
            "definitions/assert_part.sqlx",
            "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL UNION ALL SELECT id FROM ${ref(\"orders\")} WHERE id IS NULL LIMIT 1",
        ),
        (
            "definitions/assert_off.sqlx",
            "config { type: \"assertion\", disabled: true }\nSELECT id FROM ${ref(\"orders\")} WHERE id IS NULL",
        ),
    ];
    let p = load(&files);
    let (report, entries) = mine_pipeline_entries(&p);
    // The same report as `mine_pipeline`.
    assert_eq!(report, mine_pipeline(&p));
    for e in &entries {
        match e.status {
            EntryStatus::Mined => assert!(!e.facts.is_empty(), "{e:?}"),
            EntryStatus::PartlyMined | EntryStatus::Unmined => {
                assert!(
                    e.reasons.iter().any(|r| !matches!(
                        r.code,
                        ReasonCode::Disabled | ReasonCode::DisabledComputed
                    )),
                    "an unmined assertion without a reason: {e:?}"
                );
            }
        }
    }
    let of = |model: &str, kind: EntryKind| -> Vec<&AssertionEntry> {
        entries
            .iter()
            .filter(|e| e.model == format!("shop.core.{model}") && e.kind == kind)
            .collect()
    };
    let codes =
        |e: &AssertionEntry| -> Vec<ReasonCode> { e.reasons.iter().map(|r| r.code).collect() };

    let conditions = of("orders", EntryKind::RowCondition);
    assert_eq!(conditions.len(), 3);
    assert_eq!(conditions[0].status, EntryStatus::Mined);
    assert_eq!(codes(conditions[1]), vec![ReasonCode::ComputedRowCondition]);
    assert_eq!(codes(conditions[2]), vec![ReasonCode::UnparsableSql]);
    let non_null = of("orders", EntryKind::NonNull);
    assert_eq!(non_null.len(), 2);
    assert_eq!(non_null[0].status, EntryStatus::Mined);
    assert_eq!(codes(non_null[1]), vec![ReasonCode::UnresolvedExpression]);
    assert_eq!(
        codes(of("inc", EntryKind::MergeKey)[0]),
        vec![ReasonCode::NotChecked]
    );
    assert_eq!(
        codes(of("blocky", EntryKind::ConfigBlock)[0]),
        vec![ReasonCode::UnreadableConfig]
    );
    // disabled: mined, and says it checks nothing
    let off = of("off", EntryKind::NonNull);
    assert_eq!(off[0].status, EntryStatus::Mined);
    assert_eq!(codes(off[0]), vec![ReasonCode::Disabled]);
    assert!(off[0].not_running());
    let maybe = of("maybe", EntryKind::NonNull);
    assert_eq!(codes(maybe[0]), vec![ReasonCode::DisabledComputed]);

    let sql = |name: &str| of(name, EntryKind::AssertionSql)[0];
    assert_eq!(sql("assert_ok").status, EntryStatus::Mined);
    assert!(sql("assert_ok").reasons.is_empty());
    assert_eq!(
        codes(sql("assert_limit")),
        vec![ReasonCode::UnsupportedShape]
    );
    assert_eq!(sql("assert_limit").status, EntryStatus::Unmined);
    assert_eq!(
        codes(sql("assert_fn")),
        vec![ReasonCode::ComputedRowCondition]
    );
    assert_eq!(
        codes(sql("assert_var")),
        vec![ReasonCode::UnresolvedExpression]
    );
    assert_eq!(codes(sql("assert_off")), vec![ReasonCode::Disabled]);
    assert_eq!(sql("assert_off").status, EntryStatus::Mined);
    let join = sql("assert_join");
    assert_eq!(join.status, EntryStatus::Unmined);
    assert!(join.reasons.iter().any(|r| matches!(
        r.code,
        ReasonCode::UnsupportedShape | ReasonCode::AmbiguousScope
    )));
    // a column without a table qualifier where several tables are in scope
    let ambiguous = load(&[
        (
            "definitions/o.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/c.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/assert_amb.sqlx",
            "config { type: \"assertion\" }\nSELECT o.id FROM ${ref(\"o\")} o LEFT JOIN ${ref(\"c\")} c ON id = c.id WHERE c.id IS NULL",
        ),
    ]);
    let (_, amb) = mine_pipeline_entries(&ambiguous);
    assert_eq!(amb.len(), 1);
    assert_eq!(amb[0].reasons[0].code, ReasonCode::AmbiguousScope);
}

// ------------------------------------------------------------ documented keys and round trip

const ORDERS: &str = "config { type: \"table\", assertions: { uniqueKey: [\"order_id\"], nonNull: [\"order_id\"] } }\nSELECT 1 AS order_id, 1 AS customer_id";
const ITEMS: &str = "config { type: \"table\", assertions: { uniqueKey: [\"order_id\", \"line_no\"], nonNull: [\"order_id\"] } }\nSELECT 1 AS order_id, 1 AS line_no";
const CUSTOMERS: &str = "config { type: \"table\", assertions: { nonNull: [\"customer_id\"] } }\nSELECT 1 AS customer_id";
const STORES: &str = "config { type: \"table\", disabled: true, assertions: { uniqueKey: [\"store_id\"], nonNull: [\"store_id\"] } }\nSELECT 1 AS store_id";

fn audit_of(docs: &str, files: &[(&str, &str)]) -> kumosql_analysis::assertion_audit::AuditReport {
    audit_with(docs, files, &[])
}

fn audit_with(
    docs: &str,
    files: &[(&str, &str)],
    contracts: &[Expected],
) -> kumosql_analysis::assertion_audit::AuditReport {
    let p = load(files);
    let (report, entries) = mine_pipeline_entries(&p);
    let documented = parse_documented_keys("docs/keys.md", docs).unwrap();
    audit(&AuditInput {
        pipeline: &p,
        mined: &report,
        entries: &entries,
        documented: &documented,
        contracts,
        contracts_not_compared: 0,
    })
}

#[test]
fn each_documented_key_has_a_status() {
    let docs = "---\nkeys:\n  core.orders: [order_id]\n  core.order_items: [[order_id, line_no]]\n  core.customers: [customer_id]\n  core.stores: [store_id]\n  core.ghosts: [id]\n  core.no_key: [id]\n---\n";
    let report = audit_of(
        docs,
        &[
            ("definitions/orders.sqlx", ORDERS),
            ("definitions/order_items.sqlx", ITEMS),
            ("definitions/customers.sqlx", CUSTOMERS),
            ("definitions/stores.sqlx", STORES),
            (
                "definitions/no_key.sqlx",
                "config { type: \"table\", assertions: { nonNull: [\"id\"] } }\nSELECT 1 AS id",
            ),
        ],
    );
    let status = |table: &str| {
        report
            .documented_keys
            .iter()
            .find(|k| k.table == table)
            .unwrap_or_else(|| panic!("{table}"))
    };
    assert_eq!(status("core.orders").status, KeyStatus::Declared);
    assert_eq!(
        status("core.orders").model.as_deref(),
        Some("shop.core.orders")
    );
    // line_no has no nonNull
    let items = status("core.order_items");
    assert_eq!(items.status, KeyStatus::MissingNonNull);
    assert!(items.detail.as_deref().unwrap().contains("line_no"));
    // nonNull but no uniqueKey
    assert_eq!(status("core.customers").status, KeyStatus::MissingUnique);
    assert_eq!(status("core.no_key").status, KeyStatus::MissingUnique);
    // disabled: declared in the model, but it checks nothing
    let stores = status("core.stores");
    assert_eq!(stores.status, KeyStatus::MissingUnique);
    assert!(stores.detail.as_deref().unwrap().contains("disabled"));
    assert_eq!(status("core.ghosts").status, KeyStatus::ModelNotFound);
    assert_eq!(report.documented_keys.len(), 6);
}

#[test]
fn a_key_on_other_columns_or_a_scoped_assertion_does_not_count() {
    let scoped = "config { type: \"assertion\" }\nSELECT order_id FROM ${ref(\"orders\")} WHERE status = 'paid' GROUP BY order_id HAVING COUNT(*) > 1";
    let nn = "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"orders\")} WHERE order_id IS NULL AND status = 'paid'";
    let md = "---\nkeys:\n  core.orders: [order_id]\n---\n";
    let report = audit_of(
        md,
        &[
            (
                "definitions/orders.sqlx",
                "config { type: \"table\", assertions: { uniqueKey: [\"order_id\", \"line_no\"] } }\nSELECT 1 AS order_id",
            ),
            ("definitions/assert_u.sqlx", scoped),
            ("definitions/assert_n.sqlx", nn),
        ],
    );
    assert_eq!(report.documented_keys[0].status, KeyStatus::MissingUnique);
}

#[test]
fn round_trip_matched_missing_extra_and_weaker() {
    let docs = "---\nkeys:\n  core.orders: [order_id]\n  core.customers: [customer_id]\n  core.order_items: [order_id]\n---\n";
    let report = audit_of(
        docs,
        &[
            ("definitions/orders.sqlx", ORDERS),
            // unique on a superset of the documented key, and a nonNull
            (
                "definitions/order_items.sqlx",
                "config { type: \"table\", assertions: { uniqueKey: [\"order_id\", \"line_no\"], nonNull: [\"order_id\"], rowConditions: [\"qty >= 0\"] } }\nSELECT 1 AS order_id",
            ),
            // a nonNull and nothing else
            ("definitions/customers.sqlx", CUSTOMERS),
        ],
    );
    let items: Vec<(&str, DiffStatus, &str)> = report
        .round_trip
        .items
        .iter()
        .map(|i| (i.relation.as_str(), i.status, i.kind.as_str()))
        .collect();
    assert!(items.contains(&("shop.core.orders", DiffStatus::Matched, "unique")));
    assert!(items.contains(&("shop.core.orders", DiffStatus::Matched, "not_null")));
    assert!(items.contains(&("shop.core.customers", DiffStatus::Missing, "unique")));
    assert!(items.contains(&("shop.core.customers", DiffStatus::Matched, "not_null")));
    // the declared key has more columns: implied by the documented one, does not imply it
    assert!(items.contains(&("shop.core.order_items", DiffStatus::Weaker, "unique")));
    assert!(items.contains(&("shop.core.order_items", DiffStatus::Matched, "not_null")));
    // a row condition nothing documents, on a table that has documented keys
    assert!(items.contains(&("shop.core.order_items", DiffStatus::Extra, "row_predicate")));
    let c = &report.round_trip.counts;
    assert_eq!((c.matched, c.missing, c.extra, c.weaker), (4, 1, 1, 1));
    assert_eq!(
        c.matched + c.missing + c.extra + c.weaker,
        report.round_trip.items.len()
    );
}

#[test]
fn a_disabled_assertion_does_not_satisfy_an_expectation_and_says_so() {
    let report = audit_of(
        "---\nkeys:\n  core.stores: [store_id]\n---\n",
        &[("definitions/stores.sqlx", STORES)],
    );
    assert_eq!(report.round_trip.counts.matched, 0);
    assert_eq!(report.round_trip.counts.missing, 2);
    assert!(report
        .round_trip
        .items
        .iter()
        .all(|i| i.note.as_deref().is_some_and(|n| n.contains("disabled"))));
}

#[test]
fn weaker_only_when_provably_weaker() {
    let expect_unique = |cols: &[&str], m: Matching| Expected {
        fact: Fact::unique("shop.core.orders")
            .columns(cols.iter().copied())
            .matching(m)
            .build()
            .unwrap(),
        from: ExpectedFrom::Contract {
            label: Some("c".into()),
        },
    };
    let declared_statuses = |expected: &[Expected], declared_sqlx: &str| {
        let report = audit_with("", &[("definitions/orders.sqlx", declared_sqlx)], expected);
        report
            .round_trip
            .items
            .iter()
            .map(|i| i.status)
            .collect::<Vec<_>>()
    };
    // the same key, fewer columns declared than expected: stronger-than-expected is not weaker
    let two = "config { type: \"table\", assertions: { uniqueKey: [\"order_id\"] } }\nSELECT 1 AS order_id";
    assert_eq!(
        declared_statuses(
            &[expect_unique(&["order_id", "line_no"], Matching::NullSafe)],
            two
        ),
        vec![DiffStatus::Missing, DiffStatus::Extra]
    );
    // a different key altogether
    assert_eq!(
        declared_statuses(&[expect_unique(&["customer_id"], Matching::NullSafe)], two),
        vec![DiffStatus::Missing, DiffStatus::Extra]
    );
    // a superset of the expected columns is weaker
    let wide = "config { type: \"table\", assertions: { uniqueKey: [\"order_id\", \"line_no\"] } }\nSELECT 1 AS order_id";
    assert_eq!(
        declared_statuses(&[expect_unique(&["order_id"], Matching::NullSafe)], wide),
        vec![DiffStatus::Weaker]
    );
    // a null-safe key expected, the same columns declared: matched
    assert_eq!(
        declared_statuses(&[expect_unique(&["order_id"], Matching::NullSafe)], two),
        vec![DiffStatus::Matched]
    );
}

#[test]
fn contracts_with_row_predicates_are_compared() {
    let p = Predicate::ge(col("total"), lit(0));
    let violates = Expected {
        fact: Fact::row_predicate("shop.core.orders", p.clone())
            .build()
            .unwrap(),
        from: ExpectedFrom::Contract { label: None },
    };
    let permitted = Expected {
        fact: Fact::row_predicate("shop.core.orders", p)
            .unknown_permitted()
            .build()
            .unwrap(),
        from: ExpectedFrom::Contract { label: None },
    };
    let file = "config { type: \"table\", assertions: { rowConditions: [\"total >= 0\"] } }\nSELECT 1 AS total";
    // Dataform lets UNKNOWN through, so it is weaker than a contract that does not
    let weaker = audit_with("", &[("definitions/orders.sqlx", file)], &[violates]);
    assert_eq!(weaker.round_trip.counts.weaker, 1);
    // ... and matches one that does
    let matched = audit_with(
        "",
        &[("definitions/orders.sqlx", file)],
        std::slice::from_ref(&permitted),
    );
    assert_eq!(matched.round_trip.counts.matched, 1);
    // the opposite direction is never weaker: a permitted expectation vs a missing assertion
    let none = audit_with(
        "",
        &[(
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS total",
        )],
        &[permitted],
    );
    assert_eq!(none.round_trip.counts.missing, 1);
}

#[test]
fn the_report_is_deterministic() {
    let docs = "---\nkeys:\n  core.orders: [order_id]\n  core.customers: [customer_id]\n---\n";
    let files = [
        ("definitions/orders.sqlx", ORDERS),
        ("definitions/customers.sqlx", CUSTOMERS),
    ];
    let a = audit_of(docs, &files);
    let b = audit_of(docs, &files);
    assert_eq!(
        serde_json::to_string(&a).unwrap(),
        serde_json::to_string(&b).unwrap()
    );
}
