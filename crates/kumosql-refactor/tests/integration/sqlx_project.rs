//! `to-sqlx` for a project: references in the project's style, config with its sources, and a
//! proved reuse of an existing model. All names are invented.

use std::collections::BTreeMap;

use kumosql_analysis::assertion_audit::{
    parse_documented_descriptions, parse_documented_keys, DocumentedDescription, DocumentedKey,
};
use kumosql_pipeline::conventions::Conventions;
use kumosql_pipeline::load_from_files;
use kumosql_pipeline::to_sqlx::{Conversion, ModelReport};
use kumosql_refactor::sqlx_project::{convert_for_project, Documentation};

const SETTINGS: &str = "defaultProject: acme\ndefaultDataset: analytics\n";

fn project(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert("workflow_settings.yaml".to_string(), SETTINGS.to_string());
    for (path, text) in [
        (
            "definitions/sources/orders.sqlx",
            "config { type: \"declaration\", schema: \"shop\", name: \"orders\" }\n",
        ),
        (
            "definitions/sources/customers.sqlx",
            "config { type: \"declaration\", schema: \"shop\", name: \"customers\" }\n",
        ),
    ] {
        files.insert(path.to_string(), text.to_string());
    }
    for (path, text) in extra {
        files.insert((*path).to_string(), (*text).to_string());
    }
    files
}

/// A project whose models write two-part refs, with three views over `shop.orders`.
fn two_part_project() -> BTreeMap<String, String> {
    project(&[
        (
            "definitions/stg_paid.sqlx",
            "config { type: \"view\", schema: \"analytics\" }\nSELECT id, customer_id, amount, status FROM ${ref(\"shop\", \"orders\")} WHERE status = 'paid'\n",
        ),
        (
            "definitions/stg_live.sqlx",
            "config { type: \"view\", schema: \"analytics\" }\nSELECT id, customer_id, amount, status FROM ${ref(\"shop\", \"orders\")} WHERE status IN ('paid', 'shipped')\n",
        ),
        (
            "definitions/stg_paid_big.sqlx",
            "config { type: \"view\", schema: \"analytics\" }\nSELECT id, customer_id, amount FROM ${ref(\"shop\", \"orders\")} WHERE status = 'paid' AND amount > 10\n",
        ),
    ])
}

fn convert(
    files: &BTreeMap<String, String>,
    sql: &str,
    conventions: Option<&Conventions>,
    keys: &[DocumentedKey],
    descriptions: &[DocumentedDescription],
) -> Conversion {
    let pipeline = load_from_files(files, None).unwrap();
    convert_for_project(
        sql,
        &pipeline,
        conventions,
        Documentation { keys, descriptions },
    )
    .unwrap()
}

fn plain(files: &BTreeMap<String, String>, sql: &str) -> Conversion {
    convert(files, sql, None, &[], &[])
}

fn model(conversion: &Conversion, index: usize) -> &ModelReport {
    &conversion
        .project_changes
        .as_ref()
        .expect("a project report")
        .models[index]
}

#[test]
fn declared_tables_become_refs_in_the_project_style_and_the_rest_stay_raw() {
    let conversion = plain(
        &two_part_project(),
        "CREATE OR REPLACE TABLE `acme.reporting.paid_totals` AS \
         SELECT o.id, c.region, other.score FROM `acme.shop.orders` AS o \
         JOIN shop.customers AS c ON c.id = o.customer_id \
         LEFT JOIN ext.scores AS other ON other.id = o.id",
    );
    let contents = &conversion.files[0].contents;
    assert!(
        contents.contains("FROM ${ref(\"shop\", \"orders\")} AS o"),
        "{contents}"
    );
    assert!(
        contents.contains("JOIN ${ref(\"shop\", \"customers\")} AS c"),
        "{contents}"
    );
    assert!(!contents.contains("shop.orders") && !contents.contains("shop.customers"));
    assert!(contents.contains("ext.scores"));
    let report = conversion.project_changes.as_ref().unwrap();
    assert_eq!(report.reference_style, "two_part");
    assert_eq!(report.undeclared_tables, ["ext.scores"]);
    let rewritten: Vec<&str> = model(&conversion, 0)
        .rewritten_references
        .iter()
        .map(|r| r.from.as_str())
        .collect();
    assert_eq!(rewritten, ["`acme.shop.orders`", "shop.customers"]);
}

