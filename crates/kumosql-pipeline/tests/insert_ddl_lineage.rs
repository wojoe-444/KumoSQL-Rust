//! Column lineage through tables that the loaded job history only fills with `INSERT` statements
//! or shapes with DDL (`CREATE TABLE t (...)`, `ALTER TABLE`, `CREATE ... LIKE / COPY / CLONE`,
//! views, renames). If a person reading the SQL can say where a column's values come from, the
//! trace must too: every case here traces a reader of the table back to its `proj.raw.*` roots.

use kumosql_pipeline::job_sql::{parse_job_history_str, with_jobs};
use kumosql_pipeline::loader::parse_information_schema_columns_str;
use kumosql_pipeline::*;
use serde_json::{json, Value};

fn dest(table: &str) -> Value {
    let p: Vec<&str> = table.split('.').collect();
    json!({"projectId": p[0], "datasetId": p[1], "tableId": p[2]})
}

/// One finished `INFORMATION_SCHEMA.JOBS` row.
fn job(id: &str, kind: &str, table: Option<&str>, query: &str, day: u32) -> Value {
    json!({
        "job_id": id,
        "creation_time": format!("2026-11-{day:02}T00:00:00Z"),
        "project_id": "proj",
        "statement_type": kind,
        "destination_table": table.map(dest),
        "query": query,
    })
}

fn load(jobs: Vec<Value>, base: &Pipeline) -> Pipeline {
    let set = parse_job_history_str(&Value::Array(jobs).to_string(), "history.json").unwrap();
    with_jobs(base, &[set])
}

fn reader(table: &str, column: &str) -> Pipeline {
    Pipeline::from_sql([(
        "proj.mart.out",
        format!("SELECT {column} FROM `{table}`").as_str(),
    )])
}

struct Found {
    complete: bool,
    roots: Vec<String>,
    other_ends: Vec<String>,
    unknown: Vec<String>,
}

fn trace(p: &Pipeline, column: &str) -> Found {
    let options = TraceOptions::new().with_roots(RootSet::from_patterns(["proj.raw.*"]));
    let found = p.trace_column_with(&ColumnRef::new("proj.mart.out", column), &options);
    let mut roots = Vec::new();
    let mut other_ends = Vec::new();
    for (column, end) in &found.ends {
        if matches!(end, SourceEnd::Root) {
            roots.push(column.to_string());
        } else {
            other_ends.push(format!("{column}={end:?}"));
        }
    }
    roots.sort();
    Found {
        complete: found.complete(),
        roots,
        other_ends,
        unknown: found
            .unknown
            .iter()
            .map(|(c, reason)| format!("{c}: {reason}"))
            .collect(),
    }
}

/// The reader of `table.column` traces completely to exactly `roots`.
fn assert_roots(p: &Pipeline, table: &str, column: &str, roots: &[&str]) {
    let found = trace(p, column);
    let want: Vec<String> = {
        let mut w: Vec<String> = roots.iter().map(|r| r.to_string()).collect();
        w.sort();
        w
    };
    assert!(
        found.complete && found.roots == want && found.other_ends.is_empty(),
        "{table}.{column}: complete={} roots={:?} (want {want:?}) other ends={:?} unknown={:?}",
        found.complete,
        found.roots,
        found.other_ends,
        found.unknown
    );
}

fn traces(jobs: Vec<Value>, table: &str, column: &str, roots: &[&str]) -> Pipeline {
    let p = load(jobs, &reader(table, column));
    assert_roots(&p, table, column, roots);
    p
}

fn codes(p: &Pipeline) -> Vec<String> {
    p.all_diagnostics().into_iter().map(|d| d.code).collect()
}

// ------------------------------------------------------------------ the two reported stalls

#[test]
fn create_with_columns_then_alter_add_then_insert_without_a_column_list() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "a1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` ADD COLUMN note STRING",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total, 'n' FROM `proj.raw.src`",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn insert_only_with_aliases_and_no_known_table_columns_maps_by_name() {
    let p = traces(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT oid AS id, total AS amount FROM `proj.raw.src`",
            1,
        )],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
    // the assumption is recorded, never silent
    assert!(codes(&p).contains(&"insert_columns_by_name".to_string()));
    let used = &p.schema_expansions()["proj.s.t"];
    assert!(used
        .iter()
        .any(|e| e.kind == ExpansionKind::InsertByName && e.columns == ["id", "amount"]));
}

