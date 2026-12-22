//! Existing aggregate models as the baseline of a cube plan: reading a model's query as a cube,
//! selecting models of a project, and the plan as reuse, extend and new.

use std::path::Path;

use kumosql_analysis::cube_existing::{
    existing_cube_from_sql, read_existing_cubes, ExistingSelector, NameContext,
};
use kumosql_analysis::cube_plan::{
    plan_cubes_against, CubeDelta, CubePlan, CubePlanRequest, CubeSpec, CUBE_PLAN_REQUEST,
};
use kumosql_pipeline::load_sqlx_project;
use serde_json::{json, Value};

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn left_stores() -> Value {
    json!({"dim": "stores", "kind": "left", "on": [{"fact": "store_id", "dim": "store_id"}]})
}

fn output(id: &str, group_by: Value, filters: Value, measures: Value) -> CubeSpec {
    serde_json::from_value(json!({
        "id": id, "fact": "sales", "joins": [left_stores()], "group_by": group_by,
        "filters": filters, "measures": measures
    }))
    .unwrap()
}

fn sum_amount(name: &str) -> Value {
    json!({"name": name, "agg": "sum", "column": "sales.amount"})
}

fn request(outputs: Vec<CubeSpec>) -> CubePlanRequest {
    serde_json::from_value(json!({
        "request": CUBE_PLAN_REQUEST,
        "tables": [
            {"name": "sales", "rows": 1000000, "distinct": {"store_id": 500, "channel": 3, "customer_id": 50000}},
            {"name": "stores", "rows": 500, "key": ["store_id"], "distinct": {"region": 5, "subregion": 25}}
        ],
        "outputs": outputs,
    }))
    .unwrap()
}

const WORKFLOW: &str = "defaultProject: proj\ndefaultDataset: mart\n";
const DECLARATIONS: [(&str, &str); 2] = [
    (
        "definitions/raw_sales.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"sales\" }\n",
    ),
    (
        "definitions/raw_stores.sqlx",
        "config { type: \"declaration\", schema: \"raw\", name: \"stores\" }\n",
    ),
];

/// A project with aggregate models in schema `agg`, one tagged elsewhere and a reader.
fn project(dir: &Path) {
    write(dir, "workflow_settings.yaml", WORKFLOW);
    for (path, text) in DECLARATIONS {
        write(dir, path, text);
    }
    write(
        dir,
        "definitions/agg/sales_by_subregion.sqlx",
        "config { type: \"table\", schema: \"agg\" }\n\
         SELECT s.region AS region_name, s.subregion, SUM(f.amount) AS net_sales, COUNT(*) AS n\n\
         FROM ${ref(\"raw\", \"sales\")} AS f\n\
         LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON f.store_id = s.store_id\n\
         WHERE f.amount IS NOT NULL\n\
         GROUP BY 1, 2\n",
    );
    write(
        dir,
        "definitions/agg/sales_positive.sqlx",
        "config { type: \"table\", schema: \"agg\", tags: [\"shared_cube\"] }\n\
         SELECT s.region, SUM(f.amount) AS net_sales\n\
         FROM ${ref(\"raw\", \"sales\")} AS f\n\
         LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON f.store_id = s.store_id\n\
         WHERE f.amount > 0\n\
         GROUP BY s.region\n",
    );
    write(
        dir,
        "definitions/reports/region_report.sqlx",
        "config { type: \"table\", schema: \"reports\" }\n\
         SELECT region_name, SUM(net_sales) AS total FROM ${ref(\"agg\", \"sales_by_subregion\")} GROUP BY region_name\n",
    );
    write(
        dir,
        "definitions/agg/having_cube.sqlx",
        "config { type: \"table\", schema: \"agg\" }\n\
         SELECT s.region, SUM(f.amount) AS net_sales\n\
         FROM ${ref(\"raw\", \"sales\")} AS f\n\
         LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON f.store_id = s.store_id\n\
         GROUP BY s.region HAVING SUM(f.amount) > 100\n",
    );
}