#[test]
fn comma_joins_and_subqueries_do_not_leave_declared_tables_raw() {
    let conversion = plain(
        &two_part_project(),
        "CREATE VIEW reporting.pairs AS SELECT 1 AS n FROM shop.orders o, shop.customers c \
         WHERE EXISTS (SELECT 1 FROM shop.orders WHERE id = o.id)",
    );
    let contents = &conversion.files[0].contents;
    assert!(
        !contents.contains("shop.orders") && !contents.contains("shop.customers"),
        "{contents}"
    );
    assert_eq!(contents.matches("${ref(").count(), 3);
    assert!(conversion
        .project_changes
        .unwrap()
        .undeclared_tables
        .is_empty());
}

#[test]
fn a_project_that_writes_one_part_refs_gets_one_part_refs() {
    let files = project(&[(
        "definitions/stg_paid.sqlx",
        "config { type: \"view\", schema: \"analytics\" }\nSELECT id FROM ${ref(\"orders\")}\n",
    )]);
    let conversion = plain(
        &files,
        "CREATE TABLE reporting.t AS SELECT o.id FROM shop.orders o JOIN shop.customers c ON TRUE",
    );
    let contents = &conversion.files[0].contents;
    assert!(contents.contains("${ref(\"orders\")} o"), "{contents}");
    assert!(contents.contains("${ref(\"customers\")} c"), "{contents}");
    assert_eq!(
        conversion.project_changes.unwrap().reference_style,
        "one_part"
    );
}

#[test]
fn an_ambiguous_one_part_name_falls_back_to_two_parts() {
    let files = project(&[
        (
            "definitions/other_orders.sqlx",
            "config { type: \"declaration\", schema: \"archive\", name: \"orders\" }\n",
        ),
        (
            "definitions/stg_paid.sqlx",
            "config { type: \"view\", schema: \"analytics\" }\nSELECT id FROM ${ref(\"customers\")}\n",
        ),
    ]);
    let conversion = plain(
        &files,
        "CREATE TABLE reporting.t AS SELECT o.id FROM shop.orders o JOIN shop.customers c ON TRUE",
    );
    let contents = &conversion.files[0].contents;
    assert!(
        contents.contains("${ref(\"shop\", \"orders\")} o"),
        "{contents}"
    );
    assert!(contents.contains("${ref(\"customers\")} c"), "{contents}");
}

#[test]
fn a_model_never_refers_to_itself_and_earlier_generated_models_are_kept() {
    let conversion = plain(
        &two_part_project(),
        "CREATE TABLE shop.orders AS SELECT 1 AS id; \
         CREATE TABLE reporting.t AS SELECT id FROM shop.orders",
    );
    // `shop.orders` is the first model's target: the second reads that model, not the declaration.
    assert!(conversion.files[1]
        .contents
        .contains("${ref(\"shop\", \"orders\")}"));
    assert!(!conversion.files[0].contents.contains("${ref("));
}

#[test]
fn input_without_a_project_report_is_unchanged() {
    let sql = "CREATE TABLE reporting.t AS SELECT id FROM shop.orders";
    let alone = kumosql_pipeline::to_sqlx::convert(sql).unwrap();
    assert!(alone.project_changes.is_none());
    assert!(alone.files[0].contents.contains("shop.orders"));
}

const KEYS: &str =
    "---\nkeys:\n  shop.orders: [id]\n  reporting.big_orders: [[id]]\n---\n# Tables\n";
const DESCRIPTIONS: &str =
    "---\ndescriptions:\n  reporting.big_orders: One row per large paid order.\n---\n";
const CONVENTIONS: &str = "required_tags: [reporting]\nrequire_description: true\n";

fn docs() -> (Vec<DocumentedKey>, Vec<DocumentedDescription>) {
    (
        parse_documented_keys("docs/tables.md", KEYS).unwrap(),
        parse_documented_descriptions("docs/tables.md", DESCRIPTIONS).unwrap(),
    )
}

fn field<'a>(
    model: &'a ModelReport,
    name: &str,
) -> Vec<&'a kumosql_pipeline::to_sqlx::ConfigField> {
    model.config.iter().filter(|f| f.field == name).collect()
}

