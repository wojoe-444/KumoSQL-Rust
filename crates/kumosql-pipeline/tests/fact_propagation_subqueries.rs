//! `EXISTS`, `NOT EXISTS` and `IN (subquery)` in `WHERE` as semi and anti join steps (#420).
//!
//! Through the public path: `Pipeline::from_queries`, `plan_pipeline`, `propagate_pipeline`.
//! The results are compared with hand-written semi and anti steps, and every fact derived for a
//! query is checked against the rows the in-repo evaluator returns on small bag and NULL
//! fixtures.

use indexmap::IndexMap;
use kumosql_facts::propagation::{
    JoinKind, JoinStep, ProjectStep, PropagationPlan, PropagationReport, Propagator, Step,
};
use kumosql_facts::{col, lit, Fact, FactGraph, Instance, Matching, Predicate, Row, Value};
use kumosql_pipeline::fact_propagation::{plan_pipeline, propagate_pipeline};
use kumosql_pipeline::{Pipeline, SourceSchema};
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::Value as SqlValue;

const CUSTOMERS: &[&str] = &["id", "region"];
const ORDERS: &[&str] = &["id", "customer_id", "amount"];

fn schema(float_customer_id: bool) -> SourceSchema {
    let mut s = SourceSchema::new();
    for (t, cols) in [("raw.customers", CUSTOMERS), ("raw.orders", ORDERS)] {
        s.insert(
            t.to_string(),
            cols.iter()
                .map(|c| {
                    let ty = if float_customer_id && t == "raw.orders" && *c == "customer_id" {
                        "FLOAT64"
                    } else {
                        "INT64"
                    };
                    ((*c).to_string(), ty.to_string())
                })
                .collect::<IndexMap<_, _>>(),
        );
    }
    s
}

fn premises() -> Vec<Fact> {
    vec![
        unique("raw.customers", &["id"]),
        unique_sql("raw.orders", &["id"]),
    ]
}

fn unique(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .build()
        .unwrap()
}

fn unique_sql(rel: &str, cols: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(cols.iter().copied())
        .matching(Matching::Sql)
        .build()
        .unwrap()
}

fn not_null(rel: &str, c: &str) -> Fact {
    Fact::not_null(rel, c).build().unwrap()
}

fn run_with(
    queries: &[(&str, &str)],
    schema: SourceSchema,
    facts: &[Fact],
) -> (FactGraph, PropagationReport, Pipeline) {
    let p = Pipeline::from_queries(queries.iter().copied(), Some(schema));
    let mut g = FactGraph::new();
    for f in facts {
        g.assume(f.clone()).unwrap();
    }
    let (_, report) = propagate_pipeline(&p, &mut g, &Propagator::new());
    (g, report, p)
}

fn run(queries: &[(&str, &str)]) -> (FactGraph, PropagationReport, Pipeline) {
    run_with(queries, schema(false), &premises())
}

fn holds(g: &FactGraph, f: &Fact) -> bool {
    g.supported().contains(&f.id())
}

/// The semi and anti join steps planned for `model`.
fn subquery_joins(p: &Pipeline, model: &str) -> Vec<JoinStep> {
    plan_pipeline(p)
        .plan
        .steps
        .into_iter()
        .filter_map(|s| match s {
            Step::Join(j)
                if matches!(j.kind, JoinKind::Semi | JoinKind::Anti)
                    && j.output.as_str().starts_with(&format!("{model}#")) =>
            {
                Some(j)
            }
            _ => None,
        })
        .collect()
}

fn notes(p: &Pipeline, model: &str) -> String {
    plan_pipeline(p)
        .notes
        .get(model)
        .cloned()
        .unwrap_or_default()
        .join("\n")
}

/// The supported facts that mention only `relation` and raw tables, rendered with `relation`
/// renamed to `as_name`.
fn facts_about(g: &FactGraph, relation: &str, as_name: &str) -> Vec<String> {
    let mut v: Vec<String> = g
        .supported()
        .into_iter()
        .filter_map(|id| g.fact(&id).cloned())
        .filter(|f| {
            let rels = f.relations();
            rels.iter().any(|r| r.as_str() == relation)
                && rels
                    .iter()
                    .all(|r| r.as_str() == relation || r.as_str().starts_with("raw."))
        })
        .map(|f| f.to_string().replace(relation, as_name))
        .collect();
    v.sort();
    v
}

const EXISTS: &str = "SELECT c.id, c.region FROM raw.customers c \
     WHERE EXISTS (SELECT 1 FROM raw.orders o WHERE o.customer_id = c.id)";
const NOT_EXISTS: &str = "SELECT c.id, c.region FROM raw.customers c \
     WHERE NOT EXISTS (SELECT 1 FROM raw.orders o WHERE o.customer_id = c.id)";
