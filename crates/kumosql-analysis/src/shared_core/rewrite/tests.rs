//! Models that keep their own query over a base, checked by running old and new on small rows.

use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

use super::super::{find_shared_cores, CoreConsumer, SharedCoreCluster, SharedCoreOptions};

const JOINS: &str = "FROM p.raw.orders AS o JOIN p.raw.shipments AS s ON o.order_id = s.order_id JOIN p.raw.carriers AS c ON s.carrier_id = c.carrier_id";

const TABLES: [(&str, &[(&str, &str)]); 4] = [
    (
        "orders",
        &[
            ("order_id", "INT64"),
            ("status", "STRING"),
            ("gross", "INT64"),
        ],
    ),
    (
        "shipments",
        &[
            ("shipment_id", "INT64"),
            ("order_id", "INT64"),
            ("carrier_id", "INT64"),
            ("weight", "INT64"),
        ],
    ),
    (
        "carriers",
        &[
            ("carrier_id", "INT64"),
            ("carrier_name", "STRING"),
            ("region", "STRING"),
        ],
    ),
    (
        "events",
        &[("order_id", "INT64"), ("state", "STRING"), ("seq", "INT64")],
    ),
];

fn text(v: &str) -> Value {
    Value::String(v.into())
}

fn rows() -> Database {
    let int = Value::Int64;
    let data: [Vec<Vec<Value>>; 4] = [
        vec![
            vec![int(1), text("open"), int(10)],
            vec![int(2), text("closed"), int(20)],
            vec![int(3), text("open"), int(30)],
            vec![int(4), Value::Null, int(40)],
        ],
        vec![
            vec![int(1), int(1), int(7), int(4)],
            vec![int(2), int(1), int(7), int(9)],
            vec![int(3), int(2), int(8), int(12)],
            vec![int(4), int(3), int(7), int(40)],
            vec![int(5), Value::Null, int(8), int(1)],
        ],
        vec![
            vec![int(7), text("north"), text("n")],
            vec![int(8), text("south"), text("s")],
        ],
        vec![
            vec![int(1), text("packed"), int(1)],
            vec![int(1), text("sent"), int(2)],
            vec![int(2), text("sent"), int(1)],
        ],
    ];
    Database::with_tables(TABLES.iter().zip(data).map(|((name, columns), rows)| {
        (
            format!("p.raw.{name}"),
            Table::with_types(columns, rows).expect("typed rows"),
        )
    }))
}

fn pipeline(models: &[(&str, &str)]) -> Pipeline {
    let mut schema = SourceSchema::new();
    for (table, columns) in TABLES {
        let columns = columns.iter().map(|(c, t)| (c.to_string(), t.to_string()));
        schema.insert(format!("p.raw.{table}"), columns.collect());
    }
    Pipeline::new(
        models.iter().map(|(name, sql)| {
            let dataset = if name.ends_with("core") {
                "mart"
            } else {
                "rpt"
            };
            let sql = sql.replace("{joins}", JOINS);
            Model::new(Target::new("p", dataset, *name), ModelKind::Table, sql)
        }),
        TABLES
            .iter()
            .map(|(t, _)| Target::new("p", "raw", *t))
            .collect::<Vec<_>>(),
        schema,
    )
}

fn cluster(models: &[(&str, &str)]) -> SharedCoreCluster {
    let mut report = find_shared_cores(&pipeline(models), &SharedCoreOptions::default());
    assert_eq!(report.clusters.len(), 1, "{report:?}");
    report.clusters.remove(0)
}

/// Run the consumer's own check, the base's query inlined, on the small rows.
fn agrees(consumer: &CoreConsumer) {
    let rewrite = consumer.rewrite_sql.as_deref().expect("a rewrite");
    let check = consumer.check_sql.as_deref().expect("a check");
    kumosql_sql::parse_query(rewrite).expect("the rewrite parses");
    let found = evaluate(check, &rows(), &EvalOptions::default())
        .unwrap_or_else(|e| panic!("{e:?}\n{check}"));
    assert_eq!(found.rows, [[Value::Int64(0)]], "{check}");
    assert_eq!(consumer.status, "hypothesis");
}

