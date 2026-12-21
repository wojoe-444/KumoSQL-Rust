use super::common;

use std::collections::BTreeMap;

use common::*;
use kumosql_analysis::table_profile::*;
use kumosql_pipeline::{ModelKind, Pipeline};

fn profiles_with(
    models: &[(&str, &str)],
    kinds: &[(&str, ModelKind)],
) -> BTreeMap<String, TableProfile> {
    let p = build_with(models, kinds, orders_schema());
    short(profile_pipeline(&p, &DeclaredGrains::new()))
}

fn profiles(models: &[(&str, &str)]) -> BTreeMap<String, TableProfile> {
    profiles_with(models, &[])
}

fn meaning(p: &TableProfile, column: &str) -> Option<String> {
    p.attribute(column).and_then(|a| a.meaning.clone())
}

#[test]
fn group_by_grain_and_aggregate_meaning() {
    let p = &profiles(&[(
        "totals",
        "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders GROUP BY customer_id",
    )])["totals"];
    assert_eq!(p.grain.status, GrainStatus::Derived);
    assert_eq!(p.grain.keys, vec!["customer_id"]);
    assert_eq!(
        meaning(p, "total").unwrap(),
        "agg:SUM(col:proj.raw.orders.amount)"
    );
    assert_eq!(
        meaning(p, "customer_id").unwrap(),
        "col:proj.raw.orders.customer_id"
    );
    assert!(p.complete);
}

#[test]
fn aggregate_meaning_ignores_names_case_and_alias() {
    let p = profiles(&[
        (
            "a",
            "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "b",
            "select CUSTOMER_ID as cid, sum(Amount) as revenue from `proj.raw.orders` group by 1",
        ),
    ]);
    assert_eq!(meaning(&p["a"], "total"), meaning(&p["b"], "revenue"));
    assert_eq!(p["b"].grain.keys, vec!["cid"]);
    let other = &profiles(&[(
        "c",
        "SELECT customer_id, AVG(amount) AS total FROM proj.raw.orders GROUP BY customer_id",
    )])["c"];
    assert_ne!(meaning(other, "total"), meaning(&p["a"], "total"));
}

#[test]
fn distinct_grain() {
    let p = &profiles(&[(
        "d",
        "SELECT DISTINCT customer_id, status FROM proj.raw.orders",
    )])["d"];
    assert_eq!(p.grain.status, GrainStatus::Derived);
    assert_eq!(p.grain.keys, vec!["customer_id", "status"]);
}

#[test]
fn row_number_dedupe_grain_qualify_and_wrapper() {
    let q = profiles(&[
        (
            "latest",
            "SELECT id, customer_id, amount FROM proj.raw.orders QUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY amount DESC) = 1",
        ),
        (
            "wrapped",
            "WITH ranked AS (SELECT id, amount, ROW_NUMBER() OVER (PARTITION BY id ORDER BY amount) AS rn FROM proj.raw.orders) SELECT id, amount FROM ranked WHERE rn = 1",
        ),
    ]);
    assert_eq!(q["latest"].grain.keys, vec!["id"]);
    assert_eq!(q["latest"].grain.status, GrainStatus::Derived);
    assert_eq!(q["wrapped"].grain.keys, vec!["id"]);
    assert_eq!(q["wrapped"].grain.status, GrainStatus::Derived);
}

#[test]
fn rename_case_passthrough_through_cte_and_view_chain_same_meaning() {
    let p = profiles_with(
        &[
            ("stg", "SELECT id, amount AS Order_Amount FROM proj.raw.orders"),
            ("step", "WITH x AS (SELECT ORDER_AMOUNT AS value FROM proj.core.stg) SELECT value AS v FROM x"),
            ("final", "SELECT v AS the_amount FROM proj.core.step"),
        ],
        &[("stg", ModelKind::View), ("step", ModelKind::View)],
    );
    let expected = "col:proj.raw.orders.amount";
    assert_eq!(meaning(&p["stg"], "Order_Amount").unwrap(), expected);
    assert_eq!(meaning(&p["step"], "v").unwrap(), expected);
    assert_eq!(meaning(&p["final"], "the_amount").unwrap(), expected);
    assert_eq!(
        p["final"].attribute("the_amount").unwrap().sources,
        vec!["proj.raw.orders.amount"]
    );
}