fn selector() -> ExistingSelector {
    ExistingSelector {
        schemas: vec!["agg".into()],
        ..ExistingSelector::default()
    }
}

fn plan(outputs: Vec<CubeSpec>, dir: &Path, sel: &ExistingSelector) -> (CubePlan, CubePlanRequest) {
    let request = request(outputs);
    let pipeline = load_sqlx_project(dir, None).unwrap();
    let found = read_existing_cubes(&pipeline, sel, &NameContext::from_request(&request));
    let plan = plan_cubes_against(&request, &found.cubes, &found.unread, &[], true).unwrap();
    (plan, request)
}

fn delta(plan: &CubePlan) -> &CubeDelta {
    plan.delta.as_ref().expect("a delta")
}

#[test]
fn reads_grain_filters_measures_and_physical_columns() {
    let names = NameContext::default();
    let cube = existing_cube_from_sql(
        "m",
        "proj.agg.m",
        "SELECT s.region AS region_name, SUM(f.amount) AS net, COUNT(DISTINCT f.customer_id) AS buyers, \
         AVG(f.amount) AS avg_amount, COUNT(*) AS n FROM `proj.raw.sales` AS f \
         JOIN `proj.raw.stores` s ON s.store_id = f.store_id \
         WHERE f.channel IN ('web', 'app') AND f.amount >= 0 AND 100 > f.qty AND f.refunded IS NULL \
         GROUP BY 1",
        &names,
    )
    .unwrap();
    let spec = serde_json::to_value(&cube.spec).unwrap();
    assert_eq!(spec["fact"], "proj.raw.sales");
    assert_eq!(spec["group_by"], json!(["proj.raw.stores.region"]));
    assert_eq!(spec["table"], "proj.agg.m");
    assert_eq!(
        spec["columns"],
        json!({"proj_raw_stores__region": "region_name"})
    );
    assert_eq!(
        spec["joins"][0],
        json!({"dim": "proj.raw.stores", "on": [{"fact": "store_id", "dim": "store_id"}], "kind": "inner", "every_row_matches": false})
    );
    let measures: Vec<(String, String)> = cube
        .spec
        .measures
        .iter()
        .map(|m| (m.name.clone(), format!("{:?}", m.agg)))
        .collect();
    assert_eq!(
        measures,
        vec![
            ("net".into(), "Sum".into()),
            ("buyers".into(), "CountDistinct".into()),
            ("avg_amount".into(), "Avg".into()),
            ("n".into(), "Count".into())
        ]
    );
    let filters: Vec<(String, String)> = cube
        .spec
        .filters
        .iter()
        .map(|f| (f.column.clone(), format!("{:?}", f.op)))
        .collect();
    assert_eq!(
        filters,
        vec![
            ("proj.raw.sales.channel".into(), "In".into()),
            ("proj.raw.sales.amount".into(), "Ge".into()),
            ("proj.raw.sales.qty".into(), "Lt".into()),
            ("proj.raw.sales.refunded".into(), "IsNull".into()),
        ]
    );
}

