use std::collections::BTreeSet;

use kumosql_analysis::expression_search::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

fn project(models: &[(&str, &str)], sources: &[&str]) -> Pipeline {
    let models: Vec<Model> = models
        .iter()
        .map(|(n, sql)| Model::new(Target::new("p", "ds", *n), ModelKind::View, *sql))
        .collect();
    let sources: Vec<Target> = sources
        .iter()
        .map(|n| Target::new("p", "src", *n))
        .collect();
    Pipeline::new(models, sources, SourceSchema::new())
}

fn ladder_models() -> Vec<(&'static str, &'static str)> {
    vec![
        ("a", "SELECT id, CASE WHEN code = 'GOLD' THEN 30 WHEN code = 'SILVER' THEN 20 WHEN code = 'BRONZE' THEN 10 ELSE NULL END AS n FROM `p.src.events`"),
        ("b", "SELECT id, CASE e.code WHEN 'BRONZE' THEN 10 WHEN 'SILVER' THEN 20 WHEN 'GOLD' THEN 30 END AS num FROM `p.src.events` AS e"),
        ("c", "select id,\n case\n when e.code in ('SILVER') then 20\n when ('GOLD' = e.code) then 30\n when code = 'BRONZE' then 10\n end as parsed\n FROM `p.src.events` e"),
        ("d", "SELECT id, CASE WHEN code = 'GOLD' THEN NULL WHEN code = 'SILVER' THEN 20 WHEN code = 'BRONZE' THEN 10 END AS n FROM `p.src.events`"),
        ("e", "SELECT id, COALESCE(CASE code WHEN 'GOLD' THEN NULL WHEN 'SILVER' THEN 20 WHEN 'BRONZE' THEN 10 END, 0) AS n2 FROM `p.src.events`"),
        ("f", "SELECT id, CASE WHEN code = 'GOLD' THEN 30 WHEN code = 'SILVER' THEN 20 WHEN code = 'BRONZE' THEN 10 END AS n FROM `p.src.events`"),
        ("short", "SELECT id, CASE WHEN code = 'SILVER' THEN 20 WHEN code = 'BRONZE' THEN 10 END AS n FROM `p.src.events`"),
        ("other", "SELECT id, CASE WHEN code = 'Z' THEN 10 END AS n FROM `p.src.events`"),
    ]
}

const LADDER: &str = "CASE WHEN x.code = 'GOLD' THEN 30 WHEN x.code = 'SILVER' THEN 20 WHEN x.code = 'BRONZE' THEN 10 END";

fn models_of(g: &Group) -> BTreeSet<String> {
    g.models().into_iter().collect()
}

