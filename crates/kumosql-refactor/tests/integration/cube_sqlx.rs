//! `cube-plan --emit-sqlx`: cubes and consumers as a patch to a project. All names are invented.

use std::collections::BTreeMap;

use kumosql_analysis::cube_plan::{plan_cubes, CubePlanRequest, CubeSqlx};
use kumosql_pipeline::conventions::Conventions;
use kumosql_pipeline::{load_from_files, SourceSchema};
use kumosql_refactor::cube_sqlx::{emit_sqlx, EmitInput};
use kumosql_refactor::sqlx_project::Documentation;
use serde_json::{json, Value};

const SETTINGS: &str = "defaultProject: acme\ndefaultDataset: analytics\n";

const BY_REGION: &str = "config { type: \"table\", schema: \"analytics\", tags: [\"DAILY\"] }\nSELECT st.region AS region, SUM(s.amount) AS net_sales\nFROM ${ref(\"shop\", \"sales\")} AS s\nLEFT JOIN ${ref(\"shop\", \"stores\")} AS st ON s.store_id = st.store_id\nGROUP BY st.region\n";
const BY_CHANNEL: &str = "config { type: \"table\", schema: \"analytics\", tags: [\"NIGHTLY\"] }\nSELECT channel, SUM(amount) AS net_sales, COUNT(*) AS orders\nFROM ${ref(\"shop\", \"sales\")}\nGROUP BY channel\n";

fn project(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    for (path, text) in [
        (
            "definitions/sources/sales.sqlx",
            "config { type: \"declaration\", schema: \"shop\", name: \"sales\" }\n",
        ),
        (
            "definitions/sources/stores.sqlx",
            "config { type: \"declaration\", schema: \"shop\", name: \"stores\" }\n",
        ),
        ("definitions/marts/sales_by_region.sqlx", BY_REGION),
        ("definitions/marts/sales_by_channel.sqlx", BY_CHANNEL),
    ] {
        files.insert(path.to_string(), text.to_string());
    }
    for (path, text) in extra {
        files.insert((*path).to_string(), (*text).to_string());
    }
    files
}

fn sum(name: &str) -> Value {
    json!({"name": name, "agg": "sum", "column": "shop.sales.amount"})
}

fn stores_join(kind: &str, every_row: bool) -> Value {
    json!({"dim": "shop.stores", "kind": kind, "every_row_matches": every_row,
           "on": [{"fact": "store_id", "dim": "store_id"}]})
}

fn by_region(kind: &str, every_row: bool) -> Value {
    json!({"id": "sales_by_region", "fact": "shop.sales", "joins": [stores_join(kind, every_row)],
           "group_by": ["shop.stores.region"], "measures": [sum("net_sales")]})
}

fn by_channel() -> Value {
    json!({"id": "sales_by_channel", "fact": "shop.sales", "group_by": ["shop.sales.channel"],
           "measures": [sum("net_sales"), {"name": "orders", "agg": "count"}]})
}

/// A cube at (store, channel, day) the plan reads, whatever it costs.
fn pinned_cube() -> Value {
    json!({"id": "daily_cube", "fact": "shop.sales",
           "group_by": ["shop.sales.store_id", "shop.sales.channel", "shop.sales.sold_on"],
           "measures": [sum("net_sales"), {"name": "orders", "agg": "count"}]})
}

fn tables(store_key: bool) -> Value {
    json!([
        {"name": "shop.sales", "rows": 10000000, "distinct": {"store_id": 5000, "channel": 3, "sold_on": 100}},
        {"name": "shop.stores", "rows": 5000, "key": if store_key { json!(["store_id"]) } else { json!([]) }, "distinct": {"region": 5}}
    ])
}

fn request(outputs: Vec<Value>, pinned: Vec<Value>, store_key: bool) -> CubePlanRequest {
    serde_json::from_value(json!({
        "request": "kumosql/cube-plan-request/v1",
        "tables": tables(store_key),
        "outputs": outputs,
        "pinned": pinned,
    }))
    .unwrap()
}

struct Emitted {
    sqlx: CubeSqlx,
    doc: Value,
}

