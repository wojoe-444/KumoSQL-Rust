//! Shared intermediate cube planning: roll-up proofs per measure type, pinned and existing cubes,
//! sharing against the naive plan, and generated workloads whose every derivation is re-proven.

use kumosql_analysis::cube_plan::{
    check_rollup, plan_cubes, CubePlan, CubePlanRequest, CubeSpec, TableDecl, CUBE_PLAN_REQUEST,
};
use serde_json::{json, Value};

const MARKER: &str = "private_marker";

fn tables() -> Vec<TableDecl> {
    serde_json::from_value(json!([
        {"name": "sales", "rows": 1000000, "distinct": {"store_id": 500, "product_id": 2000, "channel": 3, "customer_id": 50000}},
        {"name": "stores", "rows": 500, "key": ["store_id"], "distinct": {"region": 5, "subregion": 25}},
        {"name": "products", "rows": 2000, "key": ["product_id"], "distinct": {"category": 20}}
    ]))
    .unwrap()
}

fn stores_join() -> Value {
    json!({"dim": "stores", "on": [{"fact": "store_id", "dim": "store_id"}]})
}

fn products_join() -> Value {
    json!({"dim": "products", "on": [{"fact": "product_id", "dim": "product_id"}]})
}

fn spec(id: &str, joins: Value, group_by: Value, measures: Value) -> CubeSpec {
    serde_json::from_value(json!({
        "id": id, "fact": "sales", "joins": joins, "group_by": group_by, "measures": measures
    }))
    .unwrap()
}

fn sum(name: &str) -> Value {
    json!({"name": name, "agg": "sum", "column": "sales.amount"})
}

fn request(
    outputs: Vec<CubeSpec>,
    pinned: Vec<CubeSpec>,
    existing: Vec<CubeSpec>,
) -> CubePlanRequest {
    CubePlanRequest {
        request: CUBE_PLAN_REQUEST.into(),
        tables: tables(),
        outputs,
        pinned,
        existing,
        cost: Default::default(),
    }
}

#[test]
fn subregion_cube_serves_region_for_sum_count_min_max() {
    let fine = spec(
        "by_subregion",
        json!([stores_join()]),
        json!(["stores.region", "stores.subregion"]),
        json!([sum("net_sales"), {"name": "n", "agg": "count"},
               {"name": "lo", "agg": "min", "column": "sales.amount"},
               {"name": "hi", "agg": "max", "column": "sales.amount"}]),
    );
    let coarse = spec(
        "by_region",
        json!([stores_join()]),
        json!(["stores.region"]),
        json!([sum("net_sales"), {"name": "n", "agg": "count"},
               {"name": "lo", "agg": "min", "column": "sales.amount"},
               {"name": "hi", "agg": "max", "column": "sales.amount"}]),
    );
    let proof = check_rollup(&coarse, &fine, &tables()).unwrap();
    assert!(proof.late_joins.is_empty());
    for part in [
        "SUM(a.net_sales)",
        "SUM(a.n)",
        "MIN(a.lo)",
        "MAX(a.hi)",
        "GROUP BY a.stores__region",
    ] {
        assert!(proof.sql.contains(part), "{part}\n{}", proof.sql);
    }
    // Never the other way around.
    let reason = check_rollup(&fine, &coarse, &tables()).unwrap_err();
    assert!(reason.contains("stores.subregion"), "{reason}");
}