/// The consumer named `name`, with a rewrite that agrees and reads the base.
fn kept(cluster: &SharedCoreCluster, name: &str) -> String {
    let consumer = cluster
        .consumers
        .iter()
        .find(|c| c.model == format!("p.rpt.{name}"))
        .unwrap_or_else(|| panic!("{name}: {:?}", cluster.consumers));
    assert!(consumer.rewrite_sql.is_some(), "{consumer:?}");
    agrees(consumer);
    let sql = consumer.rewrite_sql.clone().expect("a rewrite");
    assert!(sql.contains(&cluster.base.table), "{sql}");
    assert!(!sql.contains("p.raw.shipments"), "{sql}");
    sql
}

const PLAIN: &str = "SELECT o.order_id, c.carrier_name {joins}";
const DISTINCT: &str = "SELECT DISTINCT c.carrier_name, o.status {joins}";
const ROLLUP: &str = "WITH per_order AS (SELECT o.order_id, c.carrier_name, SUM(s.weight) AS weight {joins} GROUP BY o.order_id, c.carrier_name) SELECT carrier_name, COUNT(*) AS orders, MAX(weight) AS heaviest FROM per_order GROUP BY carrier_name";
const LATEST: &str = "SELECT o.order_id, c.carrier_name, s.weight {joins} QUALIFY ROW_NUMBER() OVER (PARTITION BY o.order_id ORDER BY s.weight DESC) = 1";
const LOOKUP: &str = "WITH latest AS (SELECT order_id, state FROM p.raw.events QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY seq DESC) = 1) SELECT o.order_id, l.state, c.carrier_name {joins} LEFT JOIN latest AS l ON l.order_id = o.order_id";
const DERIVED: &str = "SELECT o.order_id, t.seen {joins} LEFT JOIN (SELECT order_id, COUNT(*) AS seen FROM p.raw.events GROUP BY order_id) AS t ON t.order_id = o.order_id";

fn consumers() -> Vec<(&'static str, &'static str)> {
    vec![
        ("plain", PLAIN),
        ("distinct_names", DISTINCT),
        ("rollup", ROLLUP),
        ("latest", LATEST),
        ("lookup", LOOKUP),
        ("derived", DERIVED),
    ]
}

#[test]
fn a_new_core_serves_distinct_rollups_ranking_and_lookups() {
    // none of these is a row per row of the joins, so none can be the base
    let distinct_lookup = LOOKUP.replace(
        "SELECT o.order_id, l.state",
        "SELECT DISTINCT o.order_id, l.state",
    );
    let distinct_derived = DERIVED.replace("SELECT o.order_id", "SELECT DISTINCT o.order_id");
    let models = [
        ("distinct_names", DISTINCT),
        ("rollup", ROLLUP),
        ("latest", LATEST),
        ("lookup", distinct_lookup.as_str()),
        ("derived", distinct_derived.as_str()),
    ];
    let found = cluster(&models);
    assert_eq!(found.base.kind, "new");
    let base = found.base.sql.as_deref().expect("a base");
    kumosql_sql::parse_query(base).expect("the base parses");
    assert!(!found.base.columns_to_add.is_empty());
    for (name, _) in models {
        kept(&found, name);
    }
    assert!(kept(&found, "distinct_names").contains("SELECT DISTINCT"));
    let rollup = kept(&found, "rollup");
    assert_eq!(rollup.matches("GROUP BY").count(), 2, "{rollup}");
    let latest = kept(&found, "latest");
    assert!(latest.contains("QUALIFY ROW_NUMBER()"), "{latest}");
    let lookup = kept(&found, "lookup");
    assert!(
        lookup.contains("latest AS (") && lookup.contains("LEFT JOIN latest"),
        "{lookup}"
    );
    assert!(kept(&found, "derived").contains("LEFT JOIN ("));
}

