//! The Jaffle Shop project (dbt-labs/jaffle_shop_duckdb, Apache-2.0), written as Dataform SQLX
//! with the dbt `{{ ref() }}` calls as `${ref()}` and the Jinja loops expanded. The expected
//! lineage is the hand-written `expected_lineage.json` of the reference fixture, in this crate's
//! transform vocabulary (`renamed` -> rename, `expression` -> computed, `aggregate` -> aggregated).

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::*;

const STG_CUSTOMERS: &str = r#"config { type: "view" }
with source as (
    select * from ${ref('raw_customers')}
),
renamed as (
    select
        id as customer_id,
        first_name,
        last_name
    from source
)
select * from renamed
"#;

const STG_ORDERS: &str = r#"config { type: "view" }
with source as (
    select * from ${ref('raw_orders')}
),
renamed as (
    select
        id as order_id,
        user_id as customer_id,
        order_date,
        status
    from source
)
select * from renamed
"#;

const STG_PAYMENTS: &str = r#"config { type: "view" }
with source as (
    select * from ${ref('raw_payments')}
),
renamed as (
    select
        id as payment_id,
        order_id,
        payment_method,
        -- `amount` is currently stored in cents, so we convert it to dollars
        amount / 100 as amount
    from source
)
select * from renamed
"#;

const ORDERS: &str = r#"config { type: "table" }
with orders as (
    select * from ${ref('stg_orders')}
),
payments as (
    select * from ${ref('stg_payments')}
),
order_payments as (
    select
        order_id,
        sum(case when payment_method = 'credit_card' then amount else 0 end) as credit_card_amount,
        sum(case when payment_method = 'coupon' then amount else 0 end) as coupon_amount,
        sum(case when payment_method = 'bank_transfer' then amount else 0 end) as bank_transfer_amount,
        sum(case when payment_method = 'gift_card' then amount else 0 end) as gift_card_amount,
        sum(amount) as total_amount
    from payments
    group by order_id
),
final as (
    select
        orders.order_id,
        orders.customer_id,
        orders.order_date,
        orders.status,
        order_payments.credit_card_amount,
        order_payments.coupon_amount,
        order_payments.bank_transfer_amount,
        order_payments.gift_card_amount,
        order_payments.total_amount as amount
    from orders
    left join order_payments
        on orders.order_id = order_payments.order_id
)
select * from final
"#;

const CUSTOMERS: &str = r#"config { type: "table" }
with customers as (
    select * from ${ref('stg_customers')}
),
orders as (
    select * from ${ref('stg_orders')}
),
payments as (
    select * from ${ref('stg_payments')}
),
customer_orders as (
        select
        customer_id,
        min(order_date) as first_order,
        max(order_date) as most_recent_order,
        count(order_id) as number_of_orders
    from orders
    group by customer_id
),
customer_payments as (
    select
        orders.customer_id,
        sum(amount) as total_amount
    from payments
    left join orders on
         payments.order_id = orders.order_id
    group by orders.customer_id
),
final as (
    select
        customers.customer_id,
        customers.first_name,
        customers.last_name,
        customer_orders.first_order,
        customer_orders.most_recent_order,
        customer_orders.number_of_orders,
        customer_payments.total_amount as customer_lifetime_value
    from customers
    left join customer_orders
        on customers.customer_id = customer_orders.customer_id
    left join customer_payments
        on  customers.customer_id = customer_payments.customer_id
)
select * from final
"#;