#[test]
fn queries_that_are_not_a_cube_are_refused_with_a_code() {
    let names = NameContext::default();
    let code = |sql: &str| existing_cube_from_sql("m", "m", sql, &names).unwrap_err().0;
    let from = "FROM sales AS f JOIN stores AS s ON f.store_id = s.store_id";
    let cases = [
        ("SELECT s.region, SUM(f.amount) AS n {from} WHERE LOWER(s.region) = 'a' GROUP BY s.region", "filter_not_representable"),
        ("SELECT s.region, SUM(f.amount) AS n {from} WHERE f.a = 1 OR f.b = 2 GROUP BY s.region", "filter_not_representable"),
        ("SELECT s.region, SUM(f.amount) AS n {from} WHERE f.a = NULL GROUP BY s.region", "filter_not_representable"),
        ("SELECT s.region, SUM(f.amount) AS n {from} GROUP BY s.region HAVING SUM(f.amount) > 0", "shape_not_representable"),
        ("SELECT DISTINCT s.region, SUM(f.amount) AS n {from} GROUP BY s.region", "shape_not_representable"),
        ("WITH x AS (SELECT 1) SELECT s.region, SUM(f.amount) AS n {from} GROUP BY s.region", "shape_not_representable"),
        ("SELECT s.region, SUM(f.amount) AS n {from} GROUP BY s.region LIMIT 5", "shape_not_representable"),
        ("SELECT * {from}", "shape_not_representable"),
        ("SELECT DATE_TRUNC(f.day, MONTH) AS m, SUM(f.amount) AS n {from} GROUP BY 1", "grain_not_representable"),
        ("SELECT s.region, SUM(f.amount) AS n {from} GROUP BY ROLLUP(s.region)", "grouping_not_representable"),
        ("SELECT s.subregion AS region, SUM(f.amount) AS n {from} GROUP BY region", "grain_not_representable"),
        ("SELECT s.region, SUM(f.amount) AS n {from} GROUP BY s.region, s.subregion", "group_by_not_selected"),
        ("SELECT region, SUM(f.amount) AS n {from} GROUP BY region", "ambiguous_column"),
        ("SELECT s.region, f.day, SUM(f.amount) AS n {from} GROUP BY s.region", "not_an_aggregate"),
        ("SELECT s.region, f.amount AS n {from} GROUP BY s.region, f.amount", "no_measure_read"),
        ("SELECT f.day, SUM(f.amount) AS n FROM sales AS f RIGHT JOIN stores AS s ON f.store_id = s.store_id GROUP BY f.day", "join_not_representable"),
        ("SELECT f.day, SUM(f.amount) AS n FROM sales AS f JOIN stores AS s ON f.store_id > s.store_id GROUP BY f.day", "join_not_representable"),
        ("SELECT f.day, SUM(f.amount) AS n FROM (SELECT * FROM sales) AS f GROUP BY f.day", "fact_not_a_table"),
        ("SELECT s.region FROM", "sql_unparseable"),
    ];
    for (sql, expected) in cases {
        let sql = sql.replace("{from}", from);
        assert_eq!(code(&sql), expected, "{sql}");
    }
}

#[test]
fn group_by_all_does_not_group_by_an_aggregate() {
    let cube = existing_cube_from_sql(
        "m",
        "m",
        "SELECT f.channel, SUM(f.amount) AS net, COUNTIF(f.amount > 1) AS big FROM sales AS f GROUP BY ALL",
        &NameContext::default(),
    )
    .unwrap();
    assert_eq!(cube.spec.group_by.len(), 1);
    assert_eq!(cube.skipped_measures.len(), 1);
}

#[test]
fn unreadable_measures_are_skipped_not_guessed() {
    let names = NameContext::default();
    let cube = existing_cube_from_sql(
        "m",
        "m",
        "SELECT f.channel, SUM(f.amount) AS net, SUM(DISTINCT f.amount) AS d, \
         SUM(f.amount) / COUNT(*) AS ratio, MAX(IF(f.x > 1, f.y, 0)) AS cond, COUNT(*) \
         FROM sales AS f GROUP BY f.channel",
        &names,
    )
    .unwrap();
    assert_eq!(
        cube.spec
            .measures
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        ["net"]
    );
    let skipped: Vec<(&str, &str)> = cube
        .skipped_measures
        .iter()
        .map(|s| (s.column.as_str(), s.reason))
        .collect();
    assert_eq!(
        skipped,
        [
            ("d", "distinct_not_supported"),
            ("ratio", "not_an_aggregate_of_a_column"),
            ("cond", "not_an_aggregate_of_a_column"),
            ("#6", "unnamed"),
        ]
    );
}