#[test]
fn aggregate_through_view_keeps_meaning() {
    let p = profiles_with(
        &[
            ("totals", "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders GROUP BY customer_id"),
            ("v", "SELECT customer_id AS c, total AS t FROM proj.core.totals"),
        ],
        &[("v", ModelKind::View)],
    );
    assert_eq!(
        meaning(&p["v"], "t").unwrap(),
        "agg:SUM(col:proj.raw.orders.amount)"
    );
    assert_eq!(
        p["v"].attribute("t").unwrap().transform.as_deref(),
        Some("rename")
    );
}

#[test]
fn other_expression_is_equality_only() {
    let p = &profiles(&[(
        "e",
        "SELECT id, amount * 2 AS double_amount FROM proj.raw.orders",
    )])["e"];
    let attr = p.attribute("double_amount").unwrap();
    assert!(attr.is_known());
    assert!(attr.meaning.as_ref().unwrap().starts_with("expr:"));
    assert!(attr.equality_only);
    let swapped = profiles(&[("e", "SELECT id, 2 * amount AS d FROM proj.raw.orders")]);
    assert_ne!(swapped["e"].attribute("d").unwrap().meaning, attr.meaning);
}

#[test]
fn non_deterministic_expression_is_unknown() {
    let p = &profiles(&[("n", "SELECT id, RAND() AS r FROM proj.raw.orders")])["n"];
    let r = p.attribute("r").unwrap();
    assert_eq!(r.status, "unknown");
    assert_eq!(r.reason.as_deref(), Some("non_deterministic"));
    assert!(!p.complete);
}

#[test]
fn join_that_fans_out_has_unknown_grain() {
    let p = &profiles(&[(
        "j",
        "SELECT o.id, o.amount, i.sku FROM (SELECT DISTINCT id, amount FROM proj.raw.orders) o JOIN proj.raw.order_items i ON i.order_id = o.id",
    )])["j"];
    assert_eq!(p.grain.status, GrainStatus::Unknown);
    assert!(p.grain.reason.as_ref().unwrap().contains("fan_out_join"));
    assert!(!p.complete);
}

#[test]
fn many_to_one_join_keeps_grain() {
    let p = profiles(&[
        ("regions", "SELECT region_id, COUNT(*) AS n FROM proj.raw.orders GROUP BY region_id"),
        (
            "j",
            "SELECT o.id AS order_id, o.amount, r.n FROM (SELECT id, MAX(amount) AS amount, MAX(region_id) AS region_id FROM proj.raw.orders GROUP BY id) o LEFT JOIN proj.core.regions r ON r.region_id = o.region_id",
        ),
    ]);
    assert_eq!(p["regions"].grain.keys, vec!["region_id"]);
    assert_eq!(
        p["j"].grain.status,
        GrainStatus::Derived,
        "{:?}",
        p["j"].grain
    );
    assert_eq!(p["j"].grain.keys, vec!["order_id"]);
}

#[test]
fn grain_carried_through_passthrough_select() {
    let p = profiles(&[
        (
            "base",
            "SELECT id, MAX(amount) AS amount FROM proj.raw.orders GROUP BY id",
        ),
        (
            "next",
            "SELECT id AS order_id, amount * 2 AS d FROM proj.core.base WHERE amount > 0",
        ),
    ]);
    assert_eq!(p["next"].grain.status, GrainStatus::Derived);
    assert_eq!(p["next"].grain.keys, vec!["order_id"]);
}

#[test]
fn join_on_partial_grain_fans_out() {
    let p = profiles(&[
        ("pairs", "SELECT customer_id, region_id, COUNT(*) AS n FROM proj.raw.orders GROUP BY customer_id, region_id"),
        ("base", "SELECT DISTINCT id, customer_id FROM proj.raw.orders"),
        ("j", "SELECT b.id, p.n FROM proj.core.base b JOIN proj.core.pairs p ON p.customer_id = b.customer_id"),
    ]);
    assert_eq!(p["j"].grain.status, GrainStatus::Unknown);
    assert!(p["j"]
        .grain
        .reason
        .as_ref()
        .unwrap()
        .contains("fan_out_join"));
}