#[test]
fn an_existing_base_gains_the_columns_the_kept_queries_read() {
    let mut models = consumers();
    models.push((
        "shipment_core",
        "SELECT s.shipment_id, o.order_id, c.carrier_name FROM p.raw.orders AS o JOIN p.raw.shipments AS s ON o.order_id = s.order_id JOIN p.raw.carriers AS c ON s.carrier_id = c.carrier_id",
    ));
    let found = cluster(&models);
    assert_eq!(found.base.kind, "existing");
    assert_eq!(found.base.table, "p.mart.shipment_core");
    let added: Vec<&str> = found
        .base
        .columns_to_add
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert!(
        added.contains(&"status") && added.contains(&"weight"),
        "{added:?}"
    );
    assert!(found
        .base
        .columns_to_add
        .iter()
        .all(|c| !c.needed_by.is_empty()));
    kumosql_sql::parse_query(found.base.sql.as_deref().expect("a base")).expect("it parses");
    for (name, _) in consumers() {
        kept(&found, name);
    }
}

#[test]
fn stars_unions_using_and_filtered_ctes_keep_their_columns() {
    let found = cluster(&[
        ("plain", PLAIN),
        ("plain_too", "SELECT o.order_id, o.status, c.carrier_name {joins}"),
        ("starred", "SELECT DISTINCT o.*, c.carrier_name {joins}"),
        (
            "either",
            "SELECT DISTINCT o.order_id, c.carrier_name {joins} WHERE o.status = 'open' UNION ALL SELECT DISTINCT o.order_id, c.region {joins} WHERE s.weight > 5",
        ),
        (
            "using_cte",
            "WITH heavy AS (SELECT * FROM p.raw.shipments WHERE weight > 3) SELECT DISTINCT status, carrier_name FROM p.raw.orders JOIN heavy USING (order_id) JOIN p.raw.carriers USING (carrier_id)",
        ),
        (
            "named",
            "SELECT o.status AS carrier_name, c.carrier_name AS status, COUNT(*) AS total {joins} GROUP BY 1, 2 HAVING total > 0",
        ),
    ]);
    for name in ["starred", "either", "using_cte", "named"] {
        let sql = kept(&found, name);
        assert!(!sql.contains("p.raw.orders"), "{sql}");
    }
}

#[test]
fn inner_joins_over_the_bases_outer_joins_keep_only_matched_rows() {
    let found = cluster(&[
        ("plain", PLAIN),
        (
            "shipment_core",
            "SELECT o.order_id, s.shipment_id, c.carrier_name FROM p.raw.orders AS o LEFT JOIN p.raw.shipments AS s ON o.order_id = s.order_id LEFT JOIN p.raw.carriers AS c ON s.carrier_id = c.carrier_id",
        ),
        ("distinct_names", DISTINCT),
        ("lookup", LOOKUP),
    ]);
    for name in ["plain", "distinct_names", "lookup"] {
        kept(&found, name);
    }
}

const LATE_SIZE: &str = "CASE WHEN s.weight > 10 THEN 'heavy' ELSE 'light' END";

#[test]
fn lookups_first_commas_windows_and_shared_expressions_agree() {
    let lookup_first = "WITH latest AS (SELECT order_id, state FROM p.raw.events QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY seq DESC) = 1) SELECT DISTINCT l.state, c.carrier_name FROM latest AS l JOIN p.raw.orders AS o ON o.order_id = l.order_id JOIN p.raw.shipments AS s ON o.order_id = s.order_id JOIN p.raw.carriers AS c ON s.carrier_id = c.carrier_id";
    let commas = "SELECT DISTINCT o.order_id, c.carrier_name FROM p.raw.orders AS o, p.raw.shipments AS s, p.raw.carriers AS c WHERE o.order_id = s.order_id AND s.carrier_id = c.carrier_id AND o.gross > 15";
    let computed_lookup = "SELECT DISTINCT o.order_id, f.kind {joins} LEFT JOIN (SELECT order_id, COALESCE(status, 'none') AS kind FROM p.raw.orders) AS f ON f.order_id = o.order_id";
    let windowed = format!("SELECT DISTINCT {LATE_SIZE} AS size, c.carrier_name, SUM(s.weight) OVER (PARTITION BY c.carrier_name ORDER BY s.weight) AS running {{joins}}");
    let grouped = format!("SELECT DISTINCT c.carrier_name, {LATE_SIZE} AS size, COUNT(*) AS total {{joins}} GROUP BY c.carrier_name, size HAVING total > 0 ORDER BY size");
    let models = [
        ("plain", PLAIN),
        ("lookup_first", lookup_first),
        ("commas", commas),
        ("computed_lookup", computed_lookup),
        ("windowed", windowed.as_str()),
        ("grouped", grouped.as_str()),
    ];
    let found = cluster(&models);
    for (name, _) in &models[1..] {
        kept(&found, name);
    }
    assert!(kept(&found, "lookup_first").contains("JOIN latest AS l"));
    assert!(kept(&found, "computed_lookup").contains("COALESCE(status, 'none')"));
    let added: Vec<&str> = found
        .base
        .columns_to_add
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert!(added.contains(&"size"), "{added:?}");
}