const IN: &str = "SELECT id, region FROM raw.customers \
     WHERE id IN (SELECT customer_id FROM raw.orders)";

#[test]
fn exists_is_a_semi_join_that_keeps_the_left_key_despite_duplicate_right_keys() {
    let (g, report, p) = run(&[
        ("stg.active", EXISTS),
        ("mart.active", "SELECT id AS customer_key FROM stg.active"),
    ]);
    let joins = subquery_joins(&p, "stg.active");
    assert_eq!(joins.len(), 1, "{:?}", plan_pipeline(&p).notes);
    let j = &joins[0];
    assert_eq!(j.kind, JoinKind::Semi);
    assert_eq!(j.right.relation.as_str(), "raw.orders");
    assert!(j.right.columns.is_empty());
    assert_eq!(j.equi_keys.len(), 1);
    assert_eq!(j.equi_keys[0].0.as_str(), "id");
    assert_eq!(j.equi_keys[0].1.as_str(), "customer_id");
    assert!(j.residual.is_none());

    // Orders are not unique on customer_id, yet each customer is kept once.
    assert!(holds(&g, &unique("stg.active", &["id"])), "{report:#?}");
    assert!(holds(&g, &not_null("stg.active", "id")));
    let covered = Fact::inclusion("stg.active", ["id"])
        .references("raw.orders", ["customer_id"])
        .build()
        .unwrap();
    assert!(holds(&g, &covered), "{report:#?}");
    // Downstream consumer.
    assert!(holds(&g, &unique("mart.active", &["customer_key"])));
    assert!(holds(&g, &not_null("mart.active", "customer_key")));
    let downstream = Fact::inclusion("mart.active", ["customer_key"])
        .references("raw.orders", ["customer_id"])
        .build()
        .unwrap();
    assert!(holds(&g, &downstream));
    let explanation = g.explain(&downstream.id()).unwrap().render();
    assert!(
        explanation.contains("join/matched_inclusion"),
        "{explanation}"
    );
}

#[test]
fn not_exists_is_an_anti_join_without_coverage_or_non_null() {
    let (g, _, p) = run(&[("stg.idle", NOT_EXISTS)]);
    let joins = subquery_joins(&p, "stg.idle");
    assert_eq!(joins.len(), 1);
    assert_eq!(joins[0].kind, JoinKind::Anti);
    assert!(holds(&g, &unique("stg.idle", &["id"])));
    // A customer with a NULL id has no match and is kept.
    assert!(!holds(&g, &not_null("stg.idle", "id")));
    let covered = Fact::inclusion("stg.idle", ["id"])
        .references("raw.orders", ["customer_id"])
        .build()
        .unwrap();
    assert!(!holds(&g, &covered));
}

#[test]
fn positive_in_is_a_semi_join_and_its_probe_is_non_null() {
    let (g, _, p) = run(&[("stg.buyers", IN)]);
    let joins = subquery_joins(&p, "stg.buyers");
    assert_eq!(joins.len(), 1);
    assert_eq!(joins[0].kind, JoinKind::Semi);
    assert!(holds(&g, &unique("stg.buyers", &["id"])));
    assert!(holds(&g, &not_null("stg.buyers", "id")));
}

#[test]
fn inner_and_outer_conditions_and_residuals_are_placed_on_the_step() {
    let (_, _, p) = run(&[(
        "stg.t",
        "SELECT c.id FROM raw.customers c WHERE c.region = 1 AND c.id IN \
         (SELECT o.customer_id FROM raw.orders o \
          WHERE o.amount > 0 AND c.region > 0 AND o.amount > c.region)",
    )]);
    let joins = subquery_joins(&p, "stg.t");
    assert_eq!(joins.len(), 1, "{}", notes(&p, "stg.t"));
    let j = &joins[0];
    assert_eq!(j.kind, JoinKind::Semi);
    assert_eq!(
        j.right_condition,
        Predicate::gt(col("amount"), lit(0)).normalized()
    );
    assert_eq!(
        j.left_condition,
        Predicate::gt(col("region"), lit(0)).normalized()
    );
    assert!(j.residual.as_deref().is_some_and(|r| r.contains("amount")));
}