#[test]
fn union_all_is_unknown_and_union_distinct_derived() {
    let p = profiles(&[
        ("u", "SELECT id, amount FROM proj.raw.orders UNION ALL SELECT id, amount FROM proj.raw.orders"),
        ("d", "SELECT id, amount FROM proj.raw.orders UNION DISTINCT SELECT id, amount FROM proj.raw.orders"),
    ]);
    assert_eq!(p["u"].grain.reason.as_deref(), Some("union_mixed_grain"));
    assert_eq!(p["d"].grain.status, GrainStatus::Derived);
    assert_eq!(p["d"].grain.keys, vec!["amount", "id"]);
    assert_eq!(
        meaning(&p["u"], "amount").unwrap(),
        "col:proj.raw.orders.amount"
    );
}

#[test]
fn union_of_different_columns_meaning() {
    let p = &profiles(&[(
        "u",
        "SELECT amount AS x FROM proj.raw.orders UNION ALL SELECT qty FROM proj.raw.order_items",
    )])["u"];
    assert_eq!(
        meaning(p, "x").unwrap(),
        "union(col:proj.raw.order_items.qty|col:proj.raw.orders.amount)"
    );
    assert!(p.attribute("x").unwrap().equality_only);
}

#[test]
fn unexpanded_star_is_unknown() {
    let pipeline = build_with(
        &[("s", "SELECT DISTINCT * FROM proj.raw.unknown_table")],
        &[],
        Default::default(),
    );
    let p = &short(profile_pipeline(&pipeline, &DeclaredGrains::new()))["s"];
    assert_eq!(p.grain.reason.as_deref(), Some("unexpanded_star"));
    let star = p.attribute("*").unwrap();
    assert_eq!(star.reason.as_deref(), Some("unexpanded_star"));
    assert!(!p.complete);
}

#[test]
fn star_with_known_schema_is_expanded() {
    let p = &profiles(&[("s", "SELECT * FROM proj.raw.order_items")])["s"];
    let names: Vec<&str> = p.attributes.iter().map(|a| a.column.as_str()).collect();
    assert_eq!(names.len(), 3);
    for n in ["order_id", "sku", "qty"] {
        assert!(names.contains(&n));
    }
    assert!(p.attributes.iter().all(|a| a.is_known()));
}

#[test]
fn unparsed_model_is_unknown_and_never_panics() {
    let p = profiles_with(
        &[("bad", "SELECT FROM WHERE (("), ("ops", "")],
        &[("ops", ModelKind::Operations)],
    );
    assert_eq!(p["bad"].grain.reason.as_deref(), Some("unparsed"));
    assert!(!p["bad"].complete && !p["bad"].row_scope.comparable);
    assert_eq!(p["ops"].grain.reason.as_deref(), Some("not_a_query"));
    let _ = p["bad"].to_json();
}

#[test]
fn downstream_of_unparsed_model_is_unknown() {
    let p = profiles(&[
        ("bad", "SELECT FROM WHERE (("),
        ("child", "SELECT id FROM proj.core.bad"),
    ]);
    assert!(!p["child"].attribute("id").is_some_and(|a| a.is_known()));
    assert!(!p["child"].complete);
}

#[test]
fn filters_normalized_order_and_case() {
    let p = profiles(&[
        (
            "a",
            "SELECT id FROM proj.raw.orders WHERE status = 'paid' AND amount > 10",
        ),
        (
            "b",
            "select id from proj.raw.orders where 10 < AMOUNT and 'paid' = STATUS",
        ),
        (
            "c",
            "SELECT id FROM proj.raw.orders WHERE status = 'PAID' AND amount > 10",
        ),
    ]);
    assert_eq!(p["a"].row_scope.filters, p["b"].row_scope.filters);
    assert!(p["a"].row_scope.comparable);
    assert_eq!(p["a"].row_scope.filters.len(), 2);
    assert_ne!(p["a"].row_scope.filters, p["c"].row_scope.filters);
}

#[test]
fn filters_inherited_through_view_and_cte() {
    let p = profiles_with(
        &[
            ("v", "SELECT id, amount FROM proj.raw.orders WHERE status = 'paid'"),
            ("t", "WITH x AS (SELECT id, amount FROM proj.core.v WHERE amount > 0) SELECT id, amount FROM x"),
        ],
        &[("v", ModelKind::View)],
    );
    assert_eq!(p["t"].row_scope.filters.len(), 2);
    assert!(p["v"]
        .row_scope
        .filters
        .iter()
        .all(|f| p["t"].row_scope.filters.contains(f)));
}

