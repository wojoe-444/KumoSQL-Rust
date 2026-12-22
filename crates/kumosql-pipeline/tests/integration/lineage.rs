//! Multi-hop column lineage through in-memory projects.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::*;

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn schema(tables: &[(&str, &[&str])]) -> SourceSchema {
    tables
        .iter()
        .map(|(t, cols)| {
            (
                t.to_string(),
                cols.iter()
                    .map(|c| (c.to_string(), String::new()))
                    .collect(),
            )
        })
        .collect()
}

fn sources(p: &Pipeline, table: &str, column: &str) -> Vec<String> {
    p.explain_lineage()
        .get(&ColumnRef::new(table, column))
        .unwrap_or_else(|| panic!("no record for {table}.{column}"))
        .sources
        .iter()
        .map(|s| s.to_string())
        .collect()
}

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";

#[test]
fn date_parts_are_syntax_only_in_date_part_positions() {
    for input in [None, Some(schema(&[("events", &["d", "month"])]))] {
        let p = Pipeline::from_queries(
            [
                (
                    "summary",
                    "SELECT DATE_TRUNC(e.d, MONTH) AS result, \
                    DATE_DIFF(d, d, WEEK(MONDAY)) AS weeks, \
                    DATE_TRUNC(month, YEAR) AS first_day, COALESCE(d, month) AS fallback \
                    FROM events e",
                ),
                ("report", "SELECT result FROM summary"),
            ],
            input,
        );
        for (table, column, expected) in [
            ("summary", "result", vec!["d"]),
            ("report", "result", vec!["d"]),
            ("summary", "weeks", vec!["d"]),
            ("summary", "first_day", vec!["month"]),
            ("summary", "fallback", vec!["d", "month"]),
        ] {
            let trace = p.trace_column(&ColumnRef::new(table, column));
            assert!(trace.complete(), "{trace:?}");
            assert_eq!(
                trace.sources,
                expected
                    .into_iter()
                    .map(|c| ColumnRef::new("events", c))
                    .collect()
            );
        }
    }
}

#[test]
fn unnest_struct_fields_shadow_outer_columns_in_array_subqueries() {
    for input in [
        None,
        Some(schema(&[("events", &["flag"])])),
        Some(schema(&[("events", &["flag", "line", "enabled"])])),
    ] {
        for prefix in ["", "x."] {
            let sql = format!(
                "SELECT ARRAY(SELECT {prefix}line FROM \
                 UNNEST([STRUCT('X' AS line, e.flag AS enabled)]) AS x \
                 WHERE {prefix}enabled) AS result FROM events e"
            );
            let p = Pipeline::from_queries([("summary", sql.as_str())], input.clone());
            let trace = p.trace_column(&ColumnRef::new("summary", "result"));
            assert!(trace.complete(), "{trace:?}");
            assert_eq!(
                trace.sources,
                BTreeSet::from([ColumnRef::new("events", "flag")])
            );
            assert_eq!(p.consumed_columns()["summary"], trace.sources);
        }
    }
}

#[test]
fn dataform_operation_traces_copied_columns_inside_a_staging_script() {
    let project = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/staging.sqlx",
            r#"config { type: "declaration" }"#,
        ),
        (
            "definitions/prod.sqlx",
            r#"config { type: "operations", hasOutput: true }
CREATE TEMPORARY FUNCTION CHECK_PK(x INT64) RETURNS INT64 AS (IF(x > 1, ERROR('duplicate'), x));
SELECT pk, CHECK_PK(COUNT(*)) FROM `p.d.staging` GROUP BY 1 HAVING COUNT(*) > 1 LIMIT 1;
CREATE OR REPLACE TABLE ${self()} COPY `p.d.staging`;
DROP TABLE `p.d.staging`;"#,
        ),
        (
            "definitions/consumer.sqlx",
            r#"config { type: "view" }
SELECT payload FROM ${ref("prod")}"#,
        ),
    ]);
    let pipeline = load_from_files(
        &project,
        Some(schema(&[("p.d.staging", &["pk", "payload"])])),
    )
    .unwrap();
    assert_eq!(pipeline.models["p.d.prod"].kind, ModelKind::Operations);
    assert_eq!(pipeline.output_columns("p.d.prod"), ["pk", "payload"]);
    assert_eq!(
        sources(&pipeline, "p.d.prod", "payload"),
        ["p.d.staging.payload"]
    );
    let trace = pipeline.trace_column(&ColumnRef::new("p.d.consumer", "payload"));
    assert!(trace
        .upstream
        .contains(&ColumnRef::new("p.d.staging", "payload")));
    assert!(!pipeline
        .diagnostics
        .iter()
        .any(|d| d.model == "p.d.prod" && d.code == "parse_error"));
}