#[test]
fn selection_is_by_schema_name_or_tag_and_reports_readers() {
    let dir = tempfile::tempdir().unwrap();
    project(dir.path());
    let pipeline = load_sqlx_project(dir.path(), None).unwrap();
    let names = NameContext::from_request(&request(vec![output(
        "o",
        json!(["stores.region"]),
        json!([]),
        json!([sum_amount("net_sales")]),
    )]));
    let read = |selector: ExistingSelector| {
        let found = read_existing_cubes(&pipeline, &selector, &names);
        let ids: Vec<String> = found.cubes.iter().map(|c| c.spec.id.clone()).collect();
        let unread: Vec<(String, &str)> = found
            .unread
            .iter()
            .map(|u| (u.model.clone(), u.code))
            .collect();
        (ids, unread, found)
    };
    let (ids, unread, found) = read(selector());
    assert_eq!(
        ids,
        ["proj.agg.sales_by_subregion", "proj.agg.sales_positive"]
    );
    assert_eq!(
        unread,
        [(
            "proj.agg.having_cube".to_string(),
            "shape_not_representable"
        )]
    );
    let cube = &found.cubes[0];
    assert_eq!(cube.readers, ["proj.reports.region_report"]);
    assert_eq!(cube.spec.fact, "sales");
    assert_eq!(cube.spec.group_by, ["stores.region", "stores.subregion"]);
    // the name glob, the tag, and nothing at all
    let by_name = read(ExistingSelector {
        names: vec!["sales_by_*".into()],
        ..Default::default()
    });
    assert_eq!(by_name.0, ["proj.agg.sales_by_subregion"]);
    let by_tag = read(ExistingSelector {
        tags: vec!["SHARED_CUBE".into()],
        ..Default::default()
    });
    assert_eq!(by_tag.0, ["proj.agg.sales_positive"]);
    let none = read(ExistingSelector::default());
    assert!(none.0.is_empty() && none.1.is_empty());
}

fn reuse_ids(delta: &CubeDelta) -> Vec<(&str, &str)> {
    delta
        .reuse
        .iter()
        .map(|r| (r.output.as_str(), r.cube.as_str()))
        .collect()
}

#[test]
fn reuse_proof_reads_the_models_own_column_names() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "workflow_settings.yaml", WORKFLOW);
    for (path, text) in DECLARATIONS {
        write(dir.path(), path, text);
    }
    write(
        dir.path(),
        "definitions/agg/sales_by_subregion.sqlx",
        "config { type: \"table\", schema: \"agg\" }\n\
         SELECT s.region AS region_name, s.subregion, SUM(f.amount) AS net_sales, COUNT(*) AS n\n\
         FROM ${ref(\"raw\", \"sales\")} AS f\n\
         LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON f.store_id = s.store_id\n\
         GROUP BY 1, 2\n",
    );
    let outputs = vec![
        output(
            "net_by_region",
            json!(["stores.region"]),
            json!([]),
            json!([sum_amount("net_sales"), {"name": "orders", "agg": "count"}]),
        ),
        output(
            "net_by_subregion",
            json!(["stores.region", "stores.subregion"]),
            json!([]),
            json!([sum_amount("net_sales")]),
        ),
    ];
    let (plan, _) = plan(outputs, dir.path(), &selector());
    let d = delta(&plan);
    assert_eq!(
        reuse_ids(d),
        [
            ("net_by_region", "proj.agg.sales_by_subregion"),
            ("net_by_subregion", "proj.agg.sales_by_subregion")
        ]
    );
    let proof = &d.reuse[0].proof;
    for part in [
        "(SELECT n, net_sales, region_name AS stores__region, subregion AS stores__subregion FROM `proj.agg.sales_by_subregion`)",
        "SUM(a.net_sales) AS net_sales",
        "SUM(a.n) AS orders",
        "GROUP BY a.stores__region",
    ] {
        assert!(proof.sql.contains(part), "{part}\n{}", proof.sql);
    }
    assert!(d.extend.is_empty() && d.new.is_empty());
    // the plan reads the cube and builds nothing
    assert!(plan.intermediates.is_empty());
    assert!(plan
        .outputs
        .iter()
        .all(|o| o.source == "proj.agg.sales_by_subregion"));
    assert_eq!(plan.existing[0].serves.len(), 2);
    assert!(d.reuse[0].cost < d.reuse[0].naive_cost);
    // deterministic
    let again = plan_again(&plan, dir.path());
    assert_eq!(
        serde_json::to_string(&again).unwrap(),
        serde_json::to_string(&plan).unwrap()
    );
}

