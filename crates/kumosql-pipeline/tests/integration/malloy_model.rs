//! A Malloy model read as a whole: imports across files, inherited fields and joins, SQL sources'
//! columns, and field paths resolved through joins and records. Offline.

use std::collections::BTreeMap;
use std::fs;

use kumosql_pipeline::malloy::read_malloy;
use kumosql_pipeline::malloy_model::{
    read_malloy_dir, read_malloy_files, resolve_fields, FieldResolution, FieldStatus, MalloyModel,
    MalloySourceRecord,
};
use kumosql_pipeline::SchemaFile;
use tempfile::TempDir;

const CUSTOMERS: &str = r#"
source: customers is bigquery.table('shop.ds.customers') extend {
  primary_key: id
  join_one: regions is bigquery.table('ds.regions') on regions.code = region_code
  dimension: region is upper(region_code)
  measure: customer_count is count()
}
"#;

const ORDERS: &str = r#"
import "base/customers.malloy"
import "missing.malloy"

source: orders is bigquery.table('ds.orders') extend {
  primary_key: order_id
  join_one: customers with customer_id
  join_many: items is line_items on items.order_id = order_id
  join_cross: star_sql
  dimension: order_week is week(created_at)
  measure: revenue is amount.sum()
  where: status = 'paid'
}

source: big_orders is orders extend {
  dimension: order_week is month(created_at)
  measure: big_revenue is revenue * 2
  where: amount > 100
}

source: line_items is bigquery.sql("""SELECT li.order_id, li.sku AS product, li.qty * 2 AS double_qty FROM ds.items AS li""")
source: star_sql is bigquery.sql('SELECT * FROM ds.items')
source: unnamed_sql is bigquery.sql('SELECT COUNT(*) FROM ds.items')
source: broken_sql is bigquery.sql('SELEC nothing FROM')
"#;

const DEEP: &str = r#"
import "../orders.malloy"
source: vip_orders is big_orders extend { where: vip }
"#;

const SCHEMA: &str = r#"{
  "shop.ds.customers": {"fields": [
    {"name": "id", "type": "INT64"},
    {"name": "region_code", "type": "STRING"},
    {"name": "address", "type": "RECORD", "fields": [
      {"name": "city", "type": "STRING"},
      {"name": "geo", "type": "RECORD", "fields": [{"name": "lat", "type": "FLOAT64"}]}
    ]}
  ]},
  "ds.orders": {"fields": ["order_id", "customer_id", "amount", "status", "created_at"]},
  "ds.regions": {"fields": ["code", "name"]}
}"#;

fn files() -> Vec<(String, String)> {
    vec![
        ("orders.malloy".to_string(), ORDERS.to_string()),
        ("base/customers.malloy".to_string(), CUSTOMERS.to_string()),
        ("extra/deep.malloy".to_string(), DEEP.to_string()),
    ]
}

fn model() -> MalloyModel {
    read_malloy_files(&files())
}

fn source<'m>(model: &'m MalloyModel, name: &str) -> &'m MalloySourceRecord {
    model
        .sources
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no source {name}"))
}

fn schema() -> SchemaFile {
    SchemaFile::parse(SCHEMA, "schema.json").unwrap()
}

fn resolve(
    model: &MalloyModel,
    from: &str,
    path: &str,
    schema: Option<&SchemaFile>,
) -> FieldResolution {
    resolve_fields(model, from, &[path.to_string()], schema)
        .results
        .remove(0)
}