fn project() -> Pipeline {
    let f = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/src.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "events" }"#,
        ),
        (
            "definitions/src2.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "legacy_events" }"#,
        ),
        (
            "definitions/clean.sqlx",
            r#"config { type: "view" }
WITH base AS (
  SELECT id, user_id, payload, ts FROM ${ref("events")}
), named AS (
  SELECT id AS event_id, user_id, payload.user.country AS country, payload, ts FROM base
)
SELECT * EXCEPT (payload), payload.device.os AS os FROM named
"#,
        ),
        (
            "definitions/unioned.sqlx",
            r#"config { type: "table" }
SELECT event_id, user_id, ts FROM ${ref("clean")}
UNION ALL
SELECT legacy_id, legacy_user, created FROM ${ref("legacy_events")}
"#,
        ),
        (
            "definitions/daily.sqlx",
            r#"config { type: "table" }
SELECT DATE(ts) AS day, COUNT(DISTINCT user_id) AS users, COUNT(*) AS n
FROM ${ref("unioned")} GROUP BY day
"#,
        ),
        (
            "definitions/scripted.sqlx",
            r#"config { type: "table" }
CREATE TEMP TABLE recent AS SELECT user_id, country FROM ${ref("clean")} WHERE ts > TIMESTAMP '2026-01-01';
SELECT user_id, country, 1 AS one FROM recent
"#,
        ),
    ]);
    load_from_files(
        &f,
        Some(schema(&[
            ("p.raw.events", &["id", "user_id", "payload", "ts", "extra"]),
            (
                "p.raw.legacy_events",
                &["legacy_id", "legacy_user", "created"],
            ),
        ])),
    )
    .unwrap()
}

#[test]
fn ctes_structs_and_except() {
    let p = project();
    assert_eq!(sources(&p, "p.d.clean", "event_id"), ["p.raw.events.id"]);
    assert_eq!(
        p.explain_lineage()[&ColumnRef::new("p.d.clean", "event_id")].transform,
        Transform::Rename
    );
    assert_eq!(
        sources(&p, "p.d.clean", "country"),
        ["p.raw.events.payload.user.country"]
    );
    assert_eq!(
        sources(&p, "p.d.clean", "os"),
        ["p.raw.events.payload.device.os"]
    );
    let outputs = p.output_columns("p.d.clean");
    assert!(!outputs.contains(&"payload".to_string()), "{outputs:?}");
    assert!(p.consumed_columns()["p.d.clean"]
        .iter()
        .any(|c| c.column == "payload"));
}

#[test]
fn unions_and_aggregates_trace_to_both_branches() {
    let p = project();
    assert_eq!(
        sources(&p, "p.d.unioned", "user_id"),
        ["p.d.clean.user_id", "p.raw.legacy_events.legacy_user"]
    );
    assert_eq!(
        p.explain_lineage()[&ColumnRef::new("p.d.unioned", "user_id")].transform,
        Transform::Union
    );
    let users = ColumnRef::new("p.d.daily", "users");
    assert_eq!(p.explain_lineage()[&users].transform, Transform::Aggregated);
    let trace = p.trace_column(&users);
    assert!(trace.complete());
    assert_eq!(
        trace.sources,
        BTreeSet::from([
            ColumnRef::new("p.raw.events", "user_id"),
            ColumnRef::new("p.raw.legacy_events", "legacy_user"),
        ])
    );
    let n = &p.explain_lineage()[&ColumnRef::new("p.d.daily", "n")];
    assert_eq!(n.status, LineageStatus::Constant);
    assert_eq!(n.transform, Transform::Literal);
}

