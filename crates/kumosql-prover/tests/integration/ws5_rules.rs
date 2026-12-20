//! Self joins on a unique key, nested `DISTINCT`, `QUALIFY ROW_NUMBER() = 1` dedup forms, roll-ups
//! of grouped derived tables, and the `LIMIT`/`NOT IN` containment rules, over synthetic
//! `shop.orders`, `shop.customers` and `shop.events` tables.
//!
//! Every pair proven here is also evaluated on a few hundred small random databases that satisfy
//! the declared facts, and must return the same bag (or, for containment, a sub-bag) on each.

use kumosql_prover::eval::{Database, Table};
use kumosql_prover::*;

fn schema() -> ProverSchema {
    ProverSchema::new()
        .with_table(
            "shop.orders",
            TableSchema::new(["order_id", "customer_id", "amount", "status"])
                .with_types([
                    ("order_id", "INT64"),
                    ("customer_id", "INT64"),
                    ("amount", "INT64"),
                    ("status", "STRING"),
                ])
                .with_not_null(["order_id"])
                .with_unique_key(["order_id"]),
        )
        .with_table(
            "shop.customers",
            TableSchema::new(["customer_id", "ext_id", "name", "country"])
                .with_types([
                    ("customer_id", "INT64"),
                    ("ext_id", "INT64"),
                    ("name", "STRING"),
                    ("country", "STRING"),
                ])
                .with_not_null(["customer_id"])
                .with_unique_key(["customer_id"])
                // unique among the rows that have one: several rows may have no ext_id
                .with_unique_key(["ext_id"]),
        )
        .with_table(
            "shop.events",
            TableSchema::new(["event_id", "customer_id", "kind", "score"]).with_types([
                ("event_id", "INT64"),
                ("customer_id", "INT64"),
                ("kind", "STRING"),
                ("score", "FLOAT64"),
            ]),
        )
}

fn prove(left: &str, right: &str) -> EquivalenceResult {
    prove_equivalent(left, right, &ProveOptions::default().with_schema(schema()))
}

// ------------------------------------------------------------------ random databases

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize].clone()
    }
}

fn int(v: Option<i64>) -> Value {
    v.map_or(Value::Null, Value::Int)
}

fn text(v: Option<&str>) -> Value {
    v.map_or(Value::Null, |s| Value::Str(s.to_string()))
}

/// A database with every declared key unique and every NOT NULL column filled.
fn database(seed: u64) -> Database {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut db = Database::new();
    let customers = [Some(1), Some(2), Some(3), None];
    let amounts = [Some(-2), Some(0), Some(1), Some(5), None];
    let statuses = [Some("a"), Some("b"), Some("c"), None];
    let n = (rng.next() % 6) as i64;
    let orders = (0..n)
        .map(|i| {
            vec![
                Value::Int(10 + i),
                int(rng.pick(&customers)),
                int(rng.pick(&amounts)),
                text(rng.pick(&statuses)),
            ]
        })
        .collect();
    db.insert(
        "shop.orders",
        Table {
            columns: ["order_id", "customer_id", "amount", "status"]
                .map(String::from)
                .to_vec(),
            rows: orders,
        },
    );
    let m = (rng.next() % 4) as i64;
    let mut ext_used = Vec::new();
    let customers_rows = (0..m)
        .map(|i| {
            let ext = match rng.next() % 3 {
                0 => None,
                _ => {
                    let e = 100 + (rng.next() % 3) as i64;
                    if ext_used.contains(&e) {
                        None
                    } else {
                        ext_used.push(e);
                        Some(e)
                    }
                }
            };
            vec![
                Value::Int(1 + i),
                int(ext),
                text(rng.pick(&[Some("ann"), Some("bob"), None])),
                text(rng.pick(&[Some("DE"), Some("FR"), None])),
            ]
        })
        .collect();
    db.insert(
        "shop.customers",
        Table {
            columns: ["customer_id", "ext_id", "name", "country"]
                .map(String::from)
                .to_vec(),
            rows: customers_rows,
        },
    );
    let e = (rng.next() % 5) as i64;
    let events = (0..e)
        .map(|_| {
            vec![
                int(rng.pick(&[Some(1), Some(2), Some(2)])),
                int(rng.pick(&customers)),
                text(rng.pick(&[Some("view"), Some("buy"), None])),
                Value::Null,
            ]
        })
        .collect();
    db.insert(
        "shop.events",
        Table {
            columns: ["event_id", "customer_id", "kind", "score"]
                .map(String::from)
                .to_vec(),
            rows: events,
        },
    );
    db
}