#[test]
fn a_scope_the_base_does_not_fit_keeps_its_own_tables() {
    let found = cluster(&[
        ("plain", PLAIN),
        ("plain_too", "SELECT o.order_id, o.status, c.carrier_name {joins}"),
        (
            "either",
            "SELECT DISTINCT o.order_id, c.carrier_name AS name {joins} UNION ALL SELECT DISTINCT o.order_id, o.status FROM p.raw.orders AS o",
        ),
    ]);
    let either = found
        .consumers
        .iter()
        .find(|c| c.model == "p.rpt.either")
        .expect("a consumer");
    agrees(either);
    let sql = either.rewrite_sql.as_deref().unwrap_or_default();
    assert!(sql.contains("p.raw.orders AS o"), "{sql}");
}

/// A model over a `UNION ALL` spine of the shipments, which no thin query can be written over.
const UNION_CORE: &str = "WITH spine AS (SELECT shipment_id, order_id, carrier_id FROM p.raw.shipments WHERE weight >= 10 UNION ALL SELECT shipment_id, order_id, carrier_id FROM p.raw.shipments WHERE weight < 10) SELECT sp.shipment_id, sp.order_id, sp.carrier_id, o.status FROM spine AS sp JOIN p.raw.orders AS o ON sp.order_id = o.order_id JOIN p.raw.carriers AS c ON sp.carrier_id = c.carrier_id";
/// A model that keeps one row per shipment, which no thin query can be written over either.
const LATEST_CORE: &str = "SELECT s.shipment_id, o.order_id, c.carrier_id, o.status FROM p.raw.orders AS o JOIN p.raw.shipments AS s ON o.order_id = s.order_id JOIN p.raw.carriers AS c ON s.carrier_id = c.carrier_id QUALIFY ROW_NUMBER() OVER (PARTITION BY s.shipment_id ORDER BY o.status) = 1";

#[test]
fn a_base_that_cannot_be_followed_keeps_its_query_and_gains_columns() {
    for (core, kept_words) in [(UNION_CORE, "UNION ALL"), (LATEST_CORE, "QUALIFY")] {
        let found = cluster(&[
            ("shipment_core", core),
            ("plain", PLAIN),
            ("distinct_status", DISTINCT),
            ("rollup", ROLLUP),
            ("lookup", LOOKUP),
        ]);
        assert_eq!(found.base.kind, "existing", "{found:?}");
        assert_eq!(found.base.table, "p.mart.shipment_core", "{found:?}");
        assert_eq!(found.base.grain, ["shipment_id"], "{:?}", found.base);
        let sql = found.base.sql.as_deref().expect("base sql");
        kumosql_sql::parse_query(sql).expect("base sql parses");
        assert!(sql.contains(kept_words), "{sql}");
        assert!(sql.contains("LEFT JOIN `p.raw.carriers`"), "{sql}");
        let added: Vec<&str> = found
            .base
            .columns_to_add
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(added.contains(&"carrier_name"), "{added:?}");
        assert!(added.contains(&"weight"), "{added:?}");
        for name in ["plain", "distinct_status", "rollup", "lookup"] {
            let rewrite = kept(&found, name);
            assert!(rewrite.contains("shipment_id IS NOT NULL"), "{rewrite}");
        }
        assert!(
            found
                .base
                .notes
                .iter()
                .any(|n| n.contains("each row of p.raw.shipments exactly once")),
            "{:?}",
            found.base.notes
        );
    }
}