#[test]
fn avg_needs_sum_and_count_of_its_column() {
    let target = spec(
        "t",
        json!([stores_join()]),
        json!(["stores.region"]),
        json!([{"name": "avg_ticket", "agg": "avg", "column": "sales.amount"}]),
    );
    let only_avg = spec(
        "s",
        json!([stores_join()]),
        json!(["stores.region", "stores.subregion"]),
        json!([{"name": "avg_ticket", "agg": "avg", "column": "sales.amount"}]),
    );
    let reason = check_rollup(&target, &only_avg, &tables()).unwrap_err();
    assert!(reason.contains("AVG needs a SUM and a COUNT"), "{reason}");
    let parts = spec(
        "s",
        json!([stores_join()]),
        json!(["stores.region", "stores.subregion"]),
        json!([sum("s"), {"name": "c", "agg": "count", "column": "sales.amount"}]),
    );
    let proof = check_rollup(&target, &parts, &tables()).unwrap();
    assert!(
        proof.sql.contains("SUM(a.s) / NULLIF(SUM(a.c), 0)"),
        "{}",
        proof.sql
    );
    // COUNT(*) is not COUNT(column): NULLs would be counted.
    let star = spec(
        "s",
        json!([stores_join()]),
        json!(["stores.region", "stores.subregion"]),
        json!([sum("s"), {"name": "c", "agg": "count"}]),
    );
    assert!(check_rollup(&target, &star, &tables()).is_err());
    // At the same grain an AVG is copied.
    let same = spec(
        "s",
        json!([stores_join()]),
        json!(["stores.region"]),
        json!([{"name": "avg_ticket", "agg": "avg", "column": "sales.amount"}]),
    );
    assert!(check_rollup(&target, &same, &tables())
        .unwrap()
        .sql
        .contains("ANY_VALUE(a.avg_ticket)"));
}

#[test]
fn count_distinct_only_when_the_key_is_in_the_source_grain() {
    let target = spec(
        "t",
        json!([stores_join()]),
        json!(["stores.region"]),
        json!([{"name": "buyers", "agg": "count_distinct", "column": "sales.customer_id"}]),
    );
    let without = spec(
        "s",
        json!([stores_join()]),
        json!(["stores.region", "stores.subregion"]),
        json!([{"name": "buyers", "agg": "count_distinct", "column": "sales.customer_id"}]),
    );
    let reason = check_rollup(&target, &without, &tables()).unwrap_err();
    assert!(
        reason.contains("COUNT DISTINCT needs sales.customer_id"),
        "{reason}"
    );
    let with = spec(
        "s",
        json!([stores_join()]),
        json!(["stores.region", "sales.customer_id"]),
        json!([{"name": "n", "agg": "count"}]),
    );
    let proof = check_rollup(&target, &with, &tables()).unwrap();
    assert!(
        proof.sql.contains("COUNT(DISTINCT a.sales__customer_id)"),
        "{}",
        proof.sql
    );
}

#[test]
fn filters_must_be_implied_and_expressible_and_reasons_hold_no_values() {
    let filtered = |id: &str, group: Value, filters: Value, measures: Value| -> CubeSpec {
        serde_json::from_value(json!({"id": id, "fact": "sales", "group_by": group,
            "filters": filters, "measures": measures}))
        .unwrap()
    };
    let web = json!([{"column": "sales.channel", "op": "=", "value": MARKER}]);
    // The source filters rows the target needs.
    let source = filtered(
        "s",
        json!(["sales.store_id"]),
        web.clone(),
        json!([sum("x")]),
    );
    let target = filtered("t", json!(["sales.store_id"]), json!([]), json!([sum("x")]));
    let reason = check_rollup(&target, &source, &tables()).unwrap_err();
    assert!(
        reason.contains("sales.channel") && !reason.contains(MARKER),
        "{reason}"
    );
    // A target filter on a grain column is applied on the cube; elsewhere it is refused.
    let source = filtered(
        "s",
        json!(["sales.store_id", "sales.channel"]),
        json!([]),
        json!([sum("x")]),
    );
    let target = filtered(
        "t",
        json!(["sales.store_id"]),
        web.clone(),
        json!([sum("x")]),
    );
    let proof = check_rollup(&target, &source, &tables()).unwrap();
    assert!(
        proof.sql.contains("WHERE a.sales__channel = "),
        "{}",
        proof.sql
    );
    let narrow = filtered("s", json!(["sales.store_id"]), json!([]), json!([sum("x")]));
    let reason = check_rollup(&target, &narrow, &tables()).unwrap_err();
    assert!(
        reason.contains("filters on sales.channel") && !reason.contains(MARKER),
        "{reason}"
    );
    // A measure filter narrows an unfiltered source measure with CASE WHEN.
    let target = filtered(
        "t",
        json!(["sales.store_id"]),
        json!([]),
        json!([{"name": "web", "agg": "sum", "column": "sales.amount", "filters": web}]),
    );
    let proof = check_rollup(&target, &source, &tables()).unwrap();
    assert!(
        proof.sql.contains("SUM(CASE WHEN a.sales__channel = "),
        "{}",
        proof.sql
    );
}