#[test]
fn having_is_part_of_scope() {
    let p = &profiles(&[(
        "h",
        "SELECT customer_id, SUM(amount) AS t FROM proj.raw.orders GROUP BY customer_id HAVING t > 100",
    )])["h"];
    assert_eq!(
        p.row_scope.filters,
        vec!["agg:SUM(col:proj.raw.orders.amount) > 100"]
    );
}

#[test]
fn limit_and_sampling_are_not_comparable() {
    let p = profiles(&[
        (
            "l",
            "SELECT id FROM proj.raw.orders ORDER BY amount DESC LIMIT 10",
        ),
        (
            "s",
            "SELECT id FROM proj.raw.orders TABLESAMPLE SYSTEM (10 PERCENT)",
        ),
        ("down", "SELECT id FROM proj.core.l"),
    ]);
    assert!(!p["l"].row_scope.comparable);
    assert_eq!(p["l"].row_scope.reason.as_deref(), Some("limit"));
    assert!(!p["s"].row_scope.comparable);
    assert_eq!(p["s"].row_scope.reason.as_deref(), Some("sampling"));
    assert!(!p["down"].row_scope.comparable);
    assert!(!p["l"].complete);
}

#[test]
fn non_deterministic_filter_is_opaque() {
    let p = &profiles(&[(
        "w",
        "SELECT id FROM proj.raw.orders WHERE created > CURRENT_DATE()",
    )])["w"];
    assert!(!p.row_scope.comparable);
    assert!(p.row_scope.filters[0].starts_with("opaque:"));
}

#[test]
fn declared_grain_carries_origin() {
    let pipeline = build(&[("t", "SELECT id, amount FROM proj.raw.orders")]);
    let key = "proj.core.t";
    let declared = assumed_grains([(key, vec!["id"])]);
    let p = &profile_pipeline(&pipeline, &declared)[key];
    assert_eq!(p.grain.status, GrainStatus::Declared);
    assert_eq!(p.grain.keys, vec!["id"]);
    assert!(p.grain.origin.as_ref().unwrap().contains("assume"));
    let q = profile_query(&pipeline, "SELECT id AS x FROM proj.core.t", &declared);
    assert_eq!(q.grain.status, GrainStatus::Derived);
    assert_eq!(q.grain.keys, vec!["x"]);
}

#[test]
fn profile_query_not_in_pipeline_matches_model_meaning() {
    let pipeline = build(&[(
        "totals",
        "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders GROUP BY customer_id",
    )]);
    let query = profile_query(
        &pipeline,
        "SELECT CUSTOMER_ID AS who, SUM(amount) AS spend FROM `proj.raw.orders` GROUP BY who",
        &DeclaredGrains::new(),
    );
    let model = &profile_pipeline(&pipeline, &DeclaredGrains::new())["proj.core.totals"];
    assert_eq!(query.table, "<query>");
    assert_eq!(query.grain.keys, vec!["who"]);
    assert_eq!(meaning(&query, "spend"), meaning(model, "total"));
    assert_eq!(meaning(&query, "who"), meaning(model, "customer_id"));
    assert_eq!(query.row_scope, model.row_scope);
    assert!(query.complete);
    assert_eq!(pipeline.models.len(), 1);
}

#[test]
fn profile_query_reads_pipeline_models() {
    let pipeline = build_with(
        &[(
            "v",
            "SELECT id, amount FROM proj.raw.orders WHERE status = 'paid'",
        )],
        &[("v", ModelKind::View)],
        orders_schema(),
    );
    let query = profile_query(
        &pipeline,
        "SELECT id, amount AS a FROM proj.core.v",
        &DeclaredGrains::new(),
    );
    assert_eq!(meaning(&query, "a").unwrap(), "col:proj.raw.orders.amount");
    assert_eq!(
        query.row_scope.filters,
        profile_pipeline(&pipeline, &DeclaredGrains::new())["proj.core.v"]
            .row_scope
            .filters
    );
}

#[test]
fn profile_query_odd_input_never_panics() {
    let pipeline = build(&[("t", "SELECT id FROM proj.raw.orders")]);
    for sql in ["", "SELEC ((", "DROP TABLE x"] {
        let result = profile_query(&pipeline, sql, &DeclaredGrains::new());
        assert_eq!(result.grain.status, GrainStatus::Unknown);
        assert!(!result.complete);
        let _ = result.to_json();
    }
}