fn plan_again(first: &CubePlan, dir: &Path) -> CubePlan {
    let outputs: Vec<CubeSpec> = first
        .outputs
        .iter()
        .map(|o| match o.id.as_str() {
            "net_by_region" => output(
                "net_by_region",
                json!(["stores.region"]),
                json!([]),
                json!([sum_amount("net_sales"), {"name": "orders", "agg": "count"}]),
            ),
            _ => output(
                "net_by_subregion",
                json!(["stores.region", "stores.subregion"]),
                json!([]),
                json!([sum_amount("net_sales")]),
            ),
        })
        .collect();
    plan(outputs, dir, &selector()).0
}

/// Three cubes (one with a stricter filter, one with only an `AVG`) and a reader of the first.
fn cubes_project(dir: &Path) {
    write(dir, "workflow_settings.yaml", WORKFLOW);
    for (path, text) in DECLARATIONS {
        write(dir, path, text);
    }
    let model = |name: &str, select: &str, tail: &str| {
        write(
            dir,
            &format!("definitions/agg/{name}.sqlx"),
            &format!(
                "config {{ type: \"table\", schema: \"agg\" }}\n{select}\n\
                 FROM ${{ref(\"raw\", \"sales\")}} AS f\n\
                 LEFT JOIN ${{ref(\"raw\", \"stores\")}} AS s ON f.store_id = s.store_id\n{tail}\n"
            ),
        );
    };
    model(
        "sales_by_subregion",
        "SELECT s.region AS region_name, s.subregion, SUM(f.amount) AS net_sales, COUNT(*) AS n",
        "GROUP BY 1, 2",
    );
    model(
        "sales_positive",
        "SELECT s.region, SUM(f.amount) AS net_sales",
        "WHERE f.amount > 0 GROUP BY s.region",
    );
    model(
        "avg_by_region",
        "SELECT s.region, AVG(f.amount) AS avg_amount",
        "GROUP BY s.region",
    );
    write(
        dir,
        "definitions/reports/region_report.sqlx",
        "config { type: \"table\", schema: \"reports\" }\n\
         SELECT region_name, SUM(net_sales) AS total FROM ${ref(\"agg\", \"sales_by_subregion\")} GROUP BY region_name\n",
    );
}

fn run(outputs: Vec<CubeSpec>, names: &[&str]) -> CubePlan {
    let dir = tempfile::tempdir().unwrap();
    cubes_project(dir.path());
    let sel = ExistingSelector {
        names: names.iter().map(|n| n.to_string()).collect(),
        ..Default::default()
    };
    plan(outputs, dir.path(), &sel).0
}

fn by_region(id: &str, filters: Value, measures: Value) -> CubeSpec {
    output(id, json!(["stores.region"]), filters, measures)
}

#[test]
fn a_filter_on_a_grain_column_is_answered_by_the_cube() {
    let plan = run(
        vec![by_region(
            "north",
            json!([{"column": "stores.region", "op": "=", "value": "north"}]),
            json!([sum_amount("net_sales")]),
        )],
        &["sales_by_subregion"],
    );
    let d = delta(&plan);
    assert_eq!(reuse_ids(d), [("north", "proj.agg.sales_by_subregion")]);
    assert!(d.reuse[0]
        .proof
        .sql
        .contains("WHERE a.stores__region = 'north'"));
}