#[test]
fn scripts_splice_temp_tables() {
    let p = project();
    assert_eq!(
        sources(&p, "p.d.scripted", "country"),
        ["p.d.clean.country"]
    );
    let trace = p.trace_column(&ColumnRef::new("p.d.scripted", "country"));
    assert!(trace.sources.contains(&ColumnRef::with_path(
        "p.raw.events",
        "payload",
        vec!["user".into(), "country".into()]
    )));
    assert!(
        trace
            .filters
            .iter()
            .any(|(_, f)| f.condition.contains("ts >")),
        "{:?}",
        trace.filters
    );
    assert_eq!(
        p.upstream()["p.d.scripted"],
        BTreeSet::from(["p.d.clean".to_string()])
    );
}

#[test]
fn lineage_report_rows() {
    let p = project();
    let rows = p.lineage_report();
    let row = rows
        .iter()
        .find(|r| r["node"] == "p.d.clean" && r["column"] == "country")
        .expect("a row");
    assert_eq!(row["status"], "traced");
    assert_eq!(row["sources"][0]["field"], "user.country");
    assert_eq!(row["complete"], true);
}

#[test]
fn merge_into_another_table_feeds_it() {
    let f = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/target.sqlx",
            r#"config { type: "declaration", name: "accounts" }"#,
        ),
        (
            "definitions/staged.sqlx",
            r#"config { type: "table" }
SELECT 1 AS id, 'a' AS name, 10 AS balance"#,
        ),
        (
            "definitions/upsert.sqlx",
            r#"config { type: "operations" }
MERGE ${ref("accounts")} T
USING ${ref("staged")} S
ON T.id = S.id
WHEN MATCHED THEN UPDATE SET balance = S.balance
WHEN NOT MATCHED THEN INSERT (id, name, balance) VALUES (S.id, S.name, S.balance)
"#,
        ),
        (
            "definitions/report.sqlx",
            r#"config { type: "view" }
SELECT id, balance FROM ${ref("accounts")}"#,
        ),
    ]);
    let p = load_from_files(
        &f,
        Some(schema(&[("p.d.accounts", &["id", "name", "balance"])])),
    )
    .unwrap();
    assert!(
        p.upstream()["p.d.accounts"].contains("p.d.staged"),
        "{:?}",
        p.upstream()
    );
    assert_eq!(
        p.table_writes()["p.d.upsert"],
        BTreeSet::from(["p.d.accounts".to_string()])
    );
    let balance = &p.explain_lineage()[&ColumnRef::new("p.d.accounts", "balance")];
    assert!(
        balance
            .sources
            .contains(&ColumnRef::new("p.d.staged", "balance")),
        "{balance:?}"
    );
    let trace = p.trace_column(&ColumnRef::new("p.d.report", "balance"));
    assert!(trace
        .upstream
        .contains(&ColumnRef::new("p.d.staged", "balance")));
}

#[test]
fn an_order_by_column_that_is_not_selected_is_read() {
    let p = Pipeline::from_sql([
        ("d.a", "SELECT id, day, note, spare FROM raw.t"),
        (
            "d.b",
            "SELECT id FROM d.a AS a ORDER BY a.day, note LIMIT 10",
        ),
        (
            "d.c",
            "SELECT id AS note FROM d.a UNION ALL SELECT id FROM d.a ORDER BY note",
        ),
    ]);
    // `note` names the output column of `d.c` and the input column of `d.b`
    assert_eq!(p.dead_columns()["d.a"], ["spare"]);

    let read = p.columns_read([
        "SELECT id FROM d.a ORDER BY spare",
        "SELECT * FROM d.a",
        "SELECT nowhere FROM d.a",
        "CALL d.refresh()",
    ]);
    let names = |i: usize| -> Option<Vec<&str>> {
        let columns = read[i].as_ref()?;
        Some(columns.iter().map(|c| c.column.as_str()).collect())
    };
    assert_eq!(names(0), Some(vec!["id", "spare"]));
    assert_eq!(names(1), Some(vec!["day", "id", "note", "spare"]));
    assert_eq!((names(2), names(3)), (None, None));
}