#[test]
fn to_json_shape() {
    let p = &profiles(&[(
        "t",
        "SELECT customer_id, COUNT(*) AS n FROM proj.raw.orders GROUP BY customer_id",
    )])["t"];
    let data = p.to_json();
    let keys: Vec<&String> = data.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 5);
    assert_eq!(
        data["grain"],
        serde_json::json!({"keys": ["customer_id"], "status": "derived", "reason": null})
    );
    assert_eq!(data["attributes"][1]["meaning"], "agg:COUNT(*)");
}

#[test]
fn wildcard_table_grain_unknown_and_suffix_filter_in_scope() {
    let pipeline = build(&[(
        "w",
        "SELECT id FROM `proj.raw.events_*` WHERE _TABLE_SUFFIX BETWEEN '20240101' AND '20240131'",
    )]);
    let p = &short(profile_pipeline(&pipeline, &DeclaredGrains::new()))["w"];
    assert_eq!(p.grain.reason.as_deref(), Some("wildcard_table"));
    assert!(
        p.row_scope.filters[0].contains("col:proj.raw.events_*._table_suffix"),
        "{:?}",
        p.row_scope
    );
}

#[test]
fn masked_incremental_predicate_not_comparable() {
    let mut pipeline = build_with(
        &[("inc", "SELECT id FROM proj.raw.orders")],
        &[("inc", ModelKind::Incremental)],
        orders_schema(),
    );
    pipeline
        .models
        .get_mut("proj.core.inc")
        .unwrap()
        .masked_expressions = vec!["when(incremental(), 'WHERE x')".into()];
    pipeline.invalidate();
    assert!(
        !profile_pipeline(&pipeline, &DeclaredGrains::new())["proj.core.inc"]
            .row_scope
            .comparable
    );
}

#[test]
fn self_join_meaning() {
    let p = &profiles(&[(
        "sj",
        "SELECT a.id, b.amount AS other_amount FROM (SELECT DISTINCT id, region_id, amount FROM proj.raw.orders) a JOIN (SELECT DISTINCT id, region_id, amount FROM proj.raw.orders) b ON a.region_id = b.region_id",
    )])["sj"];
    assert_eq!(
        meaning(p, "other_amount").unwrap(),
        "col:proj.raw.orders.amount"
    );
    assert_eq!(p.grain.status, GrainStatus::Unknown);
}

#[test]
fn profiles_are_deterministic() {
    let pipeline = build(&[("a", "SELECT id FROM proj.raw.orders")]);
    let first = profile_pipeline(&pipeline, &DeclaredGrains::new());
    assert_eq!(profile_pipeline(&pipeline, &DeclaredGrains::new()), first);
}

#[test]
fn profile_query_matches_whole_project_profile() {
    let pipeline = build(&[
        ("base", "SELECT id, amount FROM proj.raw.orders"),
        (
            "mid",
            "SELECT id, SUM(amount) AS total FROM proj.core.base GROUP BY id",
        ),
        (
            "unrelated",
            "SELECT sku, SUM(qty) AS n FROM proj.raw.order_items GROUP BY sku",
        ),
    ]);
    let sql = "SELECT id, total * 2 AS twice FROM proj.core.mid";
    let query = profile_query(&pipeline, sql, &DeclaredGrains::new());
    let mut whole: Pipeline = pipeline.clone();
    let model = kumosql_pipeline::Model::new(
        kumosql_pipeline::Target::new("", "", "q"),
        ModelKind::Table,
        sql,
    );
    whole.models.insert("q".into(), model);
    whole.invalidate();
    let expected = &profile_pipeline(&whole, &DeclaredGrains::new())["q"];
    assert_eq!(query.grain, expected.grain);
    let a: Vec<_> = query.attributes.iter().map(|a| a.meaning.clone()).collect();
    let b: Vec<_> = expected
        .attributes
        .iter()
        .map(|a| a.meaning.clone())
        .collect();
    assert_eq!(a, b);
}

#[test]
fn asserted_unique_key_is_declared_with_origin() {
    let mut pipeline = build(&[("t", "SELECT id, amount FROM proj.raw.orders")]);
    pipeline.models.get_mut("proj.core.t").unwrap().unique_keys = vec![vec!["id".into()]];
    pipeline.invalidate();
    let p = &profile_pipeline(&pipeline, &DeclaredGrains::new())["proj.core.t"];
    assert_eq!(p.grain.status, GrainStatus::Declared);
    assert_eq!(p.grain.keys, vec!["id"]);
    assert!(p.grain.origin.as_ref().unwrap().contains("uniqueKey"));
}