/// `(column, sources, transform, seed sources)` from `expected_lineage.json`.
const EXPECTED: &[(&str, &[&str], Transform, &[&str])] = &[
    (
        "stg_customers.customer_id",
        &["raw_customers.id"],
        Transform::Rename,
        &["raw_customers.id"],
    ),
    (
        "stg_customers.first_name",
        &["raw_customers.first_name"],
        Transform::Passthrough,
        &["raw_customers.first_name"],
    ),
    (
        "stg_customers.last_name",
        &["raw_customers.last_name"],
        Transform::Passthrough,
        &["raw_customers.last_name"],
    ),
    (
        "stg_orders.order_id",
        &["raw_orders.id"],
        Transform::Rename,
        &["raw_orders.id"],
    ),
    (
        "stg_orders.customer_id",
        &["raw_orders.user_id"],
        Transform::Rename,
        &["raw_orders.user_id"],
    ),
    (
        "stg_orders.order_date",
        &["raw_orders.order_date"],
        Transform::Passthrough,
        &["raw_orders.order_date"],
    ),
    (
        "stg_orders.status",
        &["raw_orders.status"],
        Transform::Passthrough,
        &["raw_orders.status"],
    ),
    (
        "stg_payments.payment_id",
        &["raw_payments.id"],
        Transform::Rename,
        &["raw_payments.id"],
    ),
    (
        "stg_payments.order_id",
        &["raw_payments.order_id"],
        Transform::Passthrough,
        &["raw_payments.order_id"],
    ),
    (
        "stg_payments.payment_method",
        &["raw_payments.payment_method"],
        Transform::Passthrough,
        &["raw_payments.payment_method"],
    ),
    (
        "stg_payments.amount",
        &["raw_payments.amount"],
        Transform::Computed,
        &["raw_payments.amount"],
    ),
    (
        "customers.customer_id",
        &["stg_customers.customer_id"],
        Transform::Passthrough,
        &["raw_customers.id"],
    ),
    (
        "customers.first_name",
        &["stg_customers.first_name"],
        Transform::Passthrough,
        &["raw_customers.first_name"],
    ),
    (
        "customers.last_name",
        &["stg_customers.last_name"],
        Transform::Passthrough,
        &["raw_customers.last_name"],
    ),
    (
        "customers.first_order",
        &["stg_orders.order_date"],
        Transform::Aggregated,
        &["raw_orders.order_date"],
    ),
    (
        "customers.most_recent_order",
        &["stg_orders.order_date"],
        Transform::Aggregated,
        &["raw_orders.order_date"],
    ),
    (
        "customers.number_of_orders",
        &["stg_orders.order_id"],
        Transform::Aggregated,
        &["raw_orders.id"],
    ),
    (
        "customers.customer_lifetime_value",
        &["stg_payments.amount"],
        Transform::Aggregated,
        &["raw_payments.amount"],
    ),
    (
        "orders.order_id",
        &["stg_orders.order_id"],
        Transform::Passthrough,
        &["raw_orders.id"],
    ),
    (
        "orders.customer_id",
        &["stg_orders.customer_id"],
        Transform::Passthrough,
        &["raw_orders.user_id"],
    ),
    (
        "orders.order_date",
        &["stg_orders.order_date"],
        Transform::Passthrough,
        &["raw_orders.order_date"],
    ),
    (
        "orders.status",
        &["stg_orders.status"],
        Transform::Passthrough,
        &["raw_orders.status"],
    ),
    (
        "orders.credit_card_amount",
        &["stg_payments.amount", "stg_payments.payment_method"],
        Transform::Aggregated,
        &["raw_payments.amount", "raw_payments.payment_method"],
    ),
    (
        "orders.coupon_amount",
        &["stg_payments.amount", "stg_payments.payment_method"],
        Transform::Aggregated,
        &["raw_payments.amount", "raw_payments.payment_method"],
    ),
    (
        "orders.bank_transfer_amount",
        &["stg_payments.amount", "stg_payments.payment_method"],
        Transform::Aggregated,
        &["raw_payments.amount", "raw_payments.payment_method"],
    ),
    (
        "orders.gift_card_amount",
        &["stg_payments.amount", "stg_payments.payment_method"],
        Transform::Aggregated,
        &["raw_payments.amount", "raw_payments.payment_method"],
    ),
    (
        "orders.amount",
        &["stg_payments.amount"],
        Transform::Aggregated,
        &["raw_payments.amount"],
    ),
];

fn jaffle() -> Pipeline {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".to_string(),
        "defaultProject: jaffle\ndefaultDataset: main\n".to_string(),
    );
    for seed in ["raw_customers", "raw_orders", "raw_payments"] {
        files.insert(
            format!("definitions/seeds/{seed}.sqlx"),
            format!("config {{ type: \"declaration\", name: \"{seed}\" }}"),
        );
    }
    for (name, sql) in [
        ("staging/stg_customers", STG_CUSTOMERS),
        ("staging/stg_orders", STG_ORDERS),
        ("staging/stg_payments", STG_PAYMENTS),
        ("orders", ORDERS),
        ("customers", CUSTOMERS),
    ] {
        files.insert(format!("definitions/{name}.sqlx"), sql.to_string());
    }
    let mut schema = SourceSchema::new();
    for (seed, header) in [
        ("raw_customers", "id,first_name,last_name"),
        ("raw_orders", "id,user_id,order_date,status"),
        ("raw_payments", "id,order_id,payment_method,amount"),
    ] {
        schema.insert(
            format!("jaffle.main.{seed}"),
            header
                .split(',')
                .map(|c| (c.to_string(), String::new()))
                .collect(),
        );
    }
    load_from_files(&files, Some(schema)).unwrap()
}

fn key(short: &str) -> ColumnRef {
    let (table, column) = short.split_once('.').unwrap();
    ColumnRef::new(format!("jaffle.main.{table}"), column)
}