#[test]
fn config_fields_carry_their_sources() {
    let conventions = Conventions::parse(CONVENTIONS).unwrap();
    let (keys, descriptions) = docs();
    let conversion = convert(
        &two_part_project(),
        "CREATE TABLE reporting.big_orders AS \
         SELECT id, amount FROM shop.orders WHERE status = 'paid' AND amount IS NOT NULL",
        Some(&conventions),
        &keys,
        &descriptions,
    );
    let contents = &conversion.files[0].contents;
    assert!(contents.contains("tags: [\"reporting\"]"), "{contents}");
    assert!(
        contents.contains("description: \"One row per large paid order.\""),
        "{contents}"
    );
    assert!(contents.contains("uniqueKey: [\"id\"]"), "{contents}");
    assert!(
        contents.contains("nonNull: [\"amount\", \"id\"]"),
        "{contents}"
    );
    let report = model(&conversion, 0);
    let kinds = |name: &str, value: Option<&str>| -> Vec<String> {
        field(report, name)
            .into_iter()
            .filter(|f| value.is_none_or(|v| f.values.iter().any(|x| x == v)))
            .flat_map(|f| f.sources.iter().map(|s| s.kind.clone()))
            .collect()
    };
    assert_eq!(kinds("tags", Some("reporting")), ["convention"]);
    assert_eq!(kinds("description", None), ["docs_page"]);
    // the key is documented twice (the table itself, and its source carried through a filter)
    assert_eq!(kinds("uniqueKey", Some("id")), ["docs_page", "docs_page"]);
    assert_eq!(kinds("nonNull", Some("amount")), ["proved_fact"]);
    assert_eq!(kinds("nonNull", Some("id")), ["docs_page"]);
    // and the file loads: the config is real Dataform config
    let mut files = two_part_project();
    for file in &conversion.files {
        files.insert(file.path.clone(), file.contents.clone());
    }
    let loaded = load_from_files(&files, None).unwrap();
    let built = loaded
        .models
        .values()
        .find(|m| m.name == "big_orders")
        .expect("the generated model");
    assert_eq!(built.unique_keys, vec![vec!["id".to_string()]]);
    assert_eq!(built.tags, ["reporting"]);
    assert!(built.non_null.contains(&"amount".to_string()));
}

#[test]
fn a_key_is_carried_only_by_selecting_and_filtering() {
    let (keys, _) = docs();
    for sql in [
        // grouping: the source key does not hold, the proved grain does
        "CREATE TABLE reporting.t AS SELECT customer_id, COUNT(*) AS n FROM shop.orders GROUP BY customer_id",
        // a join can repeat a row of the source
        "CREATE TABLE reporting.t AS SELECT o.id, c.region FROM shop.orders o JOIN shop.customers c ON c.id = o.customer_id",
        // a union can repeat it too
        "CREATE TABLE reporting.t AS SELECT id FROM shop.orders UNION ALL SELECT id FROM shop.orders",
        // the key column is renamed away
        "CREATE TABLE reporting.t AS SELECT amount FROM shop.orders",
    ] {
        let conversion = convert(&two_part_project(), sql, None, &keys, &[]);
        let report = model(&conversion, 0);
        let unique = field(report, "uniqueKey");
        assert!(
            unique.iter().all(|f| f.sources.iter().all(|s| s.kind == "proved_fact")),
            "{sql}: {unique:?}"
        );
        assert!(
            !unique.iter().any(|f| f.values == ["id"]),
            "{sql}: the documented key of the source must not be carried"
        );
    }
    // a renamed key column is followed
    let conversion = convert(
        &two_part_project(),
        "CREATE TABLE reporting.t AS SELECT id AS order_id, amount FROM shop.orders WHERE amount > 0",
        None,
        &keys,
        &[],
    );
    assert!(conversion.files[0]
        .contents
        .contains("uniqueKey: [\"order_id\"]"));
}

#[test]
fn nothing_is_asserted_that_nothing_supports() {
    let conversion = plain(
        &two_part_project(),
        "CREATE TABLE reporting.t AS SELECT amount, status FROM shop.orders",
    );
    let contents = &conversion.files[0].contents;
    assert!(!contents.contains("assertions"), "{contents}");
    assert!(model(&conversion, 0).config.is_empty());
}

#[test]
fn convention_violations_are_reported_not_fixed() {
    let conventions =
        Conventions::parse("naming_pattern: \"^fct_[a-z_]+$\"\nrequired_tags: [reporting]\n")
            .unwrap();
    let conversion = convert(
        &two_part_project(),
        "CREATE TABLE reporting.paid AS SELECT id FROM shop.orders",
        Some(&conventions),
        &[],
        &[],
    );
    assert!(conversion.files[0].contents.contains("name: \"paid\""));
    let rules: Vec<&str> = model(&conversion, 0)
        .convention_violations
        .iter()
        .map(|v| v.rule.as_str())
        .collect();
    assert_eq!(rules, ["naming_pattern"]);
    assert!(conversion
        .warnings
        .iter()
        .any(|w| w.contains("naming_pattern")));
}