#[test]
fn source_unique_keys_carry_into_passthrough() {
    let mut pipeline = build(&[("t", "SELECT id AS order_id, amount FROM proj.raw.orders")]);
    pipeline
        .source_unique_keys
        .insert("proj.raw.orders".into(), vec![vec!["id".into()]]);
    pipeline.invalidate();
    let p = &profile_pipeline(&pipeline, &DeclaredGrains::new())["proj.core.t"];
    assert_eq!(p.grain.status, GrainStatus::Derived);
    assert_eq!(p.grain.keys, vec!["order_id"]);
}

#[test]
fn nested_field_meaning() {
    let schema = schema(&[(
        "proj.raw.events",
        &[
            ("id", "INT64"),
            ("payload", "STRUCT<Kind STRING>"),
            ("doc", "JSON"),
        ],
    )]);
    let mut pipeline = build_with(
        &[(
            "e",
            "SELECT id, payload.Kind AS kind, e.payload.Kind AS kind2 FROM proj.raw.events e",
        )],
        &[],
        schema,
    );
    pipeline.sources.insert(
        "proj.raw.events".into(),
        kumosql_pipeline::Target::new("proj", "raw", "events"),
    );
    pipeline.invalidate();
    let p = &short(profile_pipeline(&pipeline, &DeclaredGrains::new()))["e"];
    assert_eq!(
        meaning(p, "kind").unwrap(),
        "field(col:proj.raw.events.payload, kind)"
    );
    assert_eq!(meaning(p, "kind"), meaning(p, "kind2"));
}

#[test]
fn union_by_name_reads_each_column_by_its_name_in_any_order_and_case() {
    let p = profiles(&[
        (
            "u",
            "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders WHERE status = 'a' \
             GROUP BY customer_id \
             UNION ALL BY NAME \
             SELECT SUM(qty) AS TOTAL, order_id AS Customer_Id FROM proj.raw.order_items \
             WHERE sku = 'x' GROUP BY order_id",
        ),
        (
            "d",
            "SELECT id, amount FROM proj.raw.orders UNION DISTINCT BY NAME \
             SELECT amount, id FROM proj.raw.orders",
        ),
        (
            "down",
            "WITH c AS (SELECT * FROM proj.core.u) SELECT total AS t FROM proj.core.u",
        ),
    ]);
    let total = "union(agg:SUM(col:proj.raw.order_items.qty)|agg:SUM(col:proj.raw.orders.amount))";
    assert_eq!(meaning(&p["u"], "total").unwrap(), total);
    assert_eq!(
        meaning(&p["u"], "customer_id").unwrap(),
        "union(col:proj.raw.order_items.order_id|col:proj.raw.orders.customer_id)"
    );
    assert_eq!(meaning(&p["down"], "t").unwrap(), total);
    assert_eq!(p["u"].grain.reason.as_deref(), Some("union_mixed_grain"));
    assert_eq!(p["d"].grain.keys, vec!["amount", "id"]);
    // swapped order, same columns: each name has one meaning
    assert_eq!(
        meaning(&p["d"], "amount").unwrap(),
        "col:proj.raw.orders.amount"
    );
}

#[test]
fn union_by_name_modes_pad_or_drop_the_columns_a_branch_lacks() {
    let branches = |operator: &str| {
        format!(
            "SELECT id, amount FROM proj.raw.orders {operator} \
             SELECT qty, order_id AS id FROM proj.raw.order_items"
        )
    };
    let id = "union(col:proj.raw.order_items.order_id|col:proj.raw.orders.id)";
    let amount = "union(col:proj.raw.orders.amount|const:NULL)";
    let qty = "union(col:proj.raw.order_items.qty|const:NULL)";
    let full = branches("FULL OUTER UNION ALL BY NAME");
    let through = format!("WITH u AS ({full}) SELECT id, amount, qty FROM u");
    let left = branches("LEFT UNION ALL BY NAME");
    let listed = branches("FULL UNION ALL BY NAME ON (qty, id)");
    let inner = branches("INNER UNION ALL BY NAME");
    let common = branches("UNION ALL CORRESPONDING");
    let p = profiles(&[
        ("full_", full.as_str()),
        ("through", through.as_str()),
        ("left_", left.as_str()),
        ("listed", listed.as_str()),
        ("inner_", inner.as_str()),
        ("common", common.as_str()),
    ]);
    let names = |table: &str| -> Vec<&str> {
        p[table]
            .attributes
            .iter()
            .map(|a| a.column.as_str())
            .collect()
    };
    for table in ["full_", "through"] {
        assert_eq!(names(table), ["id", "amount", "qty"], "{table}");
        assert_eq!(meaning(&p[table], "id").unwrap(), id, "{table}");
        assert_eq!(meaning(&p[table], "amount").unwrap(), amount, "{table}");
        assert_eq!(meaning(&p[table], "qty").unwrap(), qty, "{table}");
    }
    assert_eq!(names("left_"), ["id", "amount"]);
    assert_eq!(meaning(&p["left_"], "amount").unwrap(), amount);
    assert_eq!(meaning(&p["listed"], "qty").unwrap(), qty);
    assert_eq!(meaning(&p["listed"], "id").unwrap(), id);
    for table in ["inner_", "common"] {
        assert_eq!(names(table), ["id"], "{table}");
        assert_eq!(meaning(&p[table], "id").unwrap(), id, "{table}");
    }
}