/// The declared column types, for the reference evaluator.
fn types_of(table: &str) -> &'static [(&'static str, &'static str)] {
    match table {
        "shop.orders" => &[
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
            ("status", "STRING"),
        ],
        "shop.customers" => &[
            ("customer_id", "INT64"),
            ("ext_id", "INT64"),
            ("name", "STRING"),
            ("country", "STRING"),
        ],
        _ => &[
            ("event_id", "INT64"),
            ("customer_id", "INT64"),
            ("kind", "STRING"),
            ("score", "FLOAT64"),
        ],
    }
}

/// The same database for `kumosql_eval`, which also runs `LIMIT`, windows and `QUALIFY`.
fn reference(db: &Database) -> kumosql_eval::Database {
    use kumosql_eval::Value as V;
    let tables = db.tables.iter().map(|(name, table)| {
        let rows = table
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Int(i) => V::Int64(*i),
                        Value::Str(s) => V::String(s.clone()),
                        _ => V::Null,
                    })
                    .collect()
            })
            .collect();
        let typed = kumosql_eval::Table::with_types(types_of(name), rows).expect("typed table");
        (name.clone(), typed)
    });
    kumosql_eval::Database::with_tables(tables)
}

fn bag(sql: &str, db: &Database) -> Vec<String> {
    let mut rows: Vec<String> = match evaluate_sql(sql, db) {
        Ok(relation) => relation
            .rows
            .iter()
            .map(|r| {
                format!(
                    "{:?}",
                    r.iter()
                        .map(|v| match v {
                            Value::Int(i) => format!("{i}"),
                            Value::Str(s) => format!("'{s}'"),
                            Value::Null => "NULL".into(),
                            other => format!("{other:?}"),
                        })
                        .collect::<Vec<_>>()
                )
            })
            .collect(),
        Err(EvalError::Unsupported(_)) => {
            let result =
                kumosql_eval::evaluate(sql, &reference(db), &kumosql_eval::EvalOptions::default())
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            result
                .rows
                .iter()
                .map(|r| {
                    format!(
                        "{:?}",
                        r.iter()
                            .map(|v| match v {
                                kumosql_eval::Value::Int64(i) => format!("{i}"),
                                kumosql_eval::Value::String(s) => format!("'{s}'"),
                                kumosql_eval::Value::Null => "NULL".into(),
                                other => format!("{other:?}"),
                            })
                            .collect::<Vec<_>>()
                    )
                })
                .collect()
        }
        Err(e) => panic!("{sql}: {e:?}"),
    };
    rows.sort();
    rows
}

/// The two queries return the same bag on every sampled database.
#[track_caller]
fn same_on_samples(left: &str, right: &str) {
    for seed in 1..400 {
        let db = database(seed);
        assert_eq!(
            bag(left, &db),
            bag(right, &db),
            "seed {seed}\n{left}\n{right}"
        );
    }
}

/// Every row of `narrow` is a row of `broad` at least as often, on every sampled database.
#[track_caller]
fn within_on_samples(narrow: &str, broad: &str) {
    for seed in 1..400 {
        let db = database(seed);
        let mut b = bag(broad, &db);
        for row in bag(narrow, &db) {
            let Some(i) = b.iter().position(|x| *x == row) else {
                panic!("seed {seed}: {row} missing\n{narrow}\n{broad}");
            };
            b.remove(i);
        }
    }
}

#[track_caller]
fn proven(left: &str, right: &str) -> EquivalenceResult {
    let result = prove(left, right);
    assert_eq!(result.status, EquivalenceStatus::Proven, "{result:#?}");
    same_on_samples(left, right);
    result
}