#[test]
fn late_joins_and_row_changing_joins() {
    let by_store = spec("s", json!([]), json!(["sales.store_id"]), json!([sum("x")]));
    let by_region = spec(
        "t",
        json!([stores_join()]),
        json!(["stores.region"]),
        json!([sum("x")]),
    );
    let proof = check_rollup(&by_region, &by_store, &tables()).unwrap();
    assert_eq!(proof.late_joins, vec!["stores".to_string()]);
    assert!(proof
        .sql
        .contains("JOIN `stores` AS d_stores ON a.sales__store_id = d_stores.store_id"));
    // An inner join can drop fact rows: the source cannot serve a target without it.
    let joined = spec(
        "s",
        json!([stores_join()]),
        json!(["sales.store_id", "stores.region"]),
        json!([sum("x")]),
    );
    let total = spec("t", json!([]), json!(["sales.store_id"]), json!([sum("x")]));
    let reason = check_rollup(&total, &joined, &tables()).unwrap_err();
    assert!(reason.contains("drop or repeat"), "{reason}");
    // A left join on the dimension's key keeps every fact row once.
    let left = spec(
        "s",
        json!([{"dim": "stores", "kind": "left", "on": [{"fact": "store_id", "dim": "store_id"}]}]),
        json!(["sales.store_id", "stores.region"]),
        json!([sum("x")]),
    );
    assert!(check_rollup(&total, &left, &tables()).is_ok());
    // Different fact tables never derive.
    let other: CubeSpec = serde_json::from_value(json!({"id": "s", "fact": "returns",
        "group_by": ["returns.store_id"], "measures": [{"name": "x", "agg": "sum", "column": "returns.amount"}]})).unwrap();
    assert!(check_rollup(&total, &other, &tables())
        .unwrap_err()
        .contains("fact table"));
}

fn workload() -> Vec<CubeSpec> {
    vec![
        spec(
            "by_subregion",
            json!([stores_join()]),
            json!(["stores.region", "stores.subregion"]),
            json!([sum("net_sales")]),
        ),
        spec(
            "by_region",
            json!([stores_join()]),
            json!(["stores.region"]),
            json!([sum("net_sales")]),
        ),
        spec(
            "by_category",
            json!([products_join()]),
            json!(["products.category"]),
            json!([sum("net_sales")]),
        ),
        spec(
            "by_region_category",
            json!([stores_join(), products_join()]),
            json!(["stores.region", "products.category"]),
            json!([sum("net_sales")]),
        ),
    ]
}

fn assert_derivations_valid(req: &CubePlanRequest, plan: &CubePlan) {
    let mut sources: Vec<CubeSpec> = req.outputs.clone();
    sources.extend(req.existing.iter().cloned());
    sources.extend(plan.intermediates.iter().map(|c| c.spec.clone()));
    let find = |id: &str| {
        sources
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("source {id}"))
    };
    for out in &plan.outputs {
        let spec = req.outputs.iter().find(|s| s.id == out.id).unwrap();
        if out.source != "base" {
            check_rollup(spec, find(&out.source), &req.tables)
                .unwrap_or_else(|r| panic!("{} from {}: {r}", out.id, out.source));
        }
        assert!(out.cost <= out.naive_cost, "{}", out.id);
    }
    for cube in &plan.intermediates {
        if cube.source != "base" {
            check_rollup(&cube.spec, find(&cube.source), &req.tables).unwrap();
        }
    }
}