#[test]
fn limits_and_subqueries_in_expressions_are_kept() {
    let tail = "FROM p.raw.events AS e WHERE e.order_id = o.order_id";
    let first = "SELECT s.shipment_id, o.status, c.carrier_name {joins} ORDER BY s.shipment_id DESC LIMIT 2";
    let first_cte = "WITH top AS (SELECT s.shipment_id, c.carrier_name {joins} ORDER BY s.shipment_id LIMIT 3) SELECT carrier_name, COUNT(*) AS total FROM top GROUP BY carrier_name";
    let within = "SELECT DISTINCT o.order_id, c.region {joins} WHERE o.order_id IN (SELECT order_id FROM p.raw.events WHERE seq > 0)";
    let exists = format!(
        "SELECT s.shipment_id, c.carrier_name {{joins}} WHERE NOT EXISTS (SELECT 1 {tail} AND e.seq > 1)"
    );
    let scalar = format!(
        "SELECT DISTINCT o.order_id, (SELECT MAX(e.state) {tail}) AS state, c.carrier_name {{joins}}"
    );
    // `gross` is the order's, `seq` the event's
    let bare = format!("SELECT s.shipment_id, c.region {{joins}} WHERE EXISTS (SELECT 1 {tail} AND gross > seq * 10)");
    let cte = "WITH sent AS (SELECT order_id FROM p.raw.events WHERE state = 'sent') SELECT DISTINCT o.order_id, c.carrier_name {joins} WHERE o.order_id NOT IN (SELECT order_id FROM sent)";
    let models = [
        ("plain", PLAIN),
        (
            "shipment_core",
            "SELECT s.shipment_id AS id, o.order_id AS order_ref, c.carrier_name {joins}",
        ),
        ("first", first),
        ("first_cte", first_cte),
        ("within", within),
        ("not_there", exists.as_str()),
        ("scalar", scalar.as_str()),
        ("bare", bare.as_str()),
        ("cte", cte),
    ];
    let found = cluster(&models);
    assert_eq!(found.base.table, "p.mart.shipment_core", "{found:?}");
    for (name, _) in &models[2..] {
        let sql = kept(&found, name);
        assert!(!sql.contains("p.raw.orders"), "{sql}");
    }
    assert!(kept(&found, "first").contains("LIMIT 2"));
    let sql = kept(&found, "not_there");
    assert!(sql.contains("e.order_id = core.order_ref"), "{sql}");
    assert!(kept(&found, "cte").contains("sent AS ("));
    let notes = |name: &str| {
        let consumer = found.consumers.iter().find(|c| c.model.ends_with(name));
        consumer.expect("a consumer").notes.join("; ")
    };
    assert!(notes(".first").contains("limits its rows"));
    assert!(!notes(".within").contains("limits its rows"));
}

#[test]
fn a_subquery_whose_outer_reads_cannot_be_told_keeps_the_model_as_it_is() {
    let whole = "SELECT s.shipment_id, c.carrier_name {joins} WHERE EXISTS (SELECT 1 FROM p.raw.events AS e WHERE e.state = TO_JSON_STRING(o))";
    let found = cluster(&[
        ("plain", PLAIN),
        (
            "plain_too",
            "SELECT o.order_id, o.status, c.carrier_name {joins}",
        ),
        ("whole", whole),
    ]);
    let whole = found.consumers.iter().find(|c| c.model == "p.rpt.whole");
    let whole = whole.expect("a consumer");
    assert_eq!(whole.rewrite_sql, None, "{whole:?}");
    assert!(!whole.notes.is_empty());
}