#[track_caller]
fn not_proven(left: &str, right: &str) {
    let result = prove(left, right);
    assert_ne!(result.status, EquivalenceStatus::Proven, "{result:#?}");
}

// ------------------------------------------------------------------ self joins

#[test]
fn a_self_join_on_a_unique_not_null_key_is_the_table() {
    let result = proven(
        "SELECT a.order_id, b.amount FROM shop.orders a JOIN shop.orders b ON a.order_id = b.order_id",
        "SELECT order_id, amount FROM shop.orders",
    );
    assert!(
        result
            .assumptions
            .iter()
            .any(|a| a.contains("is unique in shop.orders (declared key)")),
        "{result:#?}"
    );
    // the comma form, with other filters on either read
    proven(
        "SELECT a.order_id, b.status FROM shop.orders a, shop.orders b \
         WHERE b.order_id = a.order_id AND b.amount > 0",
        "SELECT order_id, status FROM shop.orders WHERE amount > 0",
    );
    // a LEFT JOIN of the table to itself on its key always matches its own row
    proven(
        "SELECT a.order_id, b.status FROM shop.orders a \
         LEFT JOIN shop.orders b ON a.order_id = b.order_id",
        "SELECT order_id, status FROM shop.orders",
    );
}

#[test]
fn a_self_join_next_to_another_table_is_eliminated() {
    proven(
        "SELECT a.order_id, b.amount, c.country FROM shop.orders a \
         JOIN shop.orders b ON a.order_id = b.order_id \
         JOIN shop.customers c ON a.customer_id = c.customer_id",
        "SELECT o.order_id, o.amount, c.country FROM shop.orders o \
         JOIN shop.customers c ON o.customer_id = c.customer_id",
    );
}

#[test]
fn a_nullable_unique_key_keeps_only_rows_with_a_key() {
    // an inner self join drops the rows with no ext_id
    proven(
        "SELECT a.customer_id, b.name FROM shop.customers a \
         JOIN shop.customers b ON a.ext_id = b.ext_id",
        "SELECT customer_id, name FROM shop.customers WHERE ext_id IS NOT NULL",
    );
    not_proven(
        "SELECT a.customer_id, b.name FROM shop.customers a \
         JOIN shop.customers b ON a.ext_id = b.ext_id",
        "SELECT customer_id, name FROM shop.customers",
    );
    // a LEFT JOIN on a nullable key leaves b NULL where a has no key: never eliminated
    not_proven(
        "SELECT a.customer_id, b.name FROM shop.customers a \
         LEFT JOIN shop.customers b ON a.ext_id = b.ext_id",
        "SELECT customer_id, name FROM shop.customers",
    );
}

#[test]
fn a_self_join_without_a_unique_key_is_kept() {
    // duplicate event ids multiply rows: m rows with one id become m * m
    let result = prove(
        "SELECT a.event_id, b.kind FROM shop.events a JOIN shop.events b ON a.event_id = b.event_id",
        "SELECT event_id, kind FROM shop.events",
    );
    assert_ne!(result.status, EquivalenceStatus::Proven, "{result:#?}");
    // a key column that is not part of the equality
    not_proven(
        "SELECT a.order_id FROM shop.orders a JOIN shop.orders b ON a.customer_id = b.customer_id",
        "SELECT order_id FROM shop.orders",
    );
    // an extra condition in a LEFT JOIN may leave b NULL
    not_proven(
        "SELECT a.order_id, b.status FROM shop.orders a \
         LEFT JOIN shop.orders b ON a.order_id = b.order_id AND b.amount > 0",
        "SELECT order_id, status FROM shop.orders",
    );
}

// ------------------------------------------------------------------ nested DISTINCT