#[test]
fn imports_resolve_across_files() {
    let model = model();
    assert_eq!(
        model.files,
        [
            "base/customers.malloy",
            "extra/deep.malloy",
            "orders.malloy"
        ]
    );
    let orders = source(&model, "orders");
    assert_eq!(orders.file, "orders.malloy");
    assert_eq!(orders.table.as_deref(), Some("ds.orders"));
    assert!(!orders.sql);
    let customers_join = orders
        .joins
        .iter()
        .find(|j| j.alias == "customers")
        .unwrap();
    assert_eq!(customers_join.target, "customers");
    assert_eq!(customers_join.target_type, "source");
    assert_eq!(
        customers_join.target_file.as_deref(),
        Some("base/customers.malloy")
    );
    assert_eq!(customers_join.kind, "one");
    assert_eq!(customers_join.on_columns, ["customer_id"]);
    let items = orders.joins.iter().find(|j| j.alias == "items").unwrap();
    assert_eq!(items.kind, "many");
    assert_eq!(items.target, "line_items");
    assert_eq!(items.on_columns, ["items.order_id", "order_id"]);
    let regions = &source(&model, "customers").joins[0];
    assert_eq!(
        (regions.target.as_str(), regions.target_type.as_str()),
        ("ds.regions", "table")
    );

    // an import that is not among the files is unknown, nothing else about it is
    let missing: Vec<_> = model
        .unknown
        .iter()
        .filter(|u| u.what.contains("missing.malloy"))
        .collect();
    assert_eq!(missing.len(), 1, "{:?}", model.unknown);
    assert_eq!(missing[0].file, "orders.malloy");
    assert!(
        !model
            .unknown
            .iter()
            .any(|u| u.what == "vip_orders" || u.what == "orders"),
        "{:?}",
        model.unknown
    );
}

#[test]
fn inherited_fields_name_their_ancestor() {
    let model = model();
    let vip = source(&model, "vip_orders");
    assert_eq!(vip.file, "extra/deep.malloy");
    assert_eq!(vip.extends.as_deref(), Some("big_orders"));
    assert_eq!(vip.table.as_deref(), Some("ds.orders"));
    assert_eq!(vip.primary_key.as_deref(), Some("order_id"));
    // big_orders' own order_week replaced the one of orders
    let week = vip
        .dimensions
        .iter()
        .find(|d| d.name == "order_week")
        .unwrap();
    assert_eq!(week.expression, "month(created_at)");
    assert_eq!(week.inherited_from.as_deref(), Some("big_orders"));
    assert_eq!(week.file, "orders.malloy");
    let revenue = vip.measures.iter().find(|m| m.name == "revenue").unwrap();
    assert_eq!(revenue.inherited_from.as_deref(), Some("orders"));
    assert_eq!(revenue.file, "orders.malloy");
    assert_eq!(revenue.expression, "amount.sum()");
    assert!(revenue.line > 0);
    let big = source(&model, "big_orders");
    let own = big
        .measures
        .iter()
        .find(|m| m.name == "big_revenue")
        .unwrap();
    assert_eq!(own.inherited_from, None);
    let joins: Vec<(&str, Option<&str>)> = vip
        .joins
        .iter()
        .map(|j| (j.alias.as_str(), j.inherited_from.as_deref()))
        .collect();
    assert_eq!(
        joins,
        [
            ("customers", Some("orders")),
            ("items", Some("orders")),
            ("star_sql", Some("orders"))
        ]
    );
    assert_eq!(
        vip.joins[0].target_file.as_deref(),
        Some("base/customers.malloy")
    );
    assert_eq!(vip.filters, ["status = 'paid'", "amount > 100", "vip"]);
}

#[test]
fn sql_sources_list_their_columns_or_why_not() {
    let model = model();
    let items = source(&model, "line_items");
    assert!(items.sql);
    assert_eq!(items.table, None);
    assert_eq!(
        items.sql_columns.as_deref(),
        Some(
            &[
                "order_id".to_string(),
                "product".into(),
                "double_qty".into()
            ][..]
        )
    );
    assert_eq!(items.sql_columns_unknown, None);
    assert!(items.unknown.is_empty(), "{:?}", items.unknown);
    for (name, says) in [
        ("star_sql", "SELECT *"),
        ("unnamed_sql", "without a name"),
        ("broken_sql", "could not be parsed"),
    ] {
        let s = source(&model, name);
        assert!(s.sql);
        assert_eq!(s.sql_columns, None, "{name}");
        assert!(
            s.sql_columns_unknown.as_deref().unwrap().contains(says),
            "{name}: {:?}",
            s.sql_columns_unknown
        );
    }
    // the query text is not part of the report
    let json = serde_json::to_string(&model).unwrap();
    assert!(!json.contains("ds.items"));
}