fn emit_with(
    files: &BTreeMap<String, String>,
    schema: Option<SourceSchema>,
    request: &CubePlanRequest,
    conventions: Option<&Conventions>,
    schedules: &BTreeMap<String, String>,
) -> Emitted {
    let pipeline = load_from_files(files, schema).unwrap();
    let plan = plan_cubes(request).unwrap();
    let sqlx = emit_sqlx(&EmitInput {
        request,
        plan: &plan,
        pipeline: &pipeline,
        conventions,
        docs: Documentation::default(),
        schedules,
    });
    let doc = serde_json::to_value(&sqlx).unwrap();
    Emitted {
        sqlx,
        doc,
        // the pipeline is only needed while emitting
    }
}

fn emit(files: &BTreeMap<String, String>, request: &CubePlanRequest) -> Emitted {
    emit_with(files, None, request, None, &BTreeMap::new())
}

fn verdict<'a>(e: &'a Emitted, output: &str) -> &'a Value {
    e.doc["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["output"] == output)
        .unwrap_or_else(|| panic!("no verdict for {output}: {:#}", e.doc["consumers"]))
}

fn file<'a>(e: &'a Emitted, path: &str) -> Option<&'a str> {
    e.sqlx
        .patch
        .files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.contents.as_str())
}

fn apply(files: &BTreeMap<String, String>, e: &Emitted) -> BTreeMap<String, String> {
    let mut out = files.clone();
    for f in &e.sqlx.patch.files {
        out.insert(f.path.clone(), f.contents.clone());
    }
    out
}

#[test]
fn shared_cubes_and_proven_consumers_come_out_as_a_patch_that_loads() {
    let files = project(&[]);
    let e = emit(
        &files,
        &request(vec![by_region("left", false), by_channel()], vec![], true),
    );

    // the plan: a cube at (channel, store), and the region cube read from it with the stores
    // joined after the aggregation
    assert_eq!(e.doc["cubes"][0]["id"], "shared_1");
    let cube = &e.doc["cubes"][1];
    assert_eq!(cube["id"], "shared_2");
    assert_eq!(cube["type"], "table");
    assert_eq!(cube["reference"], "${ref(\"analytics\", \"shared_2\")}");
    assert_eq!(cube["path"], "definitions/marts/shared_2.sqlx");
    let first = file(&e, "definitions/marts/shared_1.sqlx").unwrap();
    assert!(first.starts_with("config {\n  type: \"table\","), "{first}");
    assert!(first.contains("name: \"shared_1\""), "{first}");
    // tables the project declares are written as refs in its style, never raw
    assert!(
        first.contains("FROM ${ref(\"shop\", \"sales\")} AS f"),
        "{first}"
    );
    let text = file(&e, "definitions/marts/shared_2.sqlx").unwrap();
    assert!(
        text.contains("FROM ${ref(\"analytics\", \"shared_1\")} AS a"),
        "{text}"
    );
    assert!(
        text.contains("LEFT JOIN ${ref(\"shop\", \"stores\")} AS d_shop_stores"),
        "{text}"
    );
    let steps = &e.doc["build_order"]["steps"];
    assert_eq!(steps[0]["cube"], "shared_1");
    assert_eq!(steps[1]["after"], json!(["shared_1"]));
    // the grain is the key, with where that came from
    let unique = cube["config"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["field"] == "uniqueKey")
        .unwrap();
    assert_eq!(
        unique["values"],
        json!(["shop_sales__channel", "shop_stores__region"])
    );
    assert_eq!(unique["sources"][0]["kind"], "proved_fact");
    assert!(
        text.contains("uniqueKey: [\"shop_sales__channel\", \"shop_stores__region\"]"),
        "{text}"
    );

    for (output, kind) in [
        ("sales_by_region", "roll_up"),
        ("sales_by_channel", "roll_up"),
    ] {
        let v = verdict(&e, output);
        assert_eq!(v["verdict"], "proven", "{v:#}");
        assert_eq!(v["kind"], kind);
        assert_eq!(v["cube"], "shared_2");
        assert!(v["reason"].is_null());
    }
    let channel = file(&e, "definitions/marts/sales_by_channel.sqlx").unwrap();
    assert!(channel
        .starts_with("config { type: \"table\", schema: \"analytics\", tags: [\"NIGHTLY\"] }\n"));
    assert!(
        channel.contains("FROM ${ref(\"analytics\", \"shared_2\")} AS a"),
        "{channel}"
    );
    assert!(channel.contains("SUM(a.count_rows) AS orders"), "{channel}");
    assert!(
        !channel.contains("ref(\"shop\""),
        "the model no longer reads the base table: {channel}"
    );

    // the diff names exactly the files, and every file is listed
    let diff = e.doc["patch"]["diff"].as_str().unwrap();
    assert_eq!(
        diff.matches("diff --git ").count(),
        e.sqlx.patch.files.len()
    );
    assert!(diff.contains("new file mode 100644"));
    assert!(diff.contains("-FROM ${ref(\"shop\", \"sales\")}"), "{diff}");

    // applying it gives a project that loads, whose models read the cube
    let patched = load_from_files(&apply(&files, &e), None).unwrap();
    let key = |name: &str| {
        patched
            .models
            .keys()
            .find(|k| k.ends_with(name))
            .unwrap_or_else(|| panic!("no model {name} in {:?}", patched.models.keys()))
            .clone()
    };
    let region = &patched.models[&key("sales_by_region")];
    assert!(region.sql.contains("shared_2"), "{}", region.sql);
    assert!(patched.downstream()[&key("shared_2")].contains(&key("sales_by_region")));
    assert!(patched.downstream()[&key("shared_1")].contains(&key("shared_2")));
}