#[test]
fn sharing_beats_the_naive_plan() {
    let req = request(workload(), vec![], vec![]);
    let plan = plan_cubes(&req).unwrap();
    assert!(
        plan.planned_cost < plan.naive_cost,
        "{} vs {}",
        plan.planned_cost,
        plan.naive_cost
    );
    assert!((plan.savings - (plan.naive_cost - plan.planned_cost)).abs() < 1e-6);
    let from_base = plan.outputs.iter().filter(|o| o.source == "base").count();
    assert!(from_base <= 1, "{:#?}", plan.outputs);
    // by_region rolls up from a finer cube, never from the base tables.
    assert_ne!(
        plan.outputs
            .iter()
            .find(|o| o.id == "by_region")
            .unwrap()
            .source,
        "base"
    );
    assert_derivations_valid(&req, &plan);
    assert!(!plan.executed);
}

#[test]
fn pinned_cubes_are_built_and_planned_around() {
    let mut pinned = spec(
        "pinned_by_store",
        json!([]),
        json!(["sales.store_id", "sales.product_id"]),
        json!([sum("net_sales")]),
    );
    pinned.rows = Some(50_000.0);
    let req = request(workload(), vec![pinned], vec![]);
    let plan = plan_cubes(&req).unwrap();
    let cube = plan
        .intermediates
        .iter()
        .find(|c| c.kind == "pinned")
        .expect("pinned cube");
    assert_eq!(cube.spec.id, "pinned_by_store");
    assert!(plan.pinned_cost > 0.0);
    assert!(
        !cube.serves.is_empty(),
        "the plan reads the pinned cube: {:#?}",
        plan.outputs
    );
    assert_derivations_valid(&req, &plan);
    // Even a useless pinned cube is built.
    let useless: CubeSpec = serde_json::from_value(json!({"id": "web_only", "fact": "sales",
        "filters": [{"column": "sales.channel", "op": "=", "value": "web"}],
        "group_by": ["sales.channel"], "measures": [sum("x")]}))
    .unwrap();
    let plan = plan_cubes(&request(workload(), vec![useless], vec![])).unwrap();
    assert!(plan
        .intermediates
        .iter()
        .any(|c| c.spec.id == "web_only" && c.serves.is_empty()));
    assert!(plan
        .refusals
        .iter()
        .any(|r| r.source == "web_only" && r.reason.contains("sales.channel")));
}

#[test]
fn existing_cubes_are_free_sources() {
    let mut existing = spec(
        "daily_by_store",
        json!([]),
        json!(["sales.store_id", "sales.product_id"]),
        json!([sum("net_sales")]),
    );
    existing.rows = Some(50_000.0);
    let req = request(workload(), vec![], vec![existing]);
    let plan = plan_cubes(&req).unwrap();
    assert!(
        plan.outputs.iter().all(|o| o.source != "base"),
        "{:#?}",
        plan.outputs
    );
    assert!(plan.existing[0].serves.len() >= 2);
    assert_derivations_valid(&req, &plan);
}

#[test]
fn bad_requests_are_refused_by_position() {
    let mut req = request(workload(), vec![], vec![]);
    req.outputs[1].group_by = vec![format!("{MARKER}.column")];
    let error = plan_cubes(&req).unwrap_err().to_string();
    assert!(
        error.starts_with("outputs[1].group_by[0]") && !error.contains(MARKER),
        "{error}"
    );
    let mut req = request(workload(), vec![], vec![]);
    req.outputs[2].id = req.outputs[0].id.clone();
    assert!(plan_cubes(&req)
        .unwrap_err()
        .to_string()
        .contains("outputs[2].id"));
    let mut req = request(workload(), vec![], vec![]);
    req.request = "kumosql/cube-plan-request/v2".into();
    assert!(plan_cubes(&req).is_err());
}

/// A deterministic generator for synthetic workloads.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