#[test]
fn nested_distincts_collapse() {
    proven(
        "SELECT DISTINCT customer_id FROM (SELECT DISTINCT customer_id FROM shop.orders)",
        "SELECT DISTINCT customer_id FROM shop.orders",
    );
    proven(
        "SELECT DISTINCT customer_id FROM (SELECT DISTINCT customer_id, status FROM shop.orders)",
        "SELECT DISTINCT customer_id FROM shop.orders",
    );
    proven(
        "SELECT customer_id FROM (SELECT DISTINCT customer_id FROM shop.orders) GROUP BY customer_id",
        "SELECT DISTINCT customer_id FROM shop.orders",
    );
    // duplicate-insensitive aggregates read the set
    proven(
        "SELECT status, MAX(amount) AS hi FROM (SELECT DISTINCT status, amount FROM shop.orders) \
         GROUP BY status",
        "SELECT status, MAX(amount) AS hi FROM shop.orders GROUP BY status",
    );
    // a projection of every column of a DISTINCT derived table is DISTINCT itself
    proven(
        "SELECT d.status, d.customer_id FROM (SELECT DISTINCT customer_id, status FROM shop.orders) d \
         WHERE d.status = 'a'",
        "SELECT DISTINCT status, customer_id FROM shop.orders WHERE status = 'a'",
    );
}

#[test]
fn distinct_under_a_bag_aggregate_is_kept() {
    for (left, right) in [
        (
            "SELECT COUNT(*) AS n FROM (SELECT DISTINCT customer_id FROM shop.orders)",
            "SELECT COUNT(*) AS n FROM shop.orders",
        ),
        (
            "SELECT SUM(amount) AS s FROM (SELECT DISTINCT amount FROM shop.orders)",
            "SELECT SUM(amount) AS s FROM shop.orders",
        ),
        (
            "SELECT status, COUNT(*) AS n FROM (SELECT DISTINCT status, amount FROM shop.orders) \
             GROUP BY status",
            "SELECT status, COUNT(*) AS n FROM shop.orders GROUP BY status",
        ),
        // only some columns of the derived table: its rows may repeat once projected
        (
            "SELECT d.customer_id FROM (SELECT DISTINCT customer_id, status FROM shop.orders) d",
            "SELECT DISTINCT customer_id FROM shop.orders",
        ),
    ] {
        not_proven(left, right);
    }
}

// ------------------------------------------------------------------ QUALIFY ROW_NUMBER() = 1

const LATEST_QUALIFY: &str = "SELECT order_id, customer_id FROM shop.orders \
     QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id DESC) = 1";

#[test]
fn the_qualify_subquery_and_cte_dedup_forms_are_one() {
    proven(
        LATEST_QUALIFY,
        "SELECT * EXCEPT (rn) FROM (SELECT order_id, customer_id, \
         ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id DESC) AS rn \
         FROM shop.orders) WHERE rn = 1",
    );
    proven(
        LATEST_QUALIFY,
        "WITH ranked AS (SELECT order_id, customer_id, \
         ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id DESC) AS rn \
         FROM shop.orders) SELECT * EXCEPT (rn) FROM ranked WHERE rn = 1",
    );
    // `* EXCEPT` that keeps the counter is another query
    not_proven(
        LATEST_QUALIFY,
        "SELECT * EXCEPT (customer_id) FROM (SELECT order_id, customer_id, \
         ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id DESC) AS rn \
         FROM shop.orders) WHERE rn = 1",
    );
}

#[test]
fn a_numbering_over_a_unique_partition_keeps_every_row() {
    proven(
        "SELECT order_id, amount FROM shop.orders \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY amount) = 1",
        "SELECT order_id, amount FROM shop.orders",
    );
    proven(
        "SELECT order_id, amount FROM shop.orders WHERE amount > 0 \
         QUALIFY RANK() OVER (PARTITION BY order_id, status ORDER BY amount) = 1",
        "SELECT order_id, amount FROM shop.orders WHERE amount > 0",
    );
    // no key: partitions can hold several rows
    not_proven(
        "SELECT event_id, kind FROM shop.events \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY event_id ORDER BY kind) = 1",
        "SELECT event_id, kind FROM shop.events",
    );
    // a nullable unique key gathers its NULLs into one partition
    not_proven(
        "SELECT customer_id, ext_id FROM shop.customers \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY ext_id ORDER BY customer_id) = 1",
        "SELECT customer_id, ext_id FROM shop.customers",
    );
}