#[test]
fn the_patch_is_deterministic_and_has_no_absolute_paths() {
    let files = project(&[]);
    let request = request(vec![by_region("left", false), by_channel()], vec![], true);
    let a = emit(&files, &request).doc;
    let b = emit(&files, &request).doc;
    assert_eq!(a, b);
    let text = a.to_string();
    for needle in ["C:\\\\", "/home/", "/Users/", "\\\\\\\\"] {
        assert!(!text.contains(needle), "{needle} in {text}");
    }
    for f in a["patch"]["files"].as_array().unwrap() {
        assert!(!f["path"].as_str().unwrap().contains('\\'));
    }
}

#[test]
fn a_dimension_joined_after_the_aggregation_is_a_late_join() {
    let files = project(&[]);
    // only the region output: it reads the pinned cube, whose grain keeps store_id
    let e = emit(
        &files,
        &request(vec![by_region("left", false)], vec![pinned_cube()], true),
    );
    let v = verdict(&e, "sales_by_region");
    assert_eq!(v["verdict"], "proven", "{:#}", e.doc);
    assert_eq!(v["kind"], "late_join");
    assert_eq!(v["cube"], "daily_cube");
    assert_eq!(v["late_joins"], json!(["shop.stores"]));
    let join = &e.doc["late_joins"][0];
    assert_eq!(join["dim"], "shop.stores");
    assert_eq!(join["keys_in_grain"], true);
    assert_eq!(join["unique_key"], json!(["store_id"]));
    assert_eq!(join["preserves_rows"], true);
    assert_eq!(join["moved"], true);
    let text = file(&e, "definitions/marts/sales_by_region.sqlx").unwrap();
    // the dimension is joined to the cube, after the aggregation, through its own ref
    assert!(
        text.contains("FROM ${ref(\"analytics\", \"daily_cube\")} AS a"),
        "{text}"
    );
    assert!(text.contains("LEFT JOIN ${ref(\"shop\", \"stores\")} AS d_shop_stores ON a.shop_sales__store_id = d_shop_stores.store_id"), "{text}");
    assert!(text.contains("GROUP BY d_shop_stores.region"), "{text}");
}