#[test]
fn a_filter_the_cube_grain_cannot_express_is_not_reuse_but_extends_it() {
    let plan = run(
        vec![by_region(
            "web_by_region",
            json!([{"column": "sales.channel", "op": "=", "value": "web"}]),
            json!([sum_amount("net_sales")]),
        )],
        &["sales_by_subregion"],
    );
    let d = delta(&plan);
    assert!(d.reuse.is_empty());
    assert!(d.new.is_empty());
    let e = &d.extend[0];
    assert_eq!(e.cube, "proj.agg.sales_by_subregion");
    assert_eq!(e.adds.grain_columns, ["sales.channel"]);
    assert!(e.adds.measures.is_empty());
    // a new grain column changes the cube's row count: every reader is affected
    assert_eq!(e.impact.kind, "row_count_changes");
    assert!(e.impact.rows_after > e.impact.rows_before);
    assert_eq!(
        e.impact
            .readers
            .iter()
            .map(|r| (r.model.as_str(), r.effect))
            .collect::<Vec<_>>(),
        [("proj.reports.region_report", "row_count_changes")]
    );
    assert_eq!(e.serves[0].output, "web_by_region");
    let sql = &e.serves[0].proof.sql;
    assert!(sql.contains("WHERE a.sales__channel = 'web'"), "{sql}");
    assert!(e.extended.group_by.contains(&"sales.channel".to_string()));
    // the plan reads the extended cube
    assert_eq!(plan.outputs[0].source, "proj.agg.sales_by_subregion");
    assert!(plan.intermediates.is_empty());
}

#[test]
fn count_distinct_over_a_column_outside_the_grain_is_not_reuse() {
    let plan = run(
        vec![by_region(
            "buyers",
            json!([]),
            json!([{"name": "buyers", "agg": "count_distinct", "column": "sales.customer_id"}]),
        )],
        &["sales_by_subregion"],
    );
    let d = delta(&plan);
    assert!(d.reuse.is_empty());
    assert_eq!(d.extend[0].adds.grain_columns, ["sales.customer_id"]);
    assert_eq!(d.extend[0].impact.kind, "row_count_changes");
}

#[test]
fn an_average_over_a_coarser_grain_is_not_reuse_and_needs_sum_and_count() {
    let global = output(
        "overall_avg",
        json!([]),
        json!([]),
        json!([{"name": "avg_amount", "agg": "avg", "column": "sales.amount"}]),
    );
    let plan = run(vec![global], &["avg_by_region"]);
    let d = delta(&plan);
    assert!(d.reuse.is_empty(), "{:?}", d.reuse);
    let e = &d.extend[0];
    assert!(e.adds.grain_columns.is_empty());
    let added: Vec<(String, String)> = e
        .adds
        .measures
        .iter()
        .map(|m| (m.name.clone(), format!("{:?}", m.agg)))
        .collect();
    assert_eq!(
        added,
        [
            ("sum_sales__amount".to_string(), "Sum".to_string()),
            ("count_sales__amount".to_string(), "Count".to_string())
        ]
    );
    // measure columns are additive
    assert_eq!(e.impact.kind, "additive");
    assert_eq!(e.impact.rows_before, e.impact.rows_after);
    let sql = &e.serves[0].proof.sql;
    assert!(
        sql.contains("SUM(a.sum_sales__amount) / NULLIF(SUM(a.count_sales__amount), 0)"),
        "{sql}"
    );
    // the same average at the cube's own grain is a copy: reuse
    let same = run(
        vec![by_region(
            "region_avg",
            json!([]),
            json!([{"name": "avg_amount", "agg": "avg", "column": "sales.amount"}]),
        )],
        &["avg_by_region"],
    );
    assert_eq!(
        reuse_ids(delta(&same)),
        [("region_avg", "proj.agg.avg_by_region")]
    );
}