#[test]
fn insert_only_with_plain_column_names_maps_by_name() {
    traces(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT id, amount FROM `proj.raw.src`",
            1,
        )],
        "proj.s.t",
        "amount",
        &["proj.raw.src.amount"],
    );
}

#[test]
fn insert_only_with_unnamed_values_says_exactly_why() {
    // `'n'` has no name: nothing says which table column each value lands in
    let p = load(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT oid, total, 'n' FROM `proj.raw.src`",
            1,
        )],
        &reader("proj.s.t", "amount"),
    );
    let found = trace(&p, "amount");
    assert!(!found.complete);
    assert_eq!(found.unknown, ["proj.s.t.amount: insert_target_columns"]);
}

// ------------------------------------------------------------------ column lists and shapes

#[test]
fn insert_column_list_in_another_order_than_the_table() {
    let jobs = vec![
        job(
            "c1",
            "CREATE_TABLE",
            Some("proj.s.t"),
            "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC, note STRING)",
            1,
        ),
        job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` (note, amount, id) SELECT label, total, oid FROM `proj.raw.src`",
            2,
        ),
    ];
    traces(jobs.clone(), "proj.s.t", "amount", &["proj.raw.src.total"]);
    traces(jobs.clone(), "proj.s.t", "note", &["proj.raw.src.label"]);
    traces(jobs, "proj.s.t", "id", &["proj.raw.src.oid"]);
}

#[test]
fn create_if_not_exists_then_insert_without_a_column_list() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE IF NOT EXISTS `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn create_with_partition_cluster_and_options_then_insert() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE OR REPLACE TABLE `proj.s.t` (day DATE, id INT64, amount NUMERIC)\n\
                 PARTITION BY day CLUSTER BY id OPTIONS (description = 'facts')",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT DATE(ts), oid, total FROM `proj.raw.src`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn same_script_create_then_insert() {
    traces(
        vec![job(
            "sc1",
            "SCRIPT",
            None,
            "CREATE TABLE IF NOT EXISTS `proj.s.t` (id INT64, amount NUMERIC);\n\
             INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`;",
            1,
        )],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn same_script_create_alter_add_then_insert() {
    traces(
        vec![job(
            "sc1",
            "SCRIPT",
            None,
            "CREATE TABLE IF NOT EXISTS `proj.s.t` (id INT64, amount NUMERIC);\n\
             ALTER TABLE `proj.s.t` ADD COLUMN IF NOT EXISTS note STRING;\n\
             INSERT INTO `proj.s.t` SELECT oid, total, label FROM `proj.raw.src`;",
            1,
        )],
        "proj.s.t",
        "note",
        &["proj.raw.src.label"],
    );
}

#[test]
fn ctas_then_insert_without_a_column_list() {
    let jobs = vec![
        job(
            "c1",
            "CREATE_TABLE_AS_SELECT",
            Some("proj.s.t"),
            "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount FROM `proj.raw.old`",
            1,
        ),
        job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT k, v FROM `proj.raw.src`",
            2,
        ),
    ];
    traces(
        jobs,
        "proj.s.t",
        "amount",
        &["proj.raw.old.total", "proj.raw.src.v"],
    );
}

#[test]
fn alter_drop_column_between_create_and_insert() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, legacy STRING, amount NUMERIC)",
                1,
            ),
            job(
                "a1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` DROP COLUMN legacy",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn alter_rename_column_between_create_and_insert() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amt NUMERIC)",
                1,
            ),
            job(
                "a1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` RENAME COLUMN amt TO amount",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn alter_with_several_actions_in_one_statement() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, legacy STRING, amt NUMERIC)",
                1,
            ),
            job(
                "a1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` DROP COLUMN legacy, RENAME COLUMN amt TO amount, ADD COLUMN note STRING",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total, label FROM `proj.raw.src`",
                3,
            ),
        ],
        "proj.s.t",
        "note",
        &["proj.raw.src.label"],
    );
}