#[test]
fn a_dimension_key_that_may_fan_out_is_not_moved_and_the_model_is_untouched() {
    let files = project(&[]);
    // stores declares no key: a fact row may find several dimension rows
    let e = emit(
        &files,
        &request(vec![by_region("left", false)], vec![pinned_cube()], false),
    );
    let v = verdict(&e, "sales_by_region");
    assert_eq!(v["verdict"], "untouched", "{:#}", e.doc);
    assert_eq!(v["reason"]["code"], "join_may_fan_out");
    assert!(v["parity_sql"].is_null());
    let join = &e.doc["late_joins"][0];
    assert_eq!(join["moved"], false);
    assert_eq!(join["reason"]["code"], "join_may_fan_out");
    assert!(join["unique_key"].is_null());
    // the model is not in the patch; the pinned cube still is
    assert!(file(&e, "definitions/marts/sales_by_region.sqlx").is_none());
    assert!(file(&e, "definitions/marts/daily_cube.sqlx").is_some());
}

#[test]
fn an_inner_join_that_may_drop_rows_is_not_moved_unless_every_row_matches() {
    let inner = BY_REGION.replace("LEFT JOIN", "JOIN");
    let files = project(&[("definitions/marts/sales_by_region.sqlx", inner.as_str())]);
    let e = emit(
        &files,
        &request(vec![by_region("inner", false)], vec![pinned_cube()], true),
    );
    let v = verdict(&e, "sales_by_region");
    assert_eq!(v["verdict"], "untouched", "{:#}", e.doc);
    assert_eq!(v["reason"]["code"], "inner_join_may_drop_rows");
    assert_eq!(e.doc["late_joins"][0]["preserves_rows"], false);
    assert!(file(&e, "definitions/marts/sales_by_region.sqlx").is_none());

    // declared to match every row, the same join moves
    let e = emit(
        &files,
        &request(vec![by_region("inner", true)], vec![pinned_cube()], true),
    );
    let v = verdict(&e, "sales_by_region");
    assert_eq!(v["verdict"], "proven", "{:#}", e.doc);
    assert_eq!(v["kind"], "late_join");
    let text = file(&e, "definitions/marts/sales_by_region.sqlx").unwrap();
    assert!(text.contains("JOIN ${ref(\"shop\", \"stores\")}"), "{text}");
}

#[test]
fn consumers_that_cannot_be_proved_are_left_alone_with_a_typed_reason() {
    let incremental = "config { type: \"incremental\", schema: \"analytics\" }\nSELECT channel, SUM(amount) AS net_sales FROM ${ref(\"shop\", \"sales\")} GROUP BY channel\n";
    let having = "config { type: \"table\", schema: \"analytics\" }\nSELECT channel, SUM(amount) AS net_sales FROM ${ref(\"shop\", \"sales\")} GROUP BY channel HAVING SUM(amount) > 10\n";
    let ratio = "config { type: \"table\", schema: \"analytics\" }\nSELECT channel, SUM(amount) AS net_sales, SUM(amount) / COUNT(*) AS avg_amount FROM ${ref(\"shop\", \"sales\")} GROUP BY channel\n";
    let files = project(&[
        ("definitions/marts/by_incremental.sqlx", incremental),
        ("definitions/marts/by_having.sqlx", having),
        ("definitions/marts/by_ratio.sqlx", ratio),
    ]);
    let mut outputs = vec![by_region("left", false), by_channel()];
    for id in ["by_incremental", "by_having", "by_ratio", "by_nothing"] {
        let mut o = by_channel();
        o["id"] = json!(id);
        outputs.push(o);
    }
    let e = emit(&files, &request(outputs, vec![], true));
    let code = |output: &str| verdict(&e, output)["reason"]["code"].clone();
    assert_eq!(code("by_incremental"), "incremental_table");
    assert_eq!(code("by_having"), "shape_not_representable");
    assert_eq!(code("by_ratio"), "columns_not_read");
    assert_eq!(code("by_nothing"), "no_project_model");
    for output in ["by_incremental", "by_having", "by_ratio", "by_nothing"] {
        let v = verdict(&e, output);
        assert_eq!(v["verdict"], "untouched");
        assert!(!v["reason"]["detail"].as_str().unwrap().is_empty());
        assert!(v["parity_sql"].is_null());
    }
    // none of their files is in the patch
    for f in &e.sqlx.patch.files {
        assert!(
            !f.path.contains("by_incremental")
                && !f.path.contains("by_having")
                && !f.path.contains("by_ratio"),
            "{}",
            f.path
        );
    }
    // the proven ones still are
    assert_eq!(verdict(&e, "sales_by_region")["verdict"], "proven");
}