#[test]
fn unknown_star_withholds_dead_columns() {
    let f = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/a.sqlx",
            "config { type: \"table\" }\nSELECT * FROM ext.unknown_table",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nSELECT x FROM ${ref(\"a\")}",
        ),
    ]);
    let p = load_from_files(&f, None).unwrap();
    assert_eq!(p.output_columns("p.d.a"), ["*"]);
    let star = &p.explain_lineage()[&ColumnRef::new("p.d.a", "*")];
    assert_eq!(star.reason.as_deref(), Some("unexpanded_star"));
    assert!(p
        .all_diagnostics()
        .iter()
        .any(|d| d.code == "unexpanded_star"));
    assert!(p
        .all_diagnostics()
        .iter()
        .any(|d| d.code == "external_tables"));
    let trace = p.trace_column(&ColumnRef::new("p.d.b", "x"));
    assert!(!trace.complete());
    assert!(p.dead_columns().is_empty());
    assert!(!p.completeness().view("lineage"));
}

#[test]
fn local_partial_source_columns_survive_wildcards_across_models() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("columns.yaml");
    std::fs::write(
        &path,
        "partner.shared.orders: [order_id, order_date, '*']\n",
    )
    .unwrap();
    let columns = loader::read_source_schema(&path).unwrap();
    let project = files(&[
        ("staging.sql", "SELECT * FROM `partner.shared.orders`"),
        ("bridge.sql", "SELECT s.* FROM staging AS s"),
        (
            "report.sql",
            "SELECT b.order_id, b.other_column FROM bridge AS b",
        ),
    ]);
    let pipeline = load_from_files(&project, Some(columns)).unwrap();
    assert_eq!(
        pipeline.output_columns("bridge"),
        ["order_id", "order_date", "*"]
    );
    let order_id = pipeline.trace_column(&ColumnRef::new("report", "order_id"));
    assert!(order_id.complete(), "{order_id:?}");
    assert_eq!(
        order_id.sources,
        BTreeSet::from([ColumnRef::new("partner.shared.orders", "order_id")])
    );
    assert!(!pipeline
        .trace_column(&ColumnRef::new("report", "other_column"))
        .complete());
    assert_eq!(
        pipeline.explain_lineage()[&ColumnRef::new("staging", "*")]
            .reason
            .as_deref(),
        Some("unexpanded_star")
    );
    assert!(!pipeline
        .all_diagnostics()
        .iter()
        .any(|d| d.code == "external_tables"));

    let draft = pipeline
        .trace_sql("SELECT b.order_date FROM bridge AS b")
        .unwrap();
    let column = &draft.traced.columns[0];
    assert_eq!(column.unknown, None);
    assert_eq!(
        column.sources,
        BTreeSet::from([ColumnRef::new("bridge", "order_date")])
    );
}

#[test]
fn partial_source_columns_do_not_settle_join_ambiguity_or_column_positions() {
    let pipeline = load_from_files(
        &files(&[("placeholder.sql", "SELECT 1")]),
        Some(schema(&[
            ("partner.shared.orders", &["order_id", "*"]),
            ("partner.shared.rates", &["rate", "*"]),
        ])),
    )
    .unwrap();
    let join = pipeline
        .trace_sql(
            "SELECT order_id, o.order_id AS qualified
         FROM `partner.shared.orders` o CROSS JOIN `partner.shared.rates` r",
        )
        .unwrap();
    assert_eq!(
        join.traced.columns[0].unknown.as_deref(),
        Some("ambiguous_column")
    );
    assert_eq!(join.traced.columns[1].unknown, None);
    assert_eq!(
        join.traced.columns[1].sources,
        BTreeSet::from([ColumnRef::new("partner.shared.orders", "order_id")])
    );

    let using = pipeline
        .trace_sql(
            "SELECT order_id FROM `partner.shared.rates` r
             LEFT JOIN `partner.shared.orders` o USING (order_id)",
        )
        .unwrap();
    let key = &using.traced.columns[0];
    assert_eq!(key.unknown.as_deref(), Some("unexpanded_star"));
    assert_eq!(
        key.sources,
        BTreeSet::from([ColumnRef::new("partner.shared.rates", "order_id")])
    );

    let set = pipeline
        .trace_sql("SELECT 0 AS out_id UNION ALL SELECT * FROM `partner.shared.orders`")
        .unwrap();
    let first = &set.traced.columns[0];
    assert_eq!(first.unknown.as_deref(), Some("unexpanded_star"));
    assert!(first.sources.is_empty());
}