#[test]
fn an_insert_that_ran_before_a_later_add_column_keeps_its_own_shape() {
    // the INSERT ran on the two-column table; the column was added after it
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                2,
            ),
            job(
                "a1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` ADD COLUMN note STRING",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn a_later_create_replaces_the_shape_an_earlier_one_gave() {
    traces(
        vec![
            job(
                "c0",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE OR REPLACE TABLE `proj.s.t` (amount NUMERIC, id INT64)",
                1,
            ),
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE OR REPLACE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

// ------------------------------------------------------------------ query shapes

#[test]
fn insert_with_a_cte() {
    traces(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` (id, amount)\n\
             WITH x AS (SELECT oid, total * 2 AS doubled FROM `proj.raw.src`)\n\
             SELECT oid, doubled FROM x",
            1,
        )],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn insert_with_a_cte_and_no_column_list_into_a_created_table() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t`\n\
                 WITH x AS (SELECT oid, total * 2 AS doubled FROM `proj.raw.src`)\n\
                 SELECT oid, doubled FROM x",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn insert_union_all_join_group_by_and_window() {
    let created = job(
        "c1",
        "CREATE_TABLE",
        Some("proj.s.t"),
        "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
        1,
    );
    traces(
        vec![
            created.clone(),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.a` UNION ALL SELECT bid, sum_v FROM `proj.raw.b`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.a.total", "proj.raw.b.sum_v"],
    );
    traces(
        vec![
            created.clone(),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT o.oid, o.qty * p.price FROM `proj.raw.orders` o JOIN `proj.raw.prices` p ON o.sku = p.sku",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.orders.qty", "proj.raw.prices.price"],
    );
    traces(
        vec![
            created.clone(),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT customer, SUM(total) FROM `proj.raw.src` GROUP BY customer",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
    traces(
        vec![
            created,
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, SUM(total) OVER (PARTITION BY customer ORDER BY ts) FROM `proj.raw.src`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        // a window's partition and order columns decide the value too
        &["proj.raw.src.customer", "proj.raw.src.total", "proj.raw.src.ts"],
    );
}

#[test]
fn insert_select_star_from_a_table_with_known_columns() {
    // the source's columns come from a snapshot; the target's from its CREATE
    let snapshot = parse_information_schema_columns_str(
        "table_catalog,table_schema,table_name,column_name,ordinal_position\n\
         proj,raw,src,oid,1\nproj,raw,src,total,2\n",
        "columns.csv",
    )
    .unwrap();
    let base = reader("proj.s.t", "amount").with_warehouse_schema(snapshot.clone());
    let p = load(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT * FROM `proj.raw.src`",
                2,
            ),
        ],
        &base,
    );
    assert_roots(&p, "proj.s.t", "amount", &["proj.raw.src.total"]);
    // no CREATE of the target: the star's names are the table's
    let base = reader("proj.s.t", "total").with_warehouse_schema(snapshot);
    let p = load(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT * FROM `proj.raw.src`",
            2,
        )],
        &base,
    );
    assert_roots(&p, "proj.s.t", "total", &["proj.raw.src.total"]);
}

#[test]
fn insert_select_star_from_a_table_another_job_creates() {
    traces(
        vec![
            job(
                "c0",
                "CREATE_TABLE",
                Some("proj.s.stage"),
                "CREATE OR REPLACE TABLE `proj.s.stage` AS SELECT oid, total FROM `proj.raw.src`",
                1,
            ),
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT * FROM `proj.s.stage`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn insert_values_ends_complete_with_no_source() {
    for query in [
        "INSERT INTO `proj.s.t` (id, amount) VALUES (1, 2.0), (2, 3.5)",
        "INSERT INTO `proj.s.t` VALUES (1, 2.0)",
    ] {
        let p = load(
            vec![
                job(
                    "c1",
                    "CREATE_TABLE",
                    Some("proj.s.t"),
                    "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                    1,
                ),
                job("i1", "INSERT", Some("proj.s.t"), query, 2),
            ],
            &reader("proj.s.t", "amount"),
        );
        let found = trace(&p, "amount");
        assert!(
            found.complete && found.roots.is_empty() && found.other_ends.is_empty(),
            "{query}: {:?} {:?} {:?}",
            found.roots,
            found.other_ends,
            found.unknown
        );
    }
}

#[test]
fn several_insert_jobs_union_their_sources() {
    traces(
        vec![
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` (id, amount) SELECT oid, total FROM `proj.raw.a`",
                1,
            ),
            job(
                "i2",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` (amount, id) SELECT price, bid FROM `proj.raw.b`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.a.total", "proj.raw.b.price"],
    );
}

#[test]
fn several_insert_jobs_without_column_lists_union_their_sources() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.a`",
                2,
            ),
            job(
                "i2",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT bid, price FROM `proj.raw.b`",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.a.total", "proj.raw.b.price"],
    );
}

// ------------------------------------------------------------------ copies, views, renames

#[test]
fn create_like_copy_and_clone_take_the_sources_columns() {
    for (kind, word) in [
        ("CREATE_TABLE", "LIKE"),
        ("CREATE_TABLE", "COPY"),
        ("CREATE_TABLE", "CLONE"),
    ] {
        let p = load(
            vec![
                job(
                    "c0",
                    "CREATE_TABLE_AS_SELECT",
                    Some("proj.s.base"),
                    "CREATE OR REPLACE TABLE `proj.s.base` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`",
                    1,
                ),
                job(
                    "c1",
                    kind,
                    Some("proj.s.t"),
                    &format!("CREATE TABLE `proj.s.t` {word} `proj.s.base`"),
                    2,
                ),
            ],
            &reader("proj.s.t", "amount"),
        );
        if word == "LIKE" {
            // LIKE copies the shape, not the rows: nothing fills the column here
            let found = trace(&p, "amount");
            assert!(
                found.roots.is_empty() && !found.complete,
                "LIKE: {:?} {:?}",
                found.roots,
                found.unknown
            );
        } else {
            assert_roots(&p, "proj.s.t", "amount", &["proj.raw.src.total"]);
        }
    }
}

#[test]
fn create_like_then_insert_without_a_column_list() {
    traces(
        vec![
            job(
                "c0",
                "CREATE_TABLE",
                Some("proj.s.base"),
                "CREATE TABLE `proj.s.base` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` LIKE `proj.s.base`",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                3,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn create_view_and_materialized_view_in_job_history() {
    traces(
        vec![job(
            "v1",
            "CREATE_VIEW",
            Some("proj.s.v"),
            "CREATE OR REPLACE VIEW `proj.s.v` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`",
            1,
        )],
        "proj.s.v",
        "amount",
        &["proj.raw.src.total"],
    );
    traces(
        vec![job(
            "v1",
            "CREATE_VIEW",
            Some("proj.s.v"),
            "CREATE OR REPLACE VIEW `proj.s.v` (id, amount) AS SELECT oid, total FROM `proj.raw.src`",
            1,
        )],
        "proj.s.v",
        "amount",
        &["proj.raw.src.total"],
    );
    traces(
        vec![job(
            "v1",
            "CREATE_MATERIALIZED_VIEW",
            Some("proj.s.mv"),
            "CREATE MATERIALIZED VIEW `proj.s.mv` AS SELECT customer, SUM(total) AS amount FROM `proj.raw.src` GROUP BY customer",
            1,
        )],
        "proj.s.mv",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn rename_table_then_read_the_new_name() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE_AS_SELECT",
                Some("proj.s.t"),
                "CREATE OR REPLACE TABLE `proj.s.t` AS SELECT oid AS id, total AS amount FROM `proj.raw.src`",
                1,
            ),
            job(
                "r1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` RENAME TO t2",
                2,
            ),
        ],
        "proj.s.t2",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn rename_table_after_create_and_insert() {
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
                2,
            ),
            job(
                "r1",
                "ALTER_TABLE",
                None,
                "ALTER TABLE `proj.s.t` RENAME TO t2",
                3,
            ),
        ],
        "proj.s.t2",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn rename_in_a_script_then_insert_into_the_new_name() {
    traces(
        vec![job(
            "sc1",
            "SCRIPT",
            None,
            "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC);\n\
             ALTER TABLE `proj.s.t` RENAME TO t2;\n\
             INSERT INTO `proj.s.t2` SELECT oid, total FROM `proj.raw.src`;",
            1,
        )],
        "proj.s.t2",
        "amount",
        &["proj.raw.src.total"],
    );
}

// ------------------------------------------------------------------ schemas and names

#[test]
fn shape_from_a_snapshot_when_the_create_is_older_than_the_window() {
    let snapshot = parse_information_schema_columns_str(
        "table_catalog,table_schema,table_name,column_name,ordinal_position\n\
         proj,s,t,id,1\nproj,s,t,amount,2\n",
        "columns.csv",
    )
    .unwrap();
    let base = reader("proj.s.t", "amount").with_warehouse_schema(snapshot);
    let p = load(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT oid, total FROM `proj.raw.src`",
            1,
        )],
        &base,
    );
    assert_roots(&p, "proj.s.t", "amount", &["proj.raw.src.total"]);
}

#[test]
fn the_snapshot_order_wins_over_the_selected_names() {
    // the snapshot lists (amount, id): the selected names are not what positions say
    let snapshot = parse_information_schema_columns_str(
        "table_catalog,table_schema,table_name,column_name,ordinal_position\n\
         proj,s,t,amount,1\nproj,s,t,id,2\n",
        "columns.csv",
    )
    .unwrap();
    let base = reader("proj.s.t", "amount").with_warehouse_schema(snapshot);
    let p = load(
        vec![job(
            "i1",
            "INSERT",
            Some("proj.s.t"),
            "INSERT INTO `proj.s.t` SELECT total AS amount, oid AS id FROM `proj.raw.src`",
            1,
        )],
        &base,
    );
    assert_roots(&p, "proj.s.t", "amount", &["proj.raw.src.total"]);
}

#[test]
fn unqualified_names_take_the_destinations_dataset() {
    // a DML job's destination is its target: an unqualified target names the default dataset
    traces(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE t (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO t SELECT oid, total FROM `proj.raw.src`",
                2,
            ),
        ],
        "proj.s.t",
        "amount",
        &["proj.raw.src.total"],
    );
}

#[test]
fn unqualified_names_take_the_jobs_default_dataset() {
    // `t` is a different table in each default dataset, with its columns in another order
    let mut other = job(
        "c0",
        "CREATE_TABLE",
        None,
        "CREATE TABLE t (amount NUMERIC, id INT64)",
        1,
    );
    other["default_dataset"] = json!({"project_id": "proj", "dataset_id": "s"});
    let mut create = job(
        "c1",
        "CREATE_TABLE",
        None,
        "CREATE TABLE t (id INT64, amount NUMERIC)",
        1,
    );
    create["default_dataset"] = "proj.stage".into();
    let mut insert = job(
        "i1",
        "INSERT",
        None,
        "INSERT INTO t SELECT oid, total FROM raw.src",
        2,
    );
    insert["configuration"] =
        json!({"query": {"defaultDataset": {"projectId": "proj", "datasetId": "stage"}}});
    let p = load(
        vec![other, create, insert],
        &reader("proj.stage.t", "amount"),
    );
    assert_roots(&p, "proj.stage.t", "amount", &["proj.raw.src.total"]);
}

#[test]
fn a_ddl_only_job_is_not_a_sql_reading_failure() {
    let p = load(
        vec![
            job(
                "c1",
                "CREATE_TABLE",
                Some("proj.s.t"),
                "CREATE TABLE `proj.s.t` (id INT64, amount NUMERIC)",
                1,
            ),
            job(
                "a1",
                "ALTER_TABLE",
                Some("proj.s.t"),
                "ALTER TABLE `proj.s.t` ADD COLUMN note STRING",
                2,
            ),
            job(
                "i1",
                "INSERT",
                Some("proj.s.t"),
                "INSERT INTO `proj.s.t` SELECT oid, total, 'n' FROM `proj.raw.src`",
                3,
            ),
        ],
        &reader("proj.s.t", "amount"),
    );
    assert!(
        !codes(&p).contains(&"job_sql_unread".to_string()),
        "{:?}",
        p.all_diagnostics()
    );
}