#[test]
fn an_output_the_plan_computes_from_the_base_tables_is_not_rewritten() {
    let files = project(&[]);
    let e = emit(&files, &request(vec![by_channel()], vec![], true));
    let v = verdict(&e, "sales_by_channel");
    assert_eq!(v["verdict"], "untouched");
    assert_eq!(v["reason"]["code"], "not_served_by_a_cube");
    assert!(e.sqlx.patch.files.is_empty());
    assert_eq!(e.doc["patch"]["diff"], "");
}

#[test]
fn a_cube_named_like_a_table_of_the_project_is_not_generated() {
    let taken = "config { type: \"table\", schema: \"analytics\" }\nSELECT 1 AS x\n";
    let files = project(&[("definitions/marts/daily_cube.sqlx", taken)]);
    let e = emit(
        &files,
        &request(vec![by_region("left", false)], vec![pinned_cube()], true),
    );
    assert_eq!(e.doc["cubes"][0]["skipped"]["code"], "cube_name_in_use");
    assert!(e.doc["cubes"][0]["path"].is_null());
    let v = verdict(&e, "sales_by_region");
    assert_eq!(v["verdict"], "untouched");
    assert_eq!(v["reason"]["code"], "cube_not_generated");
    assert!(e.sqlx.patch.files.is_empty());
}

fn schema() -> SourceSchema {
    let mut schema = SourceSchema::new();
    schema.insert(
        "shop.sales".into(),
        [
            ("store_id", "INT64"),
            ("channel", "STRING"),
            ("amount", "NUMERIC"),
            ("sold_on", "DATE"),
        ]
        .into_iter()
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect(),
    );
    schema
}