#[test]
fn sql_results_match_explicit_semi_and_anti_steps() {
    for (kind, sql) in [(JoinKind::Semi, EXISTS), (JoinKind::Anti, NOT_EXISTS)] {
        let (g, _, _) = run(&[("stg.t", sql), ("mart.t", "SELECT id AS k FROM stg.t")]);
        let from_sql = facts_about(&g, "mart.t", "OUT");

        let plan = PropagationPlan::new()
            .with_step(
                JoinStep::new("x#join", kind, "raw.customers", "raw.orders")
                    .left_column("id", "id")
                    .left_column("region", "region")
                    .on("id", "customer_id"),
            )
            .with_step(
                ProjectStep::new("x#join", "x.t")
                    .column("id", "id")
                    .column("region", "region"),
            )
            .with_step(ProjectStep::new("x.t", "x.mart").column("k", "id"));
        let mut explicit = FactGraph::new();
        for f in premises() {
            explicit.assume(f).unwrap();
        }
        Propagator::new().run(&plan, &mut explicit);
        let from_steps = facts_about(&explicit, "x.mart", "OUT");
        assert!(!from_sql.is_empty());
        assert_eq!(from_sql, from_steps, "{kind:?}");
    }
}

#[test]
fn unsupported_shapes_stay_conservative_with_a_reason() {
    let cases: &[(&str, &str)] = &[
        (
            "NOT IN",
            "SELECT id FROM raw.customers WHERE id NOT IN (SELECT customer_id FROM raw.orders)",
        ),
        (
            "qualify it",
            // `id` names a column of both tables.
            "SELECT c.id FROM raw.customers c \
             WHERE EXISTS (SELECT 1 FROM raw.orders WHERE customer_id = id)",
        ),
        (
            "under OR",
            "SELECT c.id FROM raw.customers c \
             WHERE EXISTS (SELECT 1 FROM raw.orders o WHERE o.customer_id = c.id) OR c.region = 1",
        ),
        (
            "aggregates",
            // Always TRUE: an aggregate returns one row even for no matches.
            "SELECT c.id FROM raw.customers c \
             WHERE EXISTS (SELECT COUNT(*) FROM raw.orders o WHERE o.customer_id = c.id)",
        ),
        (
            "possible aggregates",
            "SELECT c.id FROM raw.customers c WHERE EXISTS (SELECT my_agg(o.amount) FROM raw.orders o WHERE o.customer_id = c.id)",
        ),
        (
            "no usable equality",
            "SELECT c.id FROM raw.customers c \
             WHERE EXISTS (SELECT 1 FROM raw.orders o WHERE o.amount > c.region)",
        ),
        (
            "LIMIT",
            "SELECT c.id FROM raw.customers c \
             WHERE EXISTS (SELECT 1 FROM raw.orders o WHERE o.customer_id = c.id LIMIT 0)",
        ),
        (
            "more than one table",
            "SELECT c.id FROM raw.customers c WHERE EXISTS \
             (SELECT 1 FROM raw.orders o JOIN raw.customers d ON o.customer_id = d.id \
              WHERE o.customer_id = c.id)",
        ),
    ];
    for (why, sql) in cases {
        let (g, report, p) = run(&[("stg.t", sql)]);
        assert!(subquery_joins(&p, "stg.t").is_empty(), "{why}");
        assert!(
            notes(&p, "stg.t").contains(why),
            "{why}: {}",
            notes(&p, "stg.t")
        );
        // Still a sub-bag of the customers: the key survives, coverage and non-null do not.
        assert!(holds(&g, &unique("stg.t", &["id"])), "{why}: {report:#?}");
        assert!(!holds(&g, &not_null("stg.t", "id")), "{why}");
    }
}

#[test]
fn missing_key_type_cannot_establish_an_inclusion() {
    let mut sources = schema(false);
    sources
        .get_mut("raw.orders")
        .unwrap()
        .insert("customer_id".into(), "UNKNOWN".into());
    let (g, _, p) = run_with(&[("stg.t", EXISTS)], sources, &premises());
    assert!(subquery_joins(&p, "stg.t").is_empty());
    assert!(notes(&p, "stg.t").contains("missing declared correlation type"));
    assert!(!holds(&g, &not_null("stg.t", "id")));
}

#[test]
fn keys_that_do_not_compare_by_identity_are_residual() {
    // INT64 customer ids against FLOAT64 order references: 2^53 + 1 matches 2^53.
    let (g, _, p) = run_with(&[("stg.t", EXISTS)], schema(true), &premises());
    assert!(subquery_joins(&p, "stg.t").is_empty());
    let notes = notes(&p, "stg.t");
    assert!(notes.contains("9007199254740993"), "{notes}");
    assert!(!holds(&g, &not_null("stg.t", "id")));
}

// ------------------------------------------------------------------ executed bag/NULL fixtures

fn table(columns: &[&str], rows: &[&[Option<i64>]]) -> Table {
    Table {
        columns: columns.iter().map(|c| (*c).to_string()).collect(),
        rows: rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| v.map_or(SqlValue::Null, SqlValue::Int))
                    .collect()
            })
            .collect(),
    }
}