#[test]
fn tie_dependent_dedups_are_not_equated_with_another_order() {
    for other in [
        "SELECT order_id, customer_id FROM shop.orders \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY amount DESC) = 1",
        "SELECT order_id, customer_id FROM shop.orders \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY order_id) = 1",
    ] {
        not_proven(
            "SELECT order_id, customer_id FROM shop.orders \
             QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY amount) = 1",
            other,
        );
    }
}

// ------------------------------------------------------------------ roll-ups

const FINE: &str = "SELECT status, customer_id, SUM(amount) AS s, COUNT(*) AS n, \
     COUNTIF(amount > 0) AS pos, MIN(amount) AS lo, MAX(amount) AS hi, \
     COUNT(DISTINCT amount) AS d FROM shop.orders GROUP BY status, customer_id";

#[test]
fn additive_aggregates_roll_up() {
    proven(
        "SELECT status, SUM(amount) AS s, COUNT(*) AS n, COUNTIF(amount > 0) AS pos, \
         MIN(amount) AS lo, MAX(amount) AS hi FROM shop.orders GROUP BY status",
        &format!(
            "SELECT mv.status, SUM(mv.s) AS s, SUM(mv.n) AS n, SUM(mv.pos) AS pos, \
             MIN(mv.lo) AS lo, MAX(mv.hi) AS hi FROM ({FINE}) mv GROUP BY mv.status"
        ),
    );
    // without GROUP BY: a COUNT is the COALESCE of the summed counts
    proven(
        "SELECT COUNT(*) AS n, SUM(amount) AS s, MAX(amount) AS hi FROM shop.orders",
        &format!(
            "SELECT COALESCE(SUM(mv.n), 0) AS n, SUM(mv.s) AS s, MAX(mv.hi) AS hi FROM ({FINE}) mv"
        ),
    );
    // filters and keys over the finer grouping keys
    proven(
        "SELECT customer_id, SUM(amount) AS s FROM shop.orders WHERE status = 'a' \
         GROUP BY customer_id HAVING SUM(amount) > 0",
        &format!(
            "SELECT mv.customer_id, SUM(mv.s) AS s FROM ({FINE}) mv WHERE mv.status = 'a' \
             GROUP BY mv.customer_id HAVING SUM(mv.s) > 0"
        ),
    );
    // distinct keys of the finer groups
    proven(
        "SELECT status, COUNT(DISTINCT customer_id) AS c FROM shop.orders GROUP BY status",
        &format!("SELECT mv.status, COUNT(DISTINCT mv.customer_id) AS c FROM ({FINE}) mv GROUP BY mv.status"),
    );
}

#[test]
fn non_additive_roll_ups_are_refused() {
    for (left, right) in [
        // the sum of no counts is NULL
        (
            "SELECT COUNT(*) AS n FROM shop.orders",
            format!("SELECT SUM(mv.n) AS n FROM ({FINE}) mv"),
        ),
        // distinct counts do not add up
        (
            "SELECT status, COUNT(DISTINCT amount) AS d FROM shop.orders GROUP BY status",
            format!("SELECT mv.status, SUM(mv.d) AS d FROM ({FINE}) mv GROUP BY mv.status"),
        ),
        // the count of groups is not the count of rows
        (
            "SELECT status, COUNT(*) AS n FROM shop.orders GROUP BY status",
            format!("SELECT mv.status, COUNT(*) AS n FROM ({FINE}) mv GROUP BY mv.status"),
        ),
        // the largest partial sum is not the sum
        (
            "SELECT status, SUM(amount) AS s FROM shop.orders GROUP BY status",
            format!("SELECT mv.status, MAX(mv.s) AS s FROM ({FINE}) mv GROUP BY mv.status"),
        ),
        // AVG of partial results
        (
            "SELECT status, AVG(amount) AS m FROM shop.orders GROUP BY status",
            format!("SELECT mv.status, AVG(mv.lo) AS m FROM ({FINE}) mv GROUP BY mv.status"),
        ),
    ] {
        not_proven(left, &right);
    }
    // a FLOAT64 sum rounds differently when re-associated
    not_proven(
        "SELECT kind, SUM(score) AS s FROM shop.events GROUP BY kind",
        "SELECT mv.kind, SUM(mv.s) AS s FROM (SELECT kind, customer_id, SUM(score) AS s \
         FROM shop.events GROUP BY kind, customer_id) mv GROUP BY mv.kind",
    );
    // a HAVING on the finer groups drops rows the coarser query keeps
    not_proven(
        "SELECT status, SUM(amount) AS s FROM shop.orders GROUP BY status",
        "SELECT mv.status, SUM(mv.s) AS s FROM (SELECT status, customer_id, SUM(amount) AS s \
         FROM shop.orders GROUP BY status, customer_id HAVING COUNT(*) > 1) mv GROUP BY mv.status",
    );
}