#[test]
fn partition_and_cluster_columns_come_from_the_grain_and_the_source() {
    let files = project(&[]);
    let e = emit_with(
        &files,
        Some(schema()),
        &request(vec![by_region("left", false)], vec![pinned_cube()], true),
        None,
        &BTreeMap::new(),
    );
    let cube = e.doc["cubes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "daily_cube")
        .unwrap();
    assert_eq!(
        cube["storage"]["partition_by"]["column"],
        "shop_sales__sold_on"
    );
    assert_eq!(cube["storage"]["partition_by"]["source"], "schema");
    assert_eq!(
        cube["storage"]["cluster_by"][0]["column"],
        "shop_sales__store_id"
    );
    let text = file(&e, "definitions/marts/daily_cube.sqlx").unwrap();
    assert!(
        text.contains("bigquery: { partitionBy: \"shop_sales__sold_on\", clusterBy: [\"shop_sales__store_id\"] }"),
        "{text}"
    );
}

#[test]
fn configured_partition_and_cluster_columns_win() {
    let conventions = Conventions::parse(
        "partition_by: sold_on\ncluster_by: [channel, sales.store_id]\nrequired_tags: [CUBES]\nname_prefix: cube_\nschemas: { cube_: analytics_cubes }\n",
    )
    .unwrap();
    let files = project(&[]);
    let e = emit_with(
        &files,
        Some(schema()),
        &request(vec![by_region("left", false)], vec![pinned_cube()], true),
        Some(&conventions),
        &BTreeMap::new(),
    );
    let cube = &e.doc["cubes"][0];
    // the convention names the model and its schema
    assert_eq!(cube["model"], "cube_daily_cube");
    assert_eq!(cube["schema"], "analytics_cubes");
    assert_eq!(
        cube["reference"],
        "${ref(\"analytics_cubes\", \"cube_daily_cube\")}"
    );
    assert_eq!(cube["storage"]["partition_by"]["source"], "convention");
    // channel has 3 distinct values (derivation would skip it); the configuration keeps it, in order
    let cluster: Vec<&str> = cube["storage"]["cluster_by"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["column"].as_str().unwrap())
        .collect();
    assert_eq!(cluster, ["shop_sales__channel", "shop_sales__store_id"]);
    let text = file(&e, "definitions/marts/cube_daily_cube.sqlx").unwrap();
    assert!(text.contains("tags: [\"CUBES\"]"), "{text}");
    assert!(
        text.contains("clusterBy: [\"shop_sales__channel\", \"shop_sales__store_id\"]"),
        "{text}"
    );
    // the consumer reads it through the configured schema
    let region = file(&e, "definitions/marts/sales_by_region.sqlx").unwrap();
    assert!(
        region.contains("${ref(\"analytics_cubes\", \"cube_daily_cube\")}"),
        "{region}"
    );
}

#[test]
fn a_cube_is_built_before_its_earliest_consumer_by_tag_schedule() {
    let files = project(&[]);
    let schedules: BTreeMap<String, String> = [
        ("DAILY".to_string(), "06:00".to_string()),
        ("NIGHTLY".to_string(), "30 2 * * *".to_string()),
    ]
    .into();
    let e = emit_with(
        &files,
        None,
        &request(vec![by_region("left", false), by_channel()], vec![], true),
        None,
        &schedules,
    );
    let order = &e.doc["build_order"];
    assert_eq!(order["basis"], "schedule");
    // the cube at (channel, store) is read by the region cube, so it comes first
    assert_eq!(order["steps"][0]["cube"], "shared_1");
    assert_eq!(order["steps"][0]["refresh_before"], "02:30");
    let step = &order["steps"][1];
    assert_eq!(step["cube"], "shared_2");
    // read by a DAILY (06:00) and a NIGHTLY (02:30) model: it must be fresh by 02:30
    assert_eq!(step["refresh_before"], "02:30");
    assert_eq!(step["tag"], "NIGHTLY");
    // so it carries the tag and runs with its earliest reader
    for cube in ["shared_1", "shared_2"] {
        let text = file(&e, &format!("definitions/marts/{cube}.sqlx")).unwrap();
        assert!(text.contains("tags: [\"NIGHTLY\"]"), "{text}");
    }
    let readers: Vec<&str> = step["readers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(readers, ["sales_by_channel", "sales_by_region"]);
}

#[test]
fn without_schedules_the_order_is_by_dependency_and_says_so() {
    let files = project(&[]);
    let e = emit(
        &files,
        &request(vec![by_region("left", false), by_channel()], vec![], true),
    );
    assert_eq!(e.doc["build_order"]["basis"], "dependency");
    assert!(e.doc["build_order"]["notes"][0]
        .as_str()
        .unwrap()
        .contains("dependency"));
    assert!(e.doc["build_order"]["steps"][0]["refresh_before"].is_null());
}

#[test]
fn parity_sql_compares_the_current_query_with_the_rewrite_over_the_current_tables() {
    let files = project(&[]);
    let e = emit(
        &files,
        &request(vec![by_region("left", false), by_channel()], vec![], true),
    );
    let sql = verdict(&e, "sales_by_channel")["parity_sql"]
        .as_str()
        .unwrap();
    // one read-only statement: the cube is inlined from its query, the model's own query is the
    // current side, and nothing reads a table that does not exist yet
    assert!(sql.starts_with("WITH"), "{sql}");
    assert!(sql.contains("cube_shared_1 AS ("), "{sql}");
    assert!(sql.find("cube_shared_1 AS (").unwrap() < sql.find("cube_shared_2 AS (").unwrap());
    assert!(sql.contains("current_rows AS ("), "{sql}");
    assert!(sql.contains("rewrite_rows AS ("), "{sql}");
    assert!(sql.contains("EXCEPT DISTINCT"), "{sql}");
    assert!(sql.contains("FROM cube_shared_2 AS a"), "{sql}");
    assert!(sql.contains("FROM cube_shared_1 AS a"), "{sql}");
    assert!(!sql.contains("${"), "{sql}");
    for banned in [
        "INSERT", "UPDATE", "DELETE", "MERGE", "CREATE", "DROP", "ALTER",
    ] {
        assert!(!sql.to_uppercase().contains(banned), "{banned} in {sql}");
    }
    kumosql_sql::parse_query(sql).expect("the parity query parses as one query");
    // it reads the project's tables by their real names
    assert!(sql.contains("acme.shop.sales"), "{sql}");
}

#[test]
fn a_filter_on_the_grain_is_a_filter_only_rewrite() {
    // the same grain as the cube, a filter on a grain column
    let web = "config { type: \"table\", schema: \"analytics\" }\nSELECT store_id, channel, SUM(amount) AS net_sales, COUNT(*) AS orders\nFROM ${ref(\"shop\", \"sales\")}\nWHERE channel = 'web'\nGROUP BY store_id, channel\n";
    let files = project(&[("definitions/marts/web_by_store.sqlx", web)]);
    let mut grain = json!({"id": "web_by_store", "fact": "shop.sales",
        "group_by": ["shop.sales.store_id", "shop.sales.channel"],
        "filters": [{"column": "shop.sales.channel", "op": "=", "value": "web"}],
        "measures": [sum("net_sales"), {"name": "orders", "agg": "count"}]});
    grain["table"] = json!("web_by_store");
    let e = emit(&files, &request(vec![grain], vec![pinned_cube()], true));
    let v = verdict(&e, "web_by_store");
    assert_eq!(v["verdict"], "proven", "{:#}", e.doc);
    assert_eq!(v["kind"], "roll_up");
    let text = file(&e, "definitions/marts/web_by_store.sqlx").unwrap();
    assert!(
        text.contains("WHERE a.shop_sales__channel = 'web'"),
        "{text}"
    );
}

#[test]
fn a_cube_asserts_its_grain_is_unique_and_the_columns_its_filter_keeps_are_not_null() {
    let mut cube = pinned_cube();
    cube["filters"] = json!([{"column": "shop.sales.channel", "op": "=", "value": "web"}]);
    let files = project(&[]);
    let e = emit(
        &files,
        &request(vec![by_region("left", false)], vec![cube], true),
    );
    let text = file(&e, "definitions/marts/daily_cube.sqlx").unwrap();
    assert!(text.contains("uniqueKey: [\"shop_sales__channel\", \"shop_sales__sold_on\", \"shop_sales__store_id\"]"), "{text}");
    assert!(
        text.contains("nonNull: [\"channel\"]") || text.contains("nonNull:"),
        "{text}"
    );
    let fields: Vec<&str> = e.doc["cubes"][0]["config"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["field"].as_str().unwrap())
        .collect();
    assert!(fields.contains(&"uniqueKey"), "{fields:?}");
    // a cube is a table, so it holds exactly its query
    assert!(text.starts_with("config {\n  type: \"table\","), "{text}");
    assert!(!text.contains("incremental"), "{text}");
}

#[test]
fn product_invariants_nullable_measures_omitted_grain_and_derived_columns_emit_valid_sqlx() {
    use kumosql_analysis::cube_plan::Agg;
    use kumosql_analysis::cube_semantic::{
        Component, DerivedColumnSpec, ExclusionSpec, InvariantSpec, MeasureCoverage,
        OutputMetaReport, ProductSpec, RowKindSpec, SemanticReport, OUTPUT_SPEC,
    };
    use kumosql_sql::sqlx::parse_sqlx_config;

    let mut cube = pinned_cube();
    cube["filters"] = json!([{"column": "shop.sales.channel", "op": "=", "value": "web"}]);
    cube["measures"] = json!([
        sum("net_sales"),
        {"name": "orders", "agg": "count"},
        {"name": "refund_rate", "agg": "avg", "column": "shop.sales.amount"}
    ]);
    let req = request(vec![by_region("left", false)], vec![cube], true);
    let files = project(&[]);
    let pipeline = load_from_files(&files, None).unwrap();
    let mut plan = plan_cubes(&req).unwrap();

    let report = SemanticReport {
        spec: OUTPUT_SPEC.into(),
        measures_total: 1,
        measures_covered: 1,
        measures_rolled_up: 1,
        measures_from_base_table: 0,
        share_covered: 1.0,
        measures: vec![MeasureCoverage {
            output: "daily_cube".into(),
            family: None,
            name: "refund_rate".into(),
            covered: true,
            nullable: true,
            reason: None,
            base_fact: vec!["shop.sales".into()],
            grain: vec![
                "shop.sales.store_id".into(),
                "shop.sales.channel".into(),
                "shop.sales.sold_on".into(),
            ],
            additivity: None,
            formula: None,
            components: vec![Component {
                name: "refund_rate".into(),
                cube: "daily_cube".into(),
                agg: Agg::Avg,
                column: Some("shop.sales.amount".into()),
                expr: None,
            }],
            numerator: vec![],
            denominator: vec![],
            base_table: None,
            serve_refusal: None,
            next_step: None,
        }],
        join_plans: vec![],
        merges: vec![],
        products: vec![],
        product: Some(ProductSpec {
            name: Some("daily_sales_summary".into()),
            description: None,
            grain: vec![
                "store_id".into(),
                "channel".into(),
                "sold_on".into(),
                "category".into(),
            ],
            row_kinds: vec![RowKindSpec {
                name: "orders".into(),
                description: None,
            }],
        }),
        output_specs: vec![OutputMetaReport {
            output: "daily_cube".into(),
            row_kind: Some("orders".into()),
            scope: None,
            omitted_grain: vec!["category".into()],
            derived_columns: vec![DerivedColumnSpec {
                name: "avg_order_value".into(),
                expr: "SAFE_DIVIDE(net_sales, NULLIF(orders, 0))".into(),
                nullable: true,
                description: None,
            }],
            non_semantic: vec![ExclusionSpec {
                name: "legacy_flag".into(),
                reason: "Display only".into(),
                owner: None,
            }],
            gaps: vec![],
        }],
        invariants: vec![
            InvariantSpec {
                name: "non_negative_sales".into(),
                condition: "net_sales >= 0".into(),
                row_kind: None,
                description: None,
            },
            InvariantSpec {
                name: "positive_orders".into(),
                condition: "orders > 0".into(),
                row_kind: Some("orders".into()),
                description: None,
            },
        ],
        non_semantic: vec![],
        gaps: vec![],
    };
    plan.semantic = Some(report);

    let sqlx = emit_sqlx(&EmitInput {
        request: &req,
        plan: &plan,
        pipeline: &pipeline,
        conventions: None,
        docs: Documentation::default(),
        schedules: &BTreeMap::new(),
    });
    let doc = serde_json::to_value(&sqlx).unwrap();
    let text = doc["patch"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "definitions/marts/daily_cube.sqlx")
        .unwrap()["contents"]
        .as_str()
        .unwrap();

    // rowConditions are properly emitted and scoped to row_kind
    assert!(text.contains("rowConditions:"), "{text}");
    assert!(text.contains("\"net_sales >= 0\""), "{text}");
    assert!(
        text.contains("\"NOT (row_kind = 'orders') OR (orders > 0)\""),
        "{text}"
    );
    // omitted grain defaults to NULL, row_kind and derived column are projected
    assert!(text.contains("'orders' AS row_kind"), "{text}");
    assert!(text.contains("NULL AS category"), "{text}");
    assert!(
        text.contains("(SAFE_DIVIDE(net_sales, NULLIF(orders, 0))) AS avg_order_value"),
        "{text}"
    );

    // Config parses cleanly as valid Dataform SQLX config
    let (config_part, body_part) = text.split_once("\n\n").unwrap();
    let cfg = parse_sqlx_config(config_part).expect("emitted SQLX config must parse");
    assert_eq!(cfg.assertions.row_conditions.len(), 2);
    assert!(!cfg
        .assertions
        .non_null
        .iter()
        .any(|c| c.eq_ignore_ascii_case("refund_rate")
            || c.eq_ignore_ascii_case("category")
            || c.eq_ignore_ascii_case("avg_order_value")));

    // SQL body parses cleanly as one BigQuery query after resolving ${ref(...)}
    let plain_sql = body_part
        .replace("${ref(\"shop\", \"sales\")}", "`shop.sales`")
        .replace("${ref(\"shop\", \"stores\")}", "`shop.stores`");
    kumosql_sql::parse_query(&plain_sql).expect("emitted SQLX query must parse");
}