fn rows_of(columns: &[String], rows: &[Vec<SqlValue>]) -> Vec<Row> {
    rows.iter()
        .map(|r| {
            columns
                .iter()
                .zip(r)
                .map(|(c, v)| {
                    let v = match v {
                        SqlValue::Null => Value::Null,
                        SqlValue::Int(i) => Value::Int(*i),
                        SqlValue::Bool(b) => Value::Bool(*b),
                        other => panic!("unexpected value {other:?}"),
                    };
                    (c.as_str().into(), v)
                })
                .collect()
        })
        .collect()
}

fn databases() -> Vec<Database> {
    let customers: &[&[Option<i64>]] = &[
        &[Some(1), Some(1)],
        &[Some(2), Some(2)],
        &[Some(3), None],
        &[None, Some(1)],
        &[Some(4), Some(2)],
    ];
    let orders_sets: [&[&[Option<i64>]]; 3] = [
        // Duplicate and NULL references.
        &[
            &[Some(10), Some(1), Some(5)],
            &[Some(11), Some(1), Some(7)],
            &[Some(12), None, Some(3)],
            &[Some(13), Some(2), None],
            &[None, None, None],
        ],
        // No orders: semi joins keep nothing, anti joins keep everything.
        &[],
        // Only NULL references: NOT IN would drop every row, NOT EXISTS keeps them.
        &[&[Some(20), None, Some(1)]],
    ];
    orders_sets
        .iter()
        .map(|orders| {
            let mut db = Database::new();
            db.insert("raw.customers", table(CUSTOMERS, customers));
            db.insert("raw.orders", table(ORDERS, orders));
            db
        })
        .collect()
}

#[test]
fn the_fixtures_exercise_duplicate_matches_and_null_semantics() {
    let dbs = databases();
    let count = |sql: &str, db: &Database| evaluate_sql(sql, db).unwrap().rows.len();
    // Customer 1 has two orders and is still returned once; NULL ids never match.
    assert_eq!(count(EXISTS, &dbs[0]), 2);
    assert_eq!(count(IN, &dbs[0]), 2);
    assert_eq!(count(NOT_EXISTS, &dbs[0]), 3);
    // A NULL reference makes NOT IN UNKNOWN for every row, while NOT EXISTS keeps them all:
    // this is why NOT IN is not translated as an anti join.
    let not_in =
        "SELECT id FROM raw.customers WHERE id NOT IN (SELECT customer_id FROM raw.orders)";
    assert_eq!(count(not_in, &dbs[2]), 0);
    assert_eq!(count(NOT_EXISTS, &dbs[2]), 5);
}

#[test]
fn derived_facts_hold_on_executed_bag_and_null_fixtures() {
    let queries = [
        EXISTS,
        NOT_EXISTS,
        IN,
        "SELECT c.id FROM raw.customers c WHERE c.id IN \
         (SELECT o.customer_id FROM raw.orders o WHERE o.amount > 0 AND c.region > 0)",
        "SELECT c.id, c.region FROM raw.customers c WHERE c.region = 1 AND NOT EXISTS \
         (SELECT 1 FROM raw.orders o WHERE o.customer_id = c.id AND o.amount > c.region)",
        // Negative controls: modeled conservatively, checked all the same.
        "SELECT id FROM raw.customers WHERE id NOT IN (SELECT customer_id FROM raw.orders)",
        "SELECT c.id FROM raw.customers c \
         WHERE EXISTS (SELECT COUNT(*) FROM raw.orders o WHERE o.customer_id = c.id)",
    ];
    let mut checked = 0;
    for sql in queries {
        let (g, report, p) = run(&[("result", sql)]);
        assert_eq!(report.refused().count(), 0, "{sql}");
        let columns = p.output_columns("result");
        assert!(!columns.is_empty(), "{sql}");
        let claimed: Vec<Fact> = g
            .supported()
            .into_iter()
            .filter_map(|id| g.fact(&id).cloned())
            .filter(|f| f.relations().iter().any(|r| r.as_str() == "result"))
            .filter(|f| {
                f.relations()
                    .iter()
                    .all(|r| r.as_str() == "result" || r.as_str().starts_with("raw."))
            })
            .collect();
        assert!(!claimed.is_empty(), "{sql}");
        for db in databases() {
            let mut inst = Instance::new();
            for (name, t) in &db.tables {
                let cols: Vec<String> = t.columns.clone();
                inst = inst.with_rows(name.as_str(), rows_of(&cols, &t.rows));
            }
            for f in premises() {
                assert!(f.check(&inst).unwrap().is_empty(), "fixture breaks {f}");
            }
            let result = evaluate_sql(sql, &db).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            let inst = inst.with_rows("result", rows_of(&columns, &result.rows));
            for f in &claimed {
                let violations = f.check(&inst).unwrap();
                assert!(
                    violations.is_empty(),
                    "{sql}: {f} is refuted: {violations:?}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked >= 30, "only {checked} checks");
}