fn generated(count: usize, seed: u64) -> Vec<CubeSpec> {
    let mut rng = Lcg(seed);
    let columns = [
        ("stores", "stores.region"),
        ("stores", "stores.subregion"),
        ("products", "products.category"),
        ("", "sales.channel"),
        ("", "sales.store_id"),
    ];
    let measures = [
        sum("net_sales"),
        json!({"name": "orders", "agg": "count"}),
        json!({"name": "low", "agg": "min", "column": "sales.amount"}),
        json!({"name": "high", "agg": "max", "column": "sales.amount"}),
        json!({"name": "avg_ticket", "agg": "avg", "column": "sales.amount"}),
        json!({"name": "buyers", "agg": "count_distinct", "column": "sales.customer_id"}),
        json!({"name": "web", "agg": "sum", "column": "sales.amount",
               "filters": [{"column": "sales.channel", "op": "in", "value": ["web", "app"]}]}),
    ];
    (0..count)
        .map(|i| {
            let mut group = std::collections::BTreeSet::new();
            for _ in 0..1 + rng.next(3) {
                group.insert(columns[rng.next(columns.len())]);
            }
            let mut joins = vec![];
            if group.iter().any(|(d, _)| *d == "stores") {
                joins.push(stores_join());
            }
            if group.iter().any(|(d, _)| *d == "products") {
                joins.push(products_join());
            }
            let mut picked = std::collections::BTreeSet::new();
            for _ in 0..1 + rng.next(3) {
                picked.insert(rng.next(measures.len()));
            }
            let mut value = json!({
                "id": format!("out_{i}"), "fact": "sales", "joins": joins,
                "group_by": group.iter().map(|(_, c)| *c).collect::<Vec<_>>(),
                "measures": picked.iter().map(|&m| measures[m].clone()).collect::<Vec<_>>(),
            });
            if rng.next(4) == 0 {
                value["filters"] =
                    json!([{"column": "sales.channel", "op": "!=", "value": "store"}]);
            }
            serde_json::from_value(value).unwrap()
        })
        .collect()
}

#[test]
fn generated_workloads_never_cost_more_and_every_derivation_is_proven() {
    for (count, seed) in [(20, 7), (30, 11), (40, 23)] {
        let req = request(generated(count, seed), vec![], vec![]);
        let plan = plan_cubes(&req).unwrap();
        assert!(
            plan.planned_cost <= plan.naive_cost + 1e-6,
            "{count}: {} > {}",
            plan.planned_cost,
            plan.naive_cost
        );
        assert_eq!(plan.outputs.len(), count);
        assert_derivations_valid(&req, &plan);
        // Deterministic.
        let again = plan_cubes(&req).unwrap();
        assert_eq!(
            serde_json::to_string(&plan).unwrap(),
            serde_json::to_string(&again).unwrap()
        );
    }
}

#[test]
fn generated_workload_with_pinned_and_existing_cubes() {
    let pinned = spec(
        "pinned_fine",
        json!([]),
        json!(["sales.store_id", "sales.channel", "sales.customer_id"]),
        json!([sum("net_sales"), {"name": "orders", "agg": "count"}]),
    );
    let existing = spec(
        "existing_fine",
        json!([stores_join()]),
        json!(["stores.region", "sales.channel"]),
        json!([sum("net_sales")]),
    );
    let req = request(generated(25, 3), vec![pinned], vec![existing]);
    let plan = plan_cubes(&req).unwrap();
    assert!(plan.intermediates.iter().any(|c| c.kind == "pinned"));
    assert!(plan.planned_cost - plan.pinned_cost <= plan.naive_cost + 1e-6);
    assert_derivations_valid(&req, &plan);
}

#[test]
fn cost_overrides_change_the_plan() {
    // With a huge fixed cost per intermediate, nothing shared is worth building.
    let mut req = request(workload(), vec![], vec![]);
    req.cost.materialize_fixed = 1e12;
    let plan = plan_cubes(&req).unwrap();
    assert!(plan.intermediates.is_empty());
    assert!(plan.planned_cost <= plan.naive_cost);
    assert_derivations_valid(&req, &plan);
}