fn reuse_of(sql: &str) -> Vec<(String, String)> {
    let conversion = plain(&two_part_project(), sql);
    model(&conversion, 0)
        .reuse
        .iter()
        .map(|r| (r.model.clone(), r.relation.clone()))
        .collect()
}

#[test]
fn a_query_that_reproduces_a_model_is_flagged_equivalent_with_a_proof() {
    let conversion = plain(
        &two_part_project(),
        "CREATE TABLE reporting.paid AS SELECT id, customer_id, amount FROM shop.orders WHERE status = 'paid'",
    );
    let reuse = &model(&conversion, 0).reuse;
    let hit = reuse
        .iter()
        .find(|r| r.relation == "equivalent")
        .expect("an equivalent model");
    assert_eq!(hit.model, "acme.analytics.stg_paid");
    assert_eq!(hit.verdict, "proven");
    assert_eq!(hit.reference, "${ref(\"analytics\", \"stg_paid\")}");
    assert_eq!(
        hit.proposed_query,
        "SELECT id, customer_id, amount FROM ${ref(\"analytics\", \"stg_paid\")}"
    );
    assert!(hit.path.ends_with("stg_paid.sqlx"));
    // the generated file itself is not rewritten: the report proposes
    assert!(conversion.files[0]
        .contents
        .contains("${ref(\"shop\", \"orders\")}"));
}

#[test]
fn a_query_that_filters_a_wider_model_is_flagged_containing_with_a_proof() {
    let sql = "CREATE TABLE reporting.big AS SELECT id, amount FROM shop.orders o WHERE status = 'paid' AND amount > 10";
    let found = reuse_of(sql);
    // `stg_paid_big` returns exactly these rows; `stg_paid` holds all of them and more; `stg_live`
    // does too, but the prover does not show it (a membership list against an equality)
    assert_eq!(
        found,
        [
            (
                "acme.analytics.stg_paid_big".to_string(),
                "equivalent".to_string()
            ),
            (
                "acme.analytics.stg_paid".to_string(),
                "containing".to_string()
            ),
        ]
    );
    let conversion = plain(&two_part_project(), sql);
    let hit = &model(&conversion, 0).reuse[1];
    assert_eq!(hit.verdict, "proven");
    assert_eq!(hit.reference, "${ref(\"analytics\", \"stg_paid\")}");
    assert_eq!(
        hit.proposed_query,
        "SELECT id, amount\nFROM ${ref(\"analytics\", \"stg_paid\")} AS o\nWHERE status = 'paid' AND amount > 10"
    );
}

#[test]
fn a_model_that_differs_by_one_predicate_is_not_flagged() {
    // `stg_paid_big` keeps only amount > 10: it does not hold every paid order.
    let found = reuse_of(
        "CREATE TABLE reporting.paid AS SELECT id, customer_id, amount FROM shop.orders WHERE status = 'paid'",
    );
    assert!(
        !found
            .iter()
            .any(|(m, _)| m == "acme.analytics.stg_paid_big"),
        "{found:?}"
    );
    // a different literal
    let found = reuse_of(
        "CREATE TABLE reporting.shipped AS SELECT id, customer_id, amount FROM shop.orders WHERE status = 'shipped'",
    );
    assert!(
        !found.iter().any(|(m, r)| m == "acme.analytics.stg_paid"
            || (m == "acme.analytics.stg_paid_big" && r == "equivalent")),
        "{found:?}"
    );
    // the same predicates, one dropped
    let found = reuse_of(
        "CREATE TABLE reporting.big AS SELECT id, customer_id, amount FROM shop.orders WHERE status = 'paid' AND amount > 10",
    );
    assert!(
        found
            .iter()
            .any(|(m, r)| m == "acme.analytics.stg_paid_big" && r == "equivalent"),
        "{found:?}"
    );
    let found = reuse_of(
        "CREATE TABLE reporting.big AS SELECT id, customer_id, amount FROM shop.orders WHERE status = 'paid' AND amount > 5",
    );
    assert!(
        !found
            .iter()
            .any(|(m, r)| m == "acme.analytics.stg_paid_big" && r == "equivalent"),
        "{found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|(m, _)| m == "acme.analytics.stg_paid_big"),
        "{found:?}"
    );
}

#[test]
fn a_model_missing_a_needed_column_is_not_flagged() {
    // `stg_paid` has no `status` column: replacing the table by it cannot give the same result.
    let found = reuse_of(
        "CREATE TABLE reporting.t AS SELECT id FROM shop.orders WHERE status = 'paid' AND region = 'eu'",
    );
    assert!(found.is_empty(), "{found:?}");
}