#[test]
fn a_cube_with_a_stricter_filter_is_neither_reuse_nor_extended() {
    let plan = run(
        vec![by_region(
            "all_net",
            json!([]),
            json!([sum_amount("net_sales")]),
        )],
        &["sales_positive"],
    );
    let d = delta(&plan);
    assert!(d.reuse.is_empty() && d.extend.is_empty());
    let n = &d.new[0];
    assert_eq!(n.output, "all_net");
    assert_eq!(n.source, "base");
    assert_eq!(n.considered.len(), 1);
    let c = &n.considered[0];
    assert!(c.reuse.contains("filter on sales.amount"), "{}", c.reuse);
    assert!(c.extend.contains("cannot widen"), "{}", c.extend);
}

#[test]
fn a_new_measure_is_additive_and_lists_the_readers() {
    let plan = run(
        vec![by_region(
            "peak",
            json!([]),
            json!([{"name": "peak", "agg": "max", "column": "sales.amount"}]),
        )],
        &["sales_by_subregion"],
    );
    let e = &delta(&plan).extend[0];
    assert!(e.adds.grain_columns.is_empty());
    assert_eq!(e.adds.measures[0].name, "max_sales__amount");
    assert_eq!(e.impact.kind, "additive");
    assert_eq!(e.impact.readers[0].effect, "additive");
    assert!(e.rebuild_cost > 0.0);
    assert!(e
        .extended_sql
        .contains("MAX(f.amount) AS max_sales__amount"));
}

#[test]
fn reuse_extend_and_new_are_separate_and_in_a_stable_order() {
    let outputs = vec![
        by_region(
            "z_new",
            json!([]),
            json!([{"name": "x", "agg": "sum", "column": "sales.qty"}]),
        ),
        by_region("a_reuse", json!([]), json!([sum_amount("net_sales")])),
        by_region(
            "m_extend",
            json!([]),
            json!([{"name": "peak", "agg": "max", "column": "sales.amount"}]),
        ),
    ];
    let plan = run(outputs, &["sales_by_subregion"]);
    let d = delta(&plan);
    assert_eq!(reuse_ids(d), [("a_reuse", "proj.agg.sales_by_subregion")]);
    assert_eq!(d.extend.len(), 1);
    // z_new asks for a SUM of a column the cube lacks: extendable too, so only the extend entry
    // lists both outputs, in request order
    let served: Vec<&str> = d.extend[0]
        .serves
        .iter()
        .map(|p| p.output.as_str())
        .collect();
    assert_eq!(served, ["z_new", "m_extend"]);
    assert!(d.new.is_empty());
}

#[test]
fn an_output_on_another_fact_is_new() {
    let mut other = by_region("returns", json!([]), json!([sum_amount("net_sales")]));
    other.fact = "refunds".into();
    other.joins.clear();
    other.group_by.clear();
    other.measures[0].column = Some("refunds.amount".into());
    let plan = run(vec![other], &["sales_by_subregion"]);
    let d = delta(&plan);
    assert!(d.reuse.is_empty() && d.extend.is_empty());
    assert_eq!(d.new[0].output, "returns");
    assert!(d.new[0].considered.is_empty());
}

#[test]
fn without_existing_cubes_there_is_no_delta_and_the_plan_is_unchanged() {
    let request = request(vec![by_region(
        "north",
        json!([]),
        json!([sum_amount("net_sales")]),
    )]);
    let plain = plan_cubes_against(&request, &[], &[], &[], false).unwrap();
    assert!(plain.delta.is_none());
    assert_eq!(
        serde_json::to_value(&plain).unwrap(),
        serde_json::to_value(kumosql_analysis::cube_plan::plan_cubes(&request).unwrap()).unwrap()
    );
}