#[test]
fn resolve_through_joins_and_records() {
    let model = model();
    let schema = schema();
    let s = Some(&schema);
    let ok = |from: &str, path: &str| {
        let r = resolve(&model, from, path, s);
        assert_eq!(r.status, FieldStatus::Ok, "{from} {path}: {r:?}");
        r
    };
    assert_eq!(ok("orders", "revenue").resolved_to.unwrap().kind, "measure");
    let region = ok("orders", "customers.region").resolved_to.unwrap();
    assert_eq!(
        (region.source.as_deref(), region.kind.as_str()),
        (Some("customers"), "dimension")
    );
    ok("orders", "Customers.CUSTOMER_COUNT");
    let name = ok("orders", "customers.regions.name").resolved_to.unwrap();
    assert_eq!(
        (name.table.as_deref(), name.field.as_str()),
        (Some("ds.regions"), "name")
    );
    let city = ok("orders", "customers.address.city").resolved_to.unwrap();
    assert_eq!(city.field, "address.city");
    assert_eq!(city.table.as_deref(), Some("shop.ds.customers"));
    let lat = ok("customers", "ADDRESS.Geo.lat").resolved_to.unwrap();
    assert_eq!(lat.field, "address.geo.lat");
    ok("orders", "amount");
    ok("orders", "customers");
    let product = ok("orders", "items.product").resolved_to.unwrap();
    assert_eq!(product.kind, "sql_column");
    // inherited joins resolve from the file that wrote them
    ok("vip_orders", "customers.address.geo.lat");
    ok("vip_orders", "items.double_qty");

    let missing = |from: &str, path: &str, reason: &str| {
        let r = resolve(&model, from, path, s);
        assert_eq!(r.status, FieldStatus::Missing, "{from} {path}: {r:?}");
        assert_eq!(r.reason.as_deref(), Some(reason), "{from} {path}: {r:?}");
        assert!(r.detail.is_some());
    };
    missing("orders", "customers.address.zip", "no_such_field");
    missing("orders", "customers.id.x", "not_a_record");
    missing("orders", "nope.x", "no_such_join");
    missing("orders", "nope", "no_such_field");
    missing("orders", "items.nothing", "no_such_field");
    missing("orders", "revenue.x", "not_a_record");
    missing("orders", "customers..id", "empty_path");

    let unverified = |from: &str, path: &str, schema: Option<&SchemaFile>, reason: &str| {
        let r = resolve(&model, from, path, schema);
        assert_eq!(r.status, FieldStatus::Unverified, "{from} {path}: {r:?}");
        assert_eq!(r.reason.as_deref(), Some(reason), "{from} {path}: {r:?}");
    };
    unverified("orders", "star_sql.anything", s, "sql_columns_unknown");
    unverified("orders", "items.product.part", s, "sql_column_type_unknown");
    unverified("orders", "amount", None, "no_schema_for_table");
    unverified(
        "orders",
        "customers.address.city",
        None,
        "no_schema_for_table",
    );
    let partial = SchemaFile::parse(r#"{"ds.orders": ["amount"]}"#, "s").unwrap();
    unverified(
        "orders",
        "customers.address.city",
        Some(&partial),
        "no_schema_for_table",
    );
    // a dimension is ok without any schema
    assert_eq!(
        resolve(&model, "orders", "customers.region", None).status,
        FieldStatus::Ok
    );
}

#[test]
fn unknown_source_is_missing_for_every_path() {
    // every file of this model was read
    let model = read_malloy_files(&[("c.malloy".to_string(), CUSTOMERS.to_string())]);
    assert!(model.unknown.is_empty(), "{:?}", model.unknown);
    let paths = vec!["a".to_string(), "b.c".to_string()];
    let report = resolve_fields(&model, "nowhere", &paths, None);
    assert_eq!(report.source, "nowhere");
    assert_eq!(report.results.len(), 2);
    for r in &report.results {
        assert_eq!(r.status, FieldStatus::Missing);
        assert_eq!(r.reason.as_deref(), Some("unknown_source"));
    }
    // a source may be defined in what could not be read: an import that is not among the
    // files, a string that never closes
    for unread in [
        self::model(),
        read_malloy_files(&[
            ("c.malloy".to_string(), CUSTOMERS.to_string()),
            (
                "d.malloy".to_string(),
                "source: x is bigquery.table('t\n".to_string(),
            ),
        ]),
    ] {
        let r = resolve(&unread, "nowhere", "a", None);
        assert_eq!(r.status, FieldStatus::Unverified, "{r:?}");
        assert_eq!(r.reason.as_deref(), Some("unknown_source"));
    }
    let json = serde_json::to_value(&report.results[0]).unwrap();
    assert_eq!(json["status"], "missing");
    let keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for key in ["path", "status", "reason", "resolved_to"] {
        assert!(keys.contains(&key), "{keys:?}");
    }
}

#[test]
fn duplicate_names_across_files_are_kept_and_noted() {
    let mut files = files();
    files.push((
        "other.malloy".to_string(),
        "source: orders is bigquery.table('ds.orders_v2')\n".to_string(),
    ));
    let model = read_malloy_files(&files);
    let both: Vec<&str> = model
        .sources
        .iter()
        .filter(|s| s.name == "orders")
        .map(|s| s.file.as_str())
        .collect();
    assert_eq!(both, ["orders.malloy", "other.malloy"]);
    assert!(model.unknown.iter().any(|u| u.file == "other.malloy"
        && u.what == "orders"
        && u.reason.contains("orders.malloy")));
    let r = resolve(&model, "orders", "revenue", None);
    assert_eq!(r.status, FieldStatus::Unverified);
    assert_eq!(r.reason.as_deref(), Some("ambiguous_source"));
    // vip_orders still reaches the orders its file imports
    assert_eq!(
        resolve(&model, "vip_orders", "revenue", None).status,
        FieldStatus::Ok
    );
}

#[test]
fn deterministic_and_the_same_from_disk() {
    let first = model();
    let mut reversed = files();
    reversed.reverse();
    assert_eq!(read_malloy_files(&reversed), first);
    assert_eq!(model(), first);
    let names: Vec<(&str, &str)> = first
        .sources
        .iter()
        .map(|s| (s.name.as_str(), s.file.as_str()))
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);

    let dir = TempDir::new().unwrap();
    for (name, text) in files() {
        let path = dir.path().join(&name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::write(dir.path().join("notes.txt"), "not malloy").unwrap();
    assert_eq!(read_malloy_dir(dir.path()), first);

    let text = serde_json::to_string(&first).unwrap();
    assert!(text.starts_with(r#"{"sources":[{"name":"big_orders","file":"orders.malloy","table":"ds.orders","sql":false,"extends":"orders","#));
    assert!(text.contains(r#"],"files":["base/customers.malloy""#));
    let back: MalloyModel = serde_json::from_str(&text).unwrap();
    assert_eq!(back, first);
}

#[test]
fn never_panics_and_reports_what_it_cannot_read() {
    let model = read_malloy_files(&[
        ("a.malloy".into(), "source: x is t extend {".into()),
        (
            "b.malloy".into(),
            "import \"a.malloy\"\nsource: y is 'oops".into(),
        ),
        (
            "c.malloy".into(),
            "import \"d.malloy\"\nsource: c is bigquery.table('t')".into(),
        ),
        (
            "d.malloy".into(),
            "import \"c.malloy\"\nsource: d is c".into(),
        ),
        (
            "../up.malloy".into(),
            "source: z is bigquery.table('t')".into(),
        ),
        (
            "e.malloy".into(),
            "import \"https://example.com/x.malloy\"".into(),
        ),
    ]);
    assert!(model.unknown.iter().any(|u| u.file == "a.malloy"));
    assert!(model.unknown.iter().any(|u| u.file == "b.malloy"));
    assert!(model.unknown.iter().any(|u| u.reason.contains("cycle")));
    assert!(model.unknown.iter().any(|u| u.file == "../up.malloy"));
    assert!(model
        .unknown
        .iter()
        .any(|u| u.file == "e.malloy" && u.reason.contains("URL")));
    assert!(!read_malloy_dir(std::path::Path::new("no/such/folder"))
        .unknown
        .is_empty());
}

#[test]
fn long_extends_chains_name_the_file_of_every_inherited_field() {
    // 2500 sources, each extending the one before: the first one's dimension is inherited by all
    let mut base =
        String::from("source: s0 is bigquery.table('ds.t') extend { dimension: d0 is 1 }\n");
    let mut chain = String::from("import \"base.malloy\"\n");
    for i in 1..2500 {
        chain.push_str(&format!("source: s{i} is s{} extend {{}}\n", i - 1));
    }
    base.push('\n');
    let model = read_malloy_files(&[
        ("base.malloy".to_string(), base),
        ("chain.malloy".to_string(), chain),
    ]);
    let last = source(&model, "s2499");
    assert_eq!(last.dimensions[0].inherited_from.as_deref(), Some("s0"));
    assert_eq!(last.dimensions[0].file, "base.malloy");
}

#[test]
fn rename_accept_and_except_leave_columns_and_inherited_fields_unconfirmed() {
    let text = r#"
source: orders is bigquery.table('ds.orders') extend {
  rename: total is amount
  except: status
  dimension: own is 1
}
source: picky is bigquery.table('ds.orders') extend { accept: order_id }
source: base is bigquery.table('ds.orders') extend { dimension: d is 1 }
source: trimmed is base extend { except: d }
source: child is orders extend {}
source: shown is base include { private: d }
source: plain is bigquery.table('ds.orders')
"#;
    let model = read_malloy_files(&[("m.malloy".to_string(), text.to_string())]);
    let schema = schema();
    let s = Some(&schema);
    let check = |from: &str, path: &str, status: FieldStatus| {
        let r = resolve(&model, from, path, s);
        assert_eq!(r.status, status, "{from} {path}: {r:?}");
        if status == FieldStatus::Unverified {
            assert_eq!(r.reason.as_deref(), Some("fields_reshaped"), "{r:?}");
        }
    };
    // `total` exists (renamed from amount); `amount` and `status` no longer do
    check("orders", "total", FieldStatus::Unverified);
    check("orders", "amount", FieldStatus::Unverified);
    check("orders", "status", FieldStatus::Unverified);
    check("orders", "own", FieldStatus::Ok);
    // only order_id is accepted
    check("picky", "amount", FieldStatus::Unverified);
    // an inherited dimension removed by except:
    check("trimmed", "d", FieldStatus::Unverified);
    // what a parent removed stays unconfirmed in its children
    check("child", "status", FieldStatus::Unverified);
    check("child", "own", FieldStatus::Unverified);
    check("shown", "d", FieldStatus::Unverified);
    // without them, columns are confirmed as before
    check("plain", "amount", FieldStatus::Ok);
    check("plain", "nope", FieldStatus::Missing);
    // and the statements are listed, not skipped silently
    assert!(source(&model, "orders")
        .unknown
        .iter()
        .any(|r| r.contains("except:")));
    assert!(source(&model, "plain").unknown.is_empty());
}

#[test]
fn views_resolve_and_are_inherited() {
    let text = r#"
source: orders is bigquery.table('ds.orders') extend {
  measure: revenue is amount.sum()
  view: by_status is { group_by: status; aggregate: revenue }
}
source: more is orders extend { view: top5 is by_status + { limit: 5 } }
"#;
    let model = read_malloy_files(&[("m.malloy".to_string(), text.to_string())]);
    assert_eq!(source(&model, "orders").views, ["by_status"]);
    assert_eq!(source(&model, "more").views, ["by_status", "top5"]);
    let schema = schema();
    for (from, path) in [
        ("orders", "by_status"),
        ("more", "BY_STATUS"),
        ("more", "top5"),
    ] {
        let r = resolve(&model, from, path, Some(&schema));
        assert_eq!(r.status, FieldStatus::Ok, "{from} {path}: {r:?}");
        assert_eq!(r.resolved_to.unwrap().kind, "view");
    }
    let r = resolve(&model, "orders", "by_status.revenue", Some(&schema));
    assert_eq!(r.status, FieldStatus::Missing);
    assert_eq!(r.reason.as_deref(), Some("not_a_record"));
}

#[test]
fn record_whose_fields_are_not_listed_is_unverified_not_missing() {
    let model = read_malloy_files(&[(
        "m.malloy".to_string(),
        "source: t is bigquery.table('ds.t') extend { primary_key: id }\n".to_string(),
    )]);
    // INFORMATION_SCHEMA rows give a record column as one STRUCT type, children unlisted; a
    // bare field name gives no type at all; a RECORD may come without its fields.
    let flat = SchemaFile::parse(
        "table_schema,table_name,column_name,data_type\n\
         ds,t,id,INT64\n\
         ds,t,address,STRUCT<city STRING>\n\
         ds,t,items,ARRAY<STRUCT<sku STRING>>\n",
        "s.csv",
    )
    .unwrap();
    let nested = SchemaFile::parse(
        r#"{"ds.t": ["note", {"name": "customer", "type": "RECORD"}, {"name": "id", "type": "INT64"}]}"#,
        "s.json",
    )
    .unwrap();
    for (schema, path) in [
        (&flat, "address.city"),
        (&flat, "items.sku"),
        (&nested, "note.x"),
        (&nested, "customer.id"),
    ] {
        let r = resolve(&model, "t", path, Some(schema));
        assert_eq!(r.status, FieldStatus::Unverified, "{path}: {r:?}");
        assert_eq!(r.reason.as_deref(), Some("record_fields_unknown"), "{path}");
    }
    // a scalar of known type still has no fields
    let r = resolve(&model, "t", "id.x", Some(&nested));
    assert_eq!(
        (r.status, r.reason.as_deref()),
        (FieldStatus::Missing, Some("not_a_record"))
    );
}

#[test]
fn run_extend_reports_joins_without_spurious_inline_table_warning() {
    let text = r#"
source: orders is bigquery.table('proj.ds.orders') extend {
  primary_key: order_id
}
source: regions is bigquery.table('proj.ds.regions') extend {
  primary_key: id
}
run: orders extend {
  join_one: items is bigquery.table('proj.ds.items') on item_id = items.id
  join_one: regions with region_id
  dimension: item_label is items.label
} -> {
  group_by: item_label, regions.name
  aggregate: order_count is count()
}
"#;
    let model = read_malloy_files(&[("m.malloy".to_string(), text.to_string())]);
    assert!(
        model.unknown.is_empty(),
        "unexpected unknowns: {:?}",
        model.unknown
    );
    assert_eq!(model.run_joins.len(), 2, "{:?}", model.run_joins);
    let items = model.run_joins.iter().find(|j| j.alias == "items").unwrap();
    assert_eq!(items.source, "orders");
    assert_eq!(items.target, "proj.ds.items");
    assert_eq!(items.target_type, "table");
    assert_eq!(items.target_file, None);
    assert_eq!(items.kind, "one");
    assert_eq!(items.on_columns, vec!["item_id", "items.id"]);
    let regions = model
        .run_joins
        .iter()
        .find(|j| j.alias == "regions")
        .unwrap();
    assert_eq!(regions.target, "regions");
    assert_eq!(regions.target_type, "source");
    assert_eq!(regions.target_file.as_deref(), Some("m.malloy"));
    assert_eq!(regions.on_columns, vec!["region_id"]);

    // Models without run-level extend joins omit run_joins from JSON.
    let plain = read_malloy_files(&[(
        "p.malloy".to_string(),
        "source: orders is bigquery.table('proj.ds.orders') extend { primary_key: order_id }\n"
            .to_string(),
    )]);
    assert!(plain.run_joins.is_empty());
    let json = serde_json::to_value(&plain).unwrap();
    assert!(json.get("run_joins").is_none());
}

#[test]
fn exports_mark_canonical_duplicate_and_dir_ignore_filters_paths() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("comparison")).unwrap();
    fs::create_dir_all(dir.path().join("scratch")).unwrap();
    fs::write(
        dir.path().join("orders.malloy"),
        "source: orders is bigquery.table('shop.orders') extend { primary_key: order_id }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("index.malloy"),
        "import \"orders.malloy\"\nexport { orders }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("comparison/orders_alt.malloy"),
        "source: orders is bigquery.table('shop.orders_v2') extend { primary_key: order_id }\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("scratch/draft.malloy"),
        "source: draft is bigquery.table('shop.draft')\n",
    )
    .unwrap();

    let all = read_malloy_dir(dir.path());
    assert!(
        all.unknown
            .iter()
            .any(|u| u.file == "comparison/orders_alt.malloy"
                && u.what == "orders"
                && u.reason.contains("exported from orders.malloy")),
        "{:?}",
        all.unknown
    );
    assert!(
        all.unknown.iter().any(|u| u.file == "orders.malloy"
            && u.what == "orders"
            && u.reason.contains("not exported")),
        "{:?}",
        all.unknown
    );

    let ignored = kumosql_pipeline::malloy_model::read_malloy_dir_ignoring(
        dir.path(),
        &["comparison/**".into(), "scratch/*.malloy".into()],
    );
    assert_eq!(ignored.files, vec!["index.malloy", "orders.malloy"]);
    assert!(ignored.unknown.is_empty(), "{:?}", ignored.unknown);
    assert_eq!(ignored.sources.len(), 1);
    assert_eq!(ignored.sources[0].name, "orders");
}

#[test]
fn a_null_test_never_starts_a_field() {
    let read = read_malloy(
        "source: games is bigquery.table('p.d.games') extend {\n\
         \x20 dimension:\n\
         \x20   has_score is pick 1 when score is not null else 0\n\
         \x20   no_rank is pick 1 when\n\
         \x20     rank is null else 0\n\
         \x20   loud is pick 1 when points IS NOT NULL else 0, blank is null::string\n\
         \x20 measure: scored is count() { where: score is not null }\n\
         }\n",
        &BTreeMap::new(),
    );
    let games = &read.sources[0];
    let fields: Vec<(&str, &str)> = games
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f.expression.trim_end_matches(',').trim()))
        .collect();
    assert_eq!(
        fields,
        [
            ("has_score", "pick 1 when score is not null else 0"),
            ("no_rank", "pick 1 when rank is null else 0"),
            ("loud", "pick 1 when points IS NOT NULL else 0"),
            ("blank", "null::string"),
            ("scored", "count() { where: score is not null }"),
        ]
    );
    for column in ["score", "rank", "points"] {
        assert!(games.columns.contains(&column.to_string()), "{games:?}");
    }
    assert!(games.unknown.is_empty(), "{:?}", games.unknown);
}

#[test]
fn a_field_without_a_name_is_reported_not_dropped() {
    let read = read_malloy(
        "source: games is bigquery.table('p.d.games') extend {\n\
         \x20 dimension: score is not null\n}\n",
        &BTreeMap::new(),
    );
    let games = &read.sources[0];
    assert!(games.fields.is_empty(), "{:?}", games.fields);
    assert!(
        games.unknown.iter().any(|u| u.contains("without a name")),
        "{:?}",
        games.unknown
    );
}