// ------------------------------------------------------------------ containment

#[track_caller]
fn contained(narrow: &str, broad: &str) {
    let result = check_containment(narrow, broad, Some(&schema()));
    assert_eq!(result.status, ContainmentStatus::Contained, "{result:#?}");
    within_on_samples(narrow, broad);
}

#[track_caller]
fn not_contained(narrow: &str, broad: &str) {
    let result = check_containment(narrow, broad, Some(&schema()));
    assert_ne!(result.status, ContainmentStatus::Contained, "{result:#?}");
}

#[test]
fn an_ordered_limit_is_within_a_larger_one_at_the_same_offset() {
    contained(
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 2",
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 4",
    );
    contained(
        "SELECT order_id, amount FROM shop.orders ORDER BY order_id DESC LIMIT 1 OFFSET 2",
        "SELECT order_id, amount FROM shop.orders ORDER BY order_id DESC LIMIT 3 OFFSET 2",
    );
    // a larger limit, no order, another order, other offsets, or an order with ties
    not_contained(
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 4",
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 2",
    );
    not_contained(
        "SELECT order_id FROM shop.orders LIMIT 2",
        "SELECT order_id FROM shop.orders LIMIT 4",
    );
    not_contained(
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 2",
        "SELECT order_id FROM shop.orders ORDER BY order_id DESC LIMIT 4",
    );
    not_contained(
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 2 OFFSET 1",
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 4 OFFSET 2",
    );
    not_contained(
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 2 OFFSET 1",
        "SELECT order_id FROM shop.orders ORDER BY order_id LIMIT 4",
    );
    not_contained(
        "SELECT order_id FROM shop.orders ORDER BY amount LIMIT 2",
        "SELECT order_id FROM shop.orders ORDER BY amount LIMIT 4",
    );
}

#[test]
fn in_lists_are_contained_by_subset() {
    contained(
        "SELECT order_id FROM shop.orders WHERE status IN ('a', 'b')",
        "SELECT order_id FROM shop.orders WHERE status IN ('a', 'b', 'c')",
    );
    contained(
        "SELECT order_id FROM shop.orders WHERE status = 'a'",
        "SELECT order_id FROM shop.orders WHERE status IN ('a', 'b')",
    );
    contained(
        "SELECT order_id FROM shop.orders WHERE status NOT IN ('a', 'b', 'c')",
        "SELECT order_id FROM shop.orders WHERE status NOT IN ('a', 'b')",
    );
    contained(
        "SELECT order_id FROM shop.orders WHERE amount NOT IN (0, 1, 5) AND status = 'a'",
        "SELECT order_id FROM shop.orders WHERE amount NOT IN (5, 0)",
    );
    not_contained(
        "SELECT order_id FROM shop.orders WHERE status IN ('a', 'b', 'c')",
        "SELECT order_id FROM shop.orders WHERE status IN ('a', 'b')",
    );
    not_contained(
        "SELECT order_id FROM shop.orders WHERE status NOT IN ('a', 'b')",
        "SELECT order_id FROM shop.orders WHERE status NOT IN ('a', 'b', 'c')",
    );
    // a NULL in the broad NOT IN list makes it never TRUE
    not_contained(
        "SELECT order_id FROM shop.orders WHERE status NOT IN ('a', 'b')",
        "SELECT order_id FROM shop.orders WHERE status NOT IN ('a', NULL)",
    );
}