#[test]
fn cubes_a_request_declares_are_reused_too() {
    let mut request = request(vec![by_region(
        "north",
        json!([]),
        json!([sum_amount("net_sales")]),
    )]);
    request.existing.push(
        serde_json::from_value(json!({
            "id": "fine", "fact": "sales", "joins": [left_stores()],
            "group_by": ["stores.region", "stores.subregion"],
            "measures": [sum_amount("net_sales")]
        }))
        .unwrap(),
    );
    let plan = plan_cubes_against(&request, &[], &[], &[], false).unwrap();
    assert_eq!(reuse_ids(delta(&plan)), [("north", "fine")]);
}

#[test]
fn a_bare_table_name_shared_by_two_tables_does_not_match_either() {
    let dir = tempfile::tempdir().unwrap();
    cubes_project(dir.path());
    write(
        dir.path(),
        "definitions/archive_sales.sqlx",
        "config { type: \"declaration\", schema: \"archive\", name: \"sales\" }\n",
    );
    let sel = ExistingSelector {
        names: vec!["sales_by_subregion".into()],
        ..Default::default()
    };
    let (plan, _) = plan(
        vec![by_region(
            "north",
            json!([]),
            json!([sum_amount("net_sales")]),
        )],
        dir.path(),
        &sel,
    );
    let d = delta(&plan);
    // the cube reads proj.raw.sales: the request's `sales` could be either table
    assert!(d.reuse.is_empty() && d.extend.is_empty());
    assert_eq!(d.existing_cubes[0].spec.fact, "proj.raw.sales");
    assert!(d.new[0].considered.is_empty());
}

#[test]
fn tables_that_need_not_equal_their_query_are_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "workflow_settings.yaml", WORKFLOW);
    for (path, text) in DECLARATIONS {
        write(dir.path(), path, text);
    }
    let query = "SELECT s.region AS region_name, SUM(f.amount) AS net_sales\n\
         FROM ${ref(\"raw\", \"sales\")} AS f\n\
         LEFT JOIN ${ref(\"raw\", \"stores\")} AS s ON f.store_id = s.store_id\n\
         GROUP BY 1\n";
    let models = [
        (
            "kept_incremental",
            "type: \"incremental\", uniqueKey: [\"region_name\"]",
            "",
        ),
        (
            "kept_post_ops",
            "type: \"table\"",
            "post_operations { DELETE FROM ${self()} WHERE region_name = 'x' }\n",
        ),
        (
            "kept_pre_ops",
            "type: \"table\"",
            "pre_operations { DECLARE x INT64 DEFAULT 1 }\n",
        ),
        ("kept_computed", "type: dataset_type", ""),
        ("kept_plain", "type: \"table\"", ""),
    ];
    for (name, config, extra) in models {
        write(
            dir.path(),
            &format!("definitions/agg/{name}.sqlx"),
            &format!("config {{ {config}, schema: \"agg\" }}\n{extra}{query}"),
        );
    }
    let outputs = vec![output(
        "net_by_region",
        json!(["stores.region"]),
        json!([]),
        json!([sum_amount("net_sales")]),
    )];
    let (plan, _) = plan(outputs, dir.path(), &selector());
    let d = delta(&plan);
    // only the plain table answers the consumer
    assert_eq!(reuse_ids(d), [("net_by_region", "proj.agg.kept_plain")]);
    let codes: Vec<(&str, &str)> = d
        .unread
        .iter()
        .map(|u| (u.model.as_str(), u.code))
        .collect();
    for (model, code) in [
        ("kept_incremental", "incremental_table"),
        ("kept_post_ops", "has_operations"),
        ("kept_pre_ops", "has_operations"),
        ("kept_computed", "unknown_kind"),
    ] {
        assert!(
            codes.iter().any(|(m, c)| m.ends_with(model) && *c == code),
            "{model} {code}: {codes:?}"
        );
    }
    assert!(d.extend.iter().all(|e| e.cube == "proj.agg.kept_plain"));
}