#[test]
fn union_by_name_that_bigquery_rejects_is_unknown() {
    let p = profiles(&[
        (
            "plain",
            "SELECT id, amount FROM proj.raw.orders UNION ALL BY NAME SELECT id FROM proj.raw.orders",
        ),
        (
            "strict",
            "SELECT id FROM proj.raw.orders UNION DISTINCT STRICT CORRESPONDING \
             SELECT order_id FROM proj.raw.order_items",
        ),
        (
            "twice",
            "SELECT id, amount AS ID FROM proj.raw.orders UNION ALL BY NAME \
             SELECT id, amount AS ID FROM proj.raw.orders",
        ),
    ]);
    for table in ["plain", "strict", "twice"] {
        for attribute in &p[table].attributes {
            assert_eq!(attribute.meaning, None, "{table}: {attribute:?}");
            assert_eq!(
                attribute.reason.as_deref(),
                Some("by_name_set_operation"),
                "{table}"
            );
        }
    }
    assert_eq!(
        p["strict"].grain.reason.as_deref(),
        Some("by_name_set_operation")
    );
}

#[test]
fn union_by_name_nested_with_positional_unions() {
    let p = profiles(&[
        (
            "after",
            "SELECT id, amount FROM proj.raw.orders UNION ALL \
             SELECT order_id, qty FROM proj.raw.order_items UNION ALL BY NAME \
             SELECT 0 AS amount, 1 AS id",
        ),
        (
            // the last branch is positional and unnamed
            "before",
            "SELECT id, amount FROM proj.raw.orders UNION ALL BY NAME \
             SELECT qty AS amount, order_id AS id FROM proj.raw.order_items UNION ALL \
             SELECT 1, 0",
        ),
        (
            "parens",
            "SELECT 1 AS id, 0 AS amount UNION ALL BY NAME \
             (SELECT id, amount FROM proj.raw.orders UNION ALL \
              SELECT order_id, qty FROM proj.raw.order_items)",
        ),
    ]);
    let id = "col:proj.raw.order_items.order_id|col:proj.raw.orders.id";
    let amount = "col:proj.raw.order_items.qty|col:proj.raw.orders.amount";
    for table in ["after", "before"] {
        assert_eq!(
            meaning(&p[table], "id").unwrap(),
            format!("union({id}|const:1)"),
            "{table}"
        );
        assert_eq!(
            meaning(&p[table], "amount").unwrap(),
            format!("union({amount}|const:0)"),
            "{table}"
        );
    }
    // a parenthesized union keeps its own `union(...)`, as between positional ones
    assert_eq!(
        meaning(&p["parens"], "id").unwrap(),
        format!("union(const:1|union({id}))")
    );
    assert_eq!(
        meaning(&p["parens"], "amount").unwrap(),
        format!("union(const:0|union({amount}))")
    );
}

#[test]
fn a_constant_branch_is_not_dropped_by_a_column_passed_through() {
    let p = profiles(&[(
        "m",
        "WITH u AS (SELECT amount FROM proj.raw.orders UNION ALL SELECT 0) SELECT amount FROM u",
    )]);
    assert_eq!(
        meaning(&p["m"], "amount").unwrap(),
        "union(col:proj.raw.orders.amount|const:0)"
    );
}