#[test]
fn copies_of_a_case_ladder_are_counted_and_variants_named() {
    let p = project(&ladder_models(), &["events"]);
    let index = build_index(&p, None);
    let query = prepare(&index, LADDER).unwrap();
    let result = search(&index, &query);
    let sizes: Vec<usize> = result.variants.iter().map(|v| v.copies.len()).collect();
    assert_eq!(sizes, vec![4, 2], "{:#?}", result.variants);
    let first = &result.variants[0];
    assert!(first.same_as_yours);
    assert_eq!(
        models_of(first),
        ["p.ds.a", "p.ds.b", "p.ds.c", "p.ds.f"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
    assert!(
        first
            .differs
            .iter()
            .any(|d| d.contains("'GOLD' maps to 30 (NULL in variant")),
        "{:?}",
        first.differs
    );
    assert!(result.variants[1]
        .differs
        .iter()
        .any(|d| d.contains("'GOLD' maps to NULL (30 in variant")));
    let places: BTreeSet<String> = result
        .variants
        .iter()
        .flat_map(|v| v.copies.iter().map(|c| c.place.clone()))
        .collect();
    assert!(
        places.contains("column n") && places.contains("column n2"),
        "{places:?}"
    );
    // the shorter ladder is partial, never equal
    assert_eq!(result.others.len(), 1);
    assert_eq!(result.others[0].relation, "partial");
    assert_eq!(result.others[0].models(), vec!["p.ds.short"]);
    assert!(result.others[0]
        .differs
        .iter()
        .any(|d| d.contains("lacks 'GOLD'")));
}

#[test]
fn asked_the_other_way_round_long_ladders_extend() {
    let p = project(&ladder_models(), &["events"]);
    let index = build_index(&p, None);
    let query = prepare(
        &index,
        "CASE WHEN code = 'SILVER' THEN 20 WHEN code = 'BRONZE' THEN 10 END",
    )
    .unwrap();
    let result = search(&index, &query);
    assert_eq!(result.variants.len(), 1);
    assert_eq!(result.variants[0].models(), vec!["p.ds.short"]);
    assert!(result.others.iter().all(|o| o.relation == "extends"));
    assert_eq!(
        result.others.iter().map(|o| o.copies.len()).sum::<usize>(),
        6
    );
}

#[test]
fn branch_order_matters_when_conditions_overlap() {
    let p = project(
        &[
            ("one", "SELECT CASE WHEN amount > 100 THEN 'big' WHEN amount > 10 THEN 'mid' ELSE 'small' END AS band FROM `p.src.t`"),
            ("two", "SELECT CASE WHEN amount > 10 THEN 'mid' WHEN amount > 100 THEN 'big' ELSE 'small' END AS band FROM `p.src.t`"),
            ("three", "SELECT case when amount>100 then 'big' when amount>10 then 'mid' else 'small' end AS band FROM `p.src.t`"),
        ],
        &["t"],
    );
    let index = build_index(&p, None);
    let query = prepare(
        &index,
        "CASE WHEN amount > 100 THEN 'big' WHEN amount > 10 THEN 'mid' ELSE 'small' END",
    )
    .unwrap();
    let result = search(&index, &query);
    assert_eq!(
        result
            .variants
            .iter()
            .map(|v| v.copies.len())
            .sum::<usize>(),
        3
    );
    assert_eq!(result.variants.len(), 2);
    assert!(result
        .variants
        .iter()
        .flat_map(|v| v.differs.iter())
        .any(|d| d.contains("branch order differs and it matters")));
}

#[test]
fn other_computations_in_where_joins_and_aggregates() {
    let p = project(
        &[
            ("f1", "SELECT SUM(IF(status = \"paid\", amount, 0)) AS paid FROM `p.src.t` GROUP BY region"),
            ("f2", "SELECT region, SUM(IF(a.status = \"refunded\", a.amount, 0)) AS r, SUM(IF(a.status = \"paid\", a.amount, 0)) AS paid2 FROM `p.src.t` AS a GROUP BY region"),
            ("f3", "SELECT 1 AS k FROM `p.src.t` AS a JOIN `p.src.u` AS b ON LOWER(a.email) = LOWER(b.email) WHERE SAFE_CAST(a.n AS INT64) > 5"),
            ("f4", "SELECT 1 AS k FROM `p.src.t` WHERE SAFE_CAST(n AS INT64) > 7 AND LOWER(email) = LOWER(email)"),
        ],
        &["t", "u"],
    );
    let index = build_index(&p, None);
    let result = search(
        &index,
        &prepare(&index, "IF(t.status = 'paid', t.amount, 0)").unwrap(),
    );
    let sizes: Vec<usize> = result.variants.iter().map(|v| v.copies.len()).collect();
    assert_eq!(sizes, vec![2, 1], "{:#?}", result.variants);
    assert!(
        result.variants[1]
            .differs
            .iter()
            .any(|d| d == "literal 'refunded' ('paid' in variant 1)"),
        "{:?}",
        result.variants[1].differs
    );
    let result = search(
        &index,
        &prepare(&index, "SAFE_CAST(a.n AS INT64) > 5").unwrap(),
    );
    assert_eq!(result.variants.len(), 2);
    assert!(result
        .variants
        .iter()
        .flat_map(|v| v.copies.iter())
        .any(|c| c.place.contains("WHERE")));
    let result = search(
        &index,
        &prepare(&index, "LOWER(x.email) = LOWER(y.email)").unwrap(),
    );
    assert!(result
        .variants
        .iter()
        .flat_map(|v| v.copies.iter())
        .any(|c| c.place.contains("JOIN ON")));
}

#[test]
fn nothing_matches_and_unreadable_models_are_listed() {
    let p = project(
        &[
            ("ok", "SELECT UPPER(TRIM(name)) AS n FROM `p.src.t`"),
            ("bad", "SELECT FROM WHERE (("),
        ],
        &["t"],
    );
    let index = build_index(&p, None);
    assert_eq!(
        index.unread.get("p.ds.bad").map(String::as_str),
        Some("unparsed_model")
    );
    let result = search(&index, &prepare(&index, "UPPER(TRIM(name))").unwrap());
    assert_eq!(
        result
            .variants
            .iter()
            .map(|v| v.copies.len())
            .sum::<usize>(),
        1
    );
    let result = search(
        &index,
        &prepare(
            &index,
            "CASE WHEN code = 'Q' THEN 1 WHEN code = 'R' THEN 2 END",
        )
        .unwrap(),
    );
    assert!(result.variants.is_empty());
}

#[test]
fn refuses_what_it_cannot_search() {
    let p = project(&ladder_models(), &["events"]);
    let index = build_index(&p, None);
    let long = "x".repeat(6000);
    for bad in [
        "SELECT 1",
        "customer_id",
        "42",
        "CASE WHEN ((",
        long.as_str(),
        "",
    ] {
        assert!(prepare(&index, bad).is_err(), "{bad}");
    }
}

#[test]
fn saved_index_is_plain_json_and_reused_for_unchanged_models() {
    let models = ladder_models();
    let p = project(&models, &["events"]);
    let index = build_index(&p, None);
    let saved: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&index.to_json()).unwrap()).unwrap();
    assert_eq!(saved["format"], FORMAT);
    assert_eq!(saved["models"].as_object().unwrap().len(), 8);

    let again = project(&models, &["events"]);
    let mut built: Vec<String> = Vec::new();
    let reused = build_index_with(&again, Some(&saved), &mut |m, t, memo| {
        built.push(m.key());
        model_part(m, t, Some(memo))
    });
    assert!(built.is_empty());
    assert_eq!(reused.to_json(), saved);

    let mut changed = models.clone();
    changed[3].1 = "SELECT id, CASE WHEN code = 'GOLD' THEN 31 WHEN code = 'SILVER' THEN 20 WHEN code = 'BRONZE' THEN 10 END AS n FROM `p.src.events`";
    let edited = project(&changed, &["events"]);
    let _ = build_index_with(&edited, Some(&saved), &mut |m, t, memo| {
        built.push(m.key());
        model_part(m, t, Some(memo))
    });
    assert_eq!(built, vec!["p.ds.d"]);
    built.clear();
    let older = serde_json::json!({"format": "older", "models": saved["models"]});
    let _ = build_index_with(&again, Some(&older), &mut |m, t, memo| {
        built.push(m.key());
        model_part(m, t, Some(memo))
    });
    assert_eq!(built.len(), 8);
    let query = prepare(&reused, LADDER).unwrap();
    let sizes: Vec<usize> = search(&reused, &query)
        .variants
        .iter()
        .map(|v| v.copies.len())
        .collect();
    assert_eq!(sizes, vec![4, 2]);
}