#[test]
fn every_column_matches_the_expected_lineage() {
    let p = jaffle();
    assert!(p.completeness().complete, "{:?}", p.completeness().gaps);
    let mut wrong = Vec::new();
    for (column, sources, transform, seeds) in EXPECTED {
        let r = key(column);
        let Some(record) = p.explain_lineage().get(&r) else {
            wrong.push(format!("{column}: no record"));
            continue;
        };
        let want: BTreeSet<ColumnRef> = sources.iter().map(|s| key(s)).collect();
        if record.sources != want {
            wrong.push(format!(
                "{column}: sources {:?}, expected {want:?}",
                record.sources
            ));
        }
        if record.transform != *transform {
            wrong.push(format!(
                "{column}: transform {:?}, expected {transform:?}",
                record.transform
            ));
        }
        let trace = p.trace_column(&r);
        let want_seeds: BTreeSet<ColumnRef> = seeds.iter().map(|s| key(s)).collect();
        if trace.sources != want_seeds || !trace.complete() {
            wrong.push(format!(
                "{column}: seed sources {:?}, expected {want_seeds:?}",
                trace.sources
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let columns = p
        .explain_lineage()
        .keys()
        .filter(|k| k.table.starts_with("jaffle.main."))
        .count();
    assert_eq!(columns, EXPECTED.len());
}

#[test]
fn dependency_order_and_no_dead_columns_in_terminals() {
    let p = jaffle();
    let order = p.topological_order();
    let pos = |k: &str| {
        order
            .iter()
            .position(|o| o == &format!("jaffle.main.{k}"))
            .unwrap()
    };
    assert!(pos("stg_orders") < pos("orders"));
    assert!(pos("stg_payments") < pos("customers"));
    let dead = p.dead_columns();
    assert!(!dead.contains_key("jaffle.main.orders"));
    assert!(!dead.contains_key("jaffle.main.customers"));
    // payment_id is read by no model
    assert_eq!(
        dead.get("jaffle.main.stg_payments")
            .cloned()
            .unwrap_or_default(),
        ["payment_id"]
    );
}

#[test]
fn outer_join_filters_only_match() {
    let p = jaffle();
    let record = &p.explain_lineage()[&key("customers.customer_lifetime_value")];
    let filters = record.filters.as_ref().unwrap();
    let on = filters
        .iter()
        .find(|f| f.kind == FilterKind::Join && f.condition.contains("customer_payments"))
        .expect("the left join");
    assert_eq!(on.effect, FilterEffect::MatchesOnly);
    assert!(
        filters.iter().all(|f| !f.effect.drops_rows()),
        "{filters:?}"
    );
}

#[test]
fn impact_of_dropping_a_seed_column() {
    let p = jaffle();
    let impact = assess_change(
        &p,
        ChangeKind::DropColumn,
        "jaffle.main.raw_payments",
        Some("amount"),
        &[],
    )
    .unwrap();
    let models: BTreeSet<String> = impact
        .affected
        .iter()
        .map(|a| a.model.replace("jaffle.main.", ""))
        .collect();
    assert_eq!(
        models,
        BTreeSet::from([
            "stg_payments".to_string(),
            "orders".into(),
            "customers".into()
        ])
    );
    assert!(impact.unknown.is_empty());
    assert_eq!(impact.safe_to_delete, "unknown");
}

#[test]
fn star_over_one_cte_keeps_the_logic_of_its_columns() {
    // Every model ends with `select * from renamed` or `select * from final`.
    let p = jaffle();
    let lineage = p.explain_lineage();
    let logic = |column: &str| {
        let record = &lineage[&key(column)];
        (record.expression.clone(), record.aggregation_keys.clone())
    };
    let keys = |k: &[&str]| Some(k.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(
        logic("stg_payments.amount"),
        (Some("amount / 100".into()), None)
    );
    assert_eq!(
        logic("stg_customers.customer_id"),
        (Some("id".into()), None)
    );
    assert_eq!(
        logic("orders.credit_card_amount"),
        (
            Some("sum(CASE WHEN payment_method = 'credit_card' THEN amount ELSE 0 END)".into()),
            keys(&["order_id"]),
        )
    );
    assert_eq!(
        logic("orders.amount"),
        (Some("sum(amount)".into()), keys(&["order_id"]))
    );
    assert_eq!(
        logic("customers.number_of_orders"),
        (Some("count(order_id)".into()), keys(&["customer_id"]))
    );
    let missing: Vec<String> = EXPECTED
        .iter()
        .filter(|(column, ..)| lineage[&key(column)].expression.is_none())
        .map(|(column, ..)| column.to_string())
        .collect();
    assert!(missing.is_empty(), "no expression: {missing:?}");
}