#[test]
fn partial_set_branches_retain_filter_reads_and_uncertain_impact() {
    let pipeline = load_from_files(
        &files(&[("placeholder.sql", "SELECT 1")]),
        Some(schema(&[
            ("orders", &["id", "*"]),
            ("blocklist", &["excluded"]),
        ])),
    )
    .unwrap();
    let excluded = ColumnRef::new("blocklist", "excluded");
    let except = pipeline
        .trace_sql("SELECT * FROM orders EXCEPT DISTINCT SELECT excluded FROM blocklist")
        .unwrap()
        .traced;
    assert!(except.conditions.contains(&excluded));
    assert!(!except.columns[0].sources.contains(&excluded));

    let union = pipeline
        .trace_sql("SELECT * FROM orders UNION ALL SELECT excluded FROM blocklist")
        .unwrap()
        .traced;
    assert!(union.consumed.contains(&excluded));
    assert!(union.star_branch_tables.contains("blocklist"));
    assert!(union.star_branch_tables.contains("orders"));
    assert!(!union.columns[0].sources.contains(&excluded));
    assert_eq!(union.columns[0].unknown.as_deref(), Some("unexpanded_star"));
}

#[test]
fn time_limit_falls_back_to_table_level() {
    let f = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/a.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS x, 2 AS y",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nSELECT x FROM ${ref(\"a\")}",
        ),
    ]);
    let options = LoadOptions {
        limits: Some(LineageLimits {
            per_model_secs: 1e-9,
            total_secs: 0.0,
        }),
        ..LoadOptions::default()
    };
    let p = kumosql_pipeline::loader::load_from_files_with(&f, &options).unwrap();
    let record = &p.explain_lineage()[&ColumnRef::new("p.d.b", "x")];
    assert_eq!(record.reason.as_deref(), Some("lineage_skipped"));
    assert!(p
        .all_diagnostics()
        .iter()
        .any(|d| d.code == "lineage_skipped"));
    // the edges stay
    assert_eq!(p.upstream()["p.d.b"], BTreeSet::from(["p.d.a".to_string()]));
    let impact = assess_change(&p, ChangeKind::DropColumn, "p.d.a", Some("x"), &[]).unwrap();
    assert!(
        impact
            .unknown
            .iter()
            .any(|u| u.model == "p.d.b" && u.reason == "lineage_skipped"),
        "{impact:?}"
    );
    assert_eq!(impact.safe_to_delete, "unknown");
}

#[test]
fn cycles_never_loop() {
    let f = files(&[
        ("a.sql", "SELECT x FROM b"),
        ("b.sql", "SELECT x FROM c"),
        ("c.sql", "SELECT x FROM a"),
        ("d.sql", "SELECT 1 AS x"),
    ]);
    let p = load_from_files(&f, None).unwrap();
    assert_eq!(p.cyclic_models(), ["a", "b", "c"]);
    assert_eq!(p.topological_order()[0], "d");
    assert_eq!(p.topological_order().len(), 4);
    let graph = build_query_graph(&p, &[], &GraphOptions::default());
    assert_eq!(
        graph.cycles,
        vec![vec!["a".to_string(), "b".into(), "c".into()]]
    );
    let trace = p.trace_column(&ColumnRef::new("a", "x"));
    assert!(trace.upstream.len() <= 3);
    assert!(!p.completeness().view("graph"));
}

#[test]
fn draft_queries_are_traced_against_the_project() {
    let p = project();
    let draft = p
        .trace_sql("SELECT u.user_id, COUNT(*) AS n FROM p.d.unioned AS u GROUP BY 1")
        .unwrap();
    let column = draft
        .traced
        .columns
        .iter()
        .find(|c| c.name == "user_id")
        .unwrap();
    assert_eq!(
        column.sources,
        BTreeSet::from([ColumnRef::new("p.d.unioned", "user_id")])
    );
    assert!(p.trace_sql("SELECT FROM").is_err());
}

/// A table whose `CREATE TABLE` lists its columns, filled by a `MERGE` (or `INSERT`) that writes
/// only some of them, is a table with known columns: a `SELECT *` over it, and over anything
/// that reads it with a `*`, expands to all of them.
fn declared_table(fill: &str) -> Pipeline {
    let declared: Vec<String> = (0..104).map(|i| format!("c{i:03}")).collect();
    let written = &declared[..53];
    let ddl = declared
        .iter()
        .map(|c| format!("{c} STRING"))
        .collect::<Vec<_>>()
        .join(", ");
    let list = written.join(", ");
    let fill = match fill {
        "merge" => format!(
            "MERGE ${{self()}} t USING ${{ref(\"events\")}} s ON t.c000 = s.c000\nWHEN NOT MATCHED THEN INSERT ({list}) VALUES ({})",
            written.iter().map(|c| format!("s.{c}")).collect::<Vec<_>>().join(", ")
        ),
        "insert" => format!("INSERT INTO ${{self()}} ({list}) SELECT {list} FROM ${{ref(\"events\")}}"),
        _ => String::new(),
    };
    let base = format!(
        "config {{ type: \"operations\", hasOutput: true }}\nCREATE TABLE IF NOT EXISTS ${{self()}} ({ddl});\n{fill}"
    );
    let f = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/src.sqlx",
            r#"config { type: "declaration", schema: "raw", name: "events" }"#,
        ),
        ("definitions/base.sqlx", &base),
        (
            "definitions/mid.sqlx",
            "config { type: \"table\" }\nSELECT * FROM ${ref(\"base\")}",
        ),
        (
            "definitions/top.sqlx",
            "config { type: \"table\" }\nSELECT * EXCEPT (c103) FROM ${ref(\"mid\")}",
        ),
    ]);
    let cols: Vec<&str> = written.iter().map(String::as_str).collect();
    load_from_files(&f, Some(schema(&[("p.raw.events", &cols)]))).unwrap()
}

#[test]
fn declared_columns_expand_star_through_partial_writes() {
    for fill in ["merge", "insert", "none"] {
        let p = declared_table(fill);
        let expected: Vec<String> = (0..104).map(|i| format!("c{i:03}")).collect();
        assert_eq!(p.output_columns("p.d.base"), expected, "{fill}");
        assert_eq!(p.output_columns("p.d.mid"), expected, "{fill}");
        assert_eq!(p.output_columns("p.d.top"), expected[..103], "{fill}");
        assert!(
            !p.all_diagnostics()
                .iter()
                .any(|d| d.code == "unexpanded_star"),
            "{fill}: {:?}",
            p.all_diagnostics()
        );
        let unwritten = &p.explain_lineage()[&ColumnRef::new("p.d.base", "c060")];
        assert_eq!(unwritten.status, LineageStatus::Unknown, "{fill}");
        assert_eq!(unwritten.reason.as_deref(), Some("not_written"), "{fill}");
        // every hop is still traced column by column
        assert_eq!(sources(&p, "p.d.top", "c060"), ["p.d.mid.c060"], "{fill}");
        assert_eq!(sources(&p, "p.d.mid", "c060"), ["p.d.base.c060"], "{fill}");
        if fill != "none" {
            let written = &p.explain_lineage()[&ColumnRef::new("p.d.base", "c010")];
            assert_eq!(written.status, LineageStatus::Traced, "{fill}");
            assert_eq!(
                sources(&p, "p.d.base", "c010"),
                ["p.raw.events.c010"],
                "{fill}"
            );
        }
    }
}

#[test]
fn nested_unknown_star_does_not_claim_readers_go_opaque() {
    let f = files(&[
        ("workflow_settings.yaml", SETTINGS),
        (
            "definitions/a.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id, ARRAY(SELECT * FROM ext.r) AS arr",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\" }\nSELECT * FROM ${ref(\"a\")}",
        ),
    ]);
    let p = load_from_files(&f, None).unwrap();
    assert_eq!(p.output_columns("p.d.b"), ["id", "arr"]);
    let star = p
        .all_diagnostics()
        .into_iter()
        .find(|d| d.code == "unexpanded_star")
        .expect("the nested star is still reported");
    assert!(
        !star.message.contains("treat it as opaque"),
        "{}",
        star.message
    );
}
