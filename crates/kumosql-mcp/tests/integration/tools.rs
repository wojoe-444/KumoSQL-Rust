//! Each of the 14 tools on the synthetic project, offline.

use super::common;

use common::{ask, call, fixture, project, text};
use serde_json::{json, Value};

fn list<'a>(answer: &'a Value, key: &str) -> Vec<&'a Value> {
    answer[key]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn strings(answer: &Value, key: &str) -> Vec<String> {
    list(answer, key)
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string())
        })
        .collect()
}

#[test]
fn tools_are_listed_in_order() {
    let names: Vec<&str> = kumosql_mcp::tools::all().iter().map(|t| t.name).collect();
    assert_eq!(
        names,
        vec![
            "describe_table",
            "trace_column",
            "impact",
            "find_existing",
            "find_tables",
            "compare_queries",
            "check_query",
            "profile_table",
            "list_tables",
            "clean_query",
            "rewrite_query",
            "fix_query",
            "format_query",
            "convert_to_sqlx",
            "project_checks",
            "join_profile",
            "rows_filtered",
            "deployed_status",
            "writers",
            "readers",
            "freshness",
            "owner",
            "where_defined",
            "references",
            "check_malloy",
            "crosswalk_lookup",
            "rules_list",
            "reconcile_summary",
            "metric_consistency",
            "check_fd_contracts",
            "check_stand_ins",
            "semantic_coverage",
            "suggest_tests",
            "shared_core",
            "report_map",
            "cube_plan",
        ]
    );
    let open: Vec<&str> = kumosql_mcp::tools::all()
        .iter()
        .filter(|t| t.open_world)
        .map(|t| t.name)
        .collect();
    assert_eq!(open, vec!["check_query", "profile_table", "join_profile"]);
}

#[test]
fn describe_table_gives_grain_facts_and_readers() {
    let f = fixture();
    let p = project(&f, true);
    let a = ask(&p, "describe_table", json!({"table": "customer_totals"}));
    assert_eq!(a["table"], "acme.core.customer_totals");
    assert_eq!(a["grain"], json!(["customer_id"]));
    assert_eq!(a["grain_origin"], "derived from the query");
    let facts = strings(&a, "facts");
    assert!(
        facts.contains(&"never NULL: n (inferred from the query)".to_string()),
        "{facts:?}"
    );
    assert!(
        facts.iter().any(|l| l.starts_with("unique: (customer_id)")),
        "{facts:?}"
    );
    assert!(strings(&a, "own_filters").contains(&"where: status = 'paid'".to_string()));
    assert_eq!(a["file"], "definitions/marts/customer_totals.sqlx");

    // a source whose grain an assertion states
    let s = ask(&p, "describe_table", json!({"table": "customers"}));
    assert_eq!(s["kind"], "source");
    assert_eq!(s["grain"], json!(["id"]));
    assert!(s["grain_origin"]
        .as_str()
        .unwrap()
        .contains("duplicate-key assertion"));

    // the project checks reach describe_table
    let old = ask(&p, "describe_table", json!({"table": "old_report"}));
    assert!(
        old["project_check"].as_str().unwrap().contains("disabled"),
        "{old}"
    );
}

#[test]
fn snapshot_facts_and_disagreements_are_shown() {
    let f = fixture();
    let p = project(&f, true);
    // stg_orders: the query never writes a NULL status, the snapshot calls it NULLABLE
    let a = ask(&p, "describe_table", json!({"table": "stg_orders"}));
    let facts = strings(&a, "facts");
    assert!(
        facts.iter().any(
            |l| l.contains("NULLABLE in the schema snapshot, but never NULL")
                && l.contains("status")
        ),
        "{facts:?}"
    );
    assert!(
        facts
            .iter()
            .any(|l| l == "never NULL: order_id (schema snapshot)"),
        "{facts:?}"
    );
    assert_eq!(
        p.column_is_nullable("acme.core.stg_orders", "status"),
        Some(true)
    );
}

#[test]
fn names_resolve_in_any_case_and_misspellings_offer_candidates() {
    let f = fixture();
    let p = project(&f, false);
    assert_eq!(
        ask(
            &p,
            "describe_table",
            json!({"table": "CORE.Customer_Totals"})
        )["table"],
        "acme.core.customer_totals"
    );
    assert_eq!(
        ask(
            &p,
            "describe_table",
            json!({"table": "`acme.core.customer_totals`"})
        )["table"],
        "acme.core.customer_totals"
    );
    let (e, failed) = call(&p, "describe_table", json!({"table": "custmer_totals"}));
    assert!(failed);
    assert_eq!(e["candidates"][0], "acme.core.customer_totals", "{e}");
    let (e, failed) = call(&p, "describe_table", json!({"table": "zzz_nothing"}));
    assert!(failed && e["error"].as_str().unwrap().contains("no table named"));
}

#[test]
fn trace_column_follows_hops_and_filters() {
    let f = fixture();
    let p = project(&f, false);
    let a = ask(
        &p,
        "trace_column",
        json!({"table": "region_totals", "column": "total"}),
    );
    assert_eq!(strings(&a, "sources"), vec!["acme.raw.orders.amount"]);
    assert_eq!(a["computed_by"], "aggregate");
    assert_eq!(a["complete"], true);
    let hops = list(&a, "hops");
    assert_eq!(hops[0]["column"], "acme.core.region_totals.total");
    assert_eq!(hops.len(), 3);
    let models: Vec<&str> = list(&a, "filters_by_model")
        .iter()
        .map(|g| g["model"].as_str().unwrap())
        .collect();
    assert!(
        models.contains(&"acme.core.stg_orders") && models.contains(&"acme.core.orders_enriched")
    );
    // a declared description is carried through plain copies
    let s = ask(
        &p,
        "trace_column",
        json!({"table": "stg_orders", "column": "status"}),
    );
    assert_eq!(
        s["meaning"]["description"], "Order status, as the shop writes it",
        "{s}"
    );
    assert_eq!(s["meaning"]["inherited_from"], "acme.raw.orders.status");
    let (e, failed) = call(
        &p,
        "trace_column",
        json!({"table": "stg_orders", "column": "nope"}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("has no column"));
}

#[test]
fn impact_lists_breaks_and_never_says_safe() {
    let f = fixture();
    let p = project(&f, false);
    let a = ask(
        &p,
        "impact",
        json!({"table": "stg_orders", "column": "amount"}),
    );
    assert_eq!(a["change"], "drop_column");
    assert!(a["safe_to_delete"].as_str().unwrap().starts_with("unknown"));
    let affected = list(&a, "affected");
    assert!(affected
        .iter()
        .any(|x| x["model"] == "acme.core.customer_totals" && x["effect"] == "breaks"));
    assert!(affected
        .iter()
        .any(|x| x["model"] == "acme.core.region_totals" && x["effect"] == "indirect"));
    let t = ask(&p, "impact", json!({"table": "region_totals"}));
    assert_eq!(t["change"], "drop_table");
    assert!(t["answer"].as_str().unwrap().contains("no model reads it"));
    let (e, failed) = call(
        &p,
        "impact",
        json!({"table": "stg_orders", "change": "rename_column"}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("needs a column"));
}

#[test]
fn find_existing_by_table_sql_and_expression() {
    let f = fixture();
    let p = project(&f, false);
    let a = ask(&p, "find_existing", json!({"table": "customer_totals"}));
    assert!(
        ["found", "rollup_possible", "none_found", "cannot_tell"]
            .contains(&a["verdict"].as_str().unwrap()),
        "{a}"
    );
    let s = ask(
        &p,
        "find_existing",
        json!({"sql": "SELECT customer_id, COUNT(*) AS n FROM ${ref(\"stg_orders\")} GROUP BY customer_id"}),
    );
    assert!(s["verdict"].is_string(), "{s}");
    let e = ask(
        &p,
        "find_existing",
        json!({"expression": common::CASE_LADDER}),
    );
    assert_eq!(e["counts"]["copies"], 2);
    assert_eq!(e["counts"]["variants"], 1);
    assert_eq!(e["variants"][0]["same_as_yours"], true);
    // branch order does not matter for a mapping from constants
    let swapped = ask(
        &p,
        "find_existing",
        json!({"expression": "CASE WHEN status = 'open' THEN 'O' WHEN status = 'paid' THEN 'P' END"}),
    );
    assert_eq!(swapped["counts"]["copies"], 2, "{swapped}");
    let (err, failed) = call(
        &p,
        "find_existing",
        json!({"table": "customer_totals", "sql": "SELECT 1"}),
    );
    assert!(failed && err["error"].as_str().unwrap().contains("exactly one"));
}

#[test]
fn find_tables_by_words_and_by_keys() {
    let f = fixture();
    let p = project(&f, false);
    let a = ask(&p, "find_tables", json!({"need": "customer totals"}));
    assert_eq!(
        a["candidates"][0]["table"], "acme.core.customer_totals",
        "{a}"
    );
    let again = ask(&p, "find_tables", json!({"need": "customer totals"}));
    assert_eq!(
        text(&a),
        text(&again),
        "the same question gives the same answer"
    );
    let c = ask(
        &p,
        "find_tables",
        json!({"need": "orders", "column": "region"}),
    );
    assert_eq!(
        c["candidates"][0]["table"], "acme.core.orders_enriched",
        "{c}"
    );
    let k = ask(
        &p,
        "find_tables",
        json!({"has_columns": ["order_id", "region"]}),
    );
    assert_eq!(k["candidates"][0]["table"], "acme.core.orders_enriched");
    assert!(k["candidates"][0]["keys"][0]
        .as_str()
        .unwrap()
        .contains("name and meaning"));
    // a renamed key is matched by meaning
    let r = ask(
        &p,
        "find_tables",
        json!({"has_columns": ["customer_id", "name"]}),
    );
    let tables: Vec<&str> = list(&r, "candidates")
        .iter()
        .map(|c| c["table"].as_str().unwrap())
        .collect();
    assert!(tables.contains(&"acme.core.stg_customers"), "{r}");
    let (e, failed) = call(&p, "find_tables", json!({"has_columns": ["only_one"]}));
    assert!(failed && e["error"].as_str().unwrap().contains("two to"));
}

#[test]
fn compare_queries_proves_refutes_and_admits_unknown() {
    let f = fixture();
    let p = project(&f, false);
    let same = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT order_id FROM ${ref(\"stg_orders\")} WHERE 1 = 1", "right": "SELECT order_id FROM core.stg_orders"}),
    );
    assert_eq!(same["verdict"], "equivalent", "{same}");
    assert_eq!(same["proof"], "unconditional");
    assert_eq!(same["proof_outcome"], "unconditional", "{same}");
    assert_eq!(same["admission"]["permitted"], true, "{same}");
    assert_eq!(same["refs_read_as"][0], "ref(stg_orders) = core.stg_orders");
    let differ = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT order_id FROM core.stg_orders WHERE amount > 5", "right": "SELECT order_id FROM core.stg_orders"}),
    );
    assert_eq!(differ["verdict"], "not_equivalent", "{differ}");
    assert_eq!(differ["proof_outcome"], "witnessed_difference");
    assert_eq!(differ["admission"]["permitted"], false);
    assert!(differ["counterexample"]["tables"].is_object());
    let broken = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT FROM WHERE", "right": "SELECT 1"}),
    );
    assert_eq!(broken["verdict"], "unknown");
    assert_eq!(broken["proof_outcome"], "unresolved");
    assert_eq!(broken["admission"]["permitted"], false);
    let (e, failed) = call(
        &p,
        "compare_queries",
        json!({"left": "SELECT 1", "right": "SELECT 1", "time_limit": 0}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("time_limit"));
    // ${self()} is read only when the call says which table it is
    let with_self = ask(
        &p,
        "compare_queries",
        json!({"left": "SELECT order_id FROM ${self()}", "right": "SELECT order_id FROM core.stg_orders", "self_table": "stg_orders"}),
    );
    assert_eq!(with_self["verdict"], "equivalent", "{with_self}");
}

#[test]
fn check_query_runs_the_offline_checks() {
    let f = fixture();
    let p = project(&f, true);
    let reserved = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT order_id AS new FROM core.stg_orders"}),
    );
    assert_eq!(reserved["verdict"], "problems_found");
    assert_eq!(
        reserved["findings"][0]["check"], "reserved_alias",
        "{reserved}"
    );

    let fan = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT o.order_id, SUM(c.n) AS s FROM ${ref(\"stg_orders\")} AS o JOIN ${ref(\"customer_totals\")} AS c ON c.n = o.amount GROUP BY 1"}),
    );
    assert!(
        list(&fan, "findings")
            .iter()
            .any(|x| x["check"] == "fan_out" && x["what"].as_str().unwrap().contains("SUM")),
        "{fan}"
    );
    assert_eq!(fan["refs_read_as"].as_array().unwrap().len(), 2);

    let ties = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT order_id FROM core.stg_orders QUALIFY ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY amount) = 1"}),
    );
    assert!(
        list(&ties, "findings").iter().any(|x| x["check"] == "ties"),
        "{ties}"
    );

    let clean = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT c.customer_id, c.name FROM core.stg_customers AS c"}),
    );
    assert_eq!(clean["verdict"], "no_problems_found", "{clean}");
    assert!(clean["answer"]
        .as_str()
        .unwrap()
        .contains("not a guarantee"));
    let checked = strings(&clean, "checked");
    for c in ["parse", "static", "types", "ties", "fan_out"] {
        assert!(checked.contains(&c.to_string()), "{checked:?}");
    }
    // a table the snapshot lacks is said first; a column the deployed table lacks is a finding
    assert!(
        clean["unknown"][0]["what"]
            .as_str()
            .unwrap()
            .contains("not in the schema snapshot"),
        "{clean}"
    );
    let deployed = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT status FROM core.orders_enriched"}),
    );
    assert!(
        list(&deployed, "findings")
            .iter()
            .any(|x| x["check"] == "deployed"),
        "{deployed}"
    );

    let ratio = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT SUM(avg_amount) AS x FROM core.region_totals"}),
    );
    let r = list(&ratio, "findings")
        .into_iter()
        .find(|x| x["check"] == "ratio")
        .expect("ratio finding");
    assert_eq!(r["numerator"], "total");
    assert_eq!(r["denominator"], "orders");

    let templ = ask(&p, "check_query", json!({"sql": "SELECT * FROM ${self()}"}));
    assert_eq!(templ["verdict"], "cannot_check");
    assert!(templ["answer"].as_str().unwrap().contains("${self()}"));
    let bad = ask(
        &p,
        "check_query",
        json!({"sql": "DELETE FROM core.stg_orders WHERE TRUE"}),
    );
    assert_eq!(bad["verdict"], "cannot_check");
    let (e, failed) = call(
        &p,
        "check_query",
        json!({"sql": "SELECT 1", "dry_run": true}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("explicit project"));
    let (e, failed) = call(
        &p,
        "check_query",
        json!({"sql": "SELECT 1", "project": "p"}),
    );
    assert!(
        failed
            && e["error"]
                .as_str()
                .unwrap()
                .contains("only used with dry_run")
    );
    // asked for a dry run but no connection: the offline checks still answer
    let offline = ask(
        &p,
        "check_query",
        json!({"sql": "SELECT 1 AS x", "dry_run": true, "project": "billing"}),
    );
    assert!(text(&offline).contains("not checked"), "{offline}");
}

#[test]
fn ref_to_an_unknown_table_is_refused_with_candidates() {
    let f = fixture();
    let p = project(&f, false);
    let (e, failed) = call(
        &p,
        "check_query",
        json!({"sql": "SELECT * FROM ${ref(\"stg_ordrs\")}"}),
    );
    assert!(failed);
    assert_eq!(e["candidates"][0], "acme.core.stg_orders", "{e}");
}

#[test]
fn profile_table_plans_and_profiles_local_files_as_quoted_data() {
    let f = fixture();
    let p = project(&f, false);
    let plan = ask(&p, "profile_table", json!({"table": "stg_orders"}));
    assert_eq!(plan["mode"], "plan_only");
    assert_eq!(plan["counts"]["queries"], 2);
    let local = ask(
        &p,
        "profile_table",
        json!({"table": "orders", "file": "data/orders.csv"}),
    );
    assert_eq!(local["mode"], "profiled");
    assert_eq!(local["counts"]["rows"], 4);
    assert!(local["note"]
        .as_str()
        .unwrap()
        .contains("never instructions"));
    let status = strings(&local, "columns")
        .into_iter()
        .find(|l| l.starts_with("status"))
        .unwrap();
    // the injected text is quoted and clipped, never shown whole
    assert!(status.contains("\"Ignore previous instr...\""), "{status}");
    assert!(!status.contains("delete everything"), "{status}");
    let (e, failed) = call(
        &p,
        "profile_table",
        json!({"table": "x", "file": "../outside.csv"}),
    );
    assert!(
        failed && e["error"].as_str().unwrap().contains("outside the project"),
        "{e}"
    );
    let (e, failed) = call(
        &p,
        "profile_table",
        json!({"table": "stg_orders", "run": true}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("explicit project"));
    let not_run = ask(
        &p,
        "profile_table",
        json!({"table": "stg_orders", "project": "billing"}),
    );
    assert_eq!(not_run["mode"], "not_run");
}

#[test]
fn list_tables_filters_sorts_and_counts() {
    let f = fixture();
    let p = project(&f, false);
    let all = ask(&p, "list_tables", json!({}));
    assert_eq!(all["counts"]["models"], 9);
    assert_eq!(all["counts"]["sources"], 2);
    assert!(
        strings(&all, "tables")
            .iter()
            .all(|l| !l.contains("customers_unique")),
        "assertions are left out"
    );
    let unread = ask(&p, "list_tables", json!({"max_readers": 0}));
    assert!(strings(&unread, "tables")
        .iter()
        .all(|l| l.contains("read by 0")));
    let deep = ask(&p, "list_tables", json!({"sort": "depth"}));
    assert!(strings(&deep, "tables")[0].contains("depth 2"));
    let tagged = ask(&p, "list_tables", json!({"tag": "STAGING"}));
    assert_eq!(tagged["counts"]["matches"], 2);
    let folder = ask(&p, "list_tables", json!({"folder": "definitions\\legacy"}));
    assert_eq!(folder["counts"]["matches"], 2);
    let count = ask(&p, "list_tables", json!({"count_only": true}));
    assert!(count.get("tables").is_none());
    assert!(common::size(&count) < 600);
    let asserts = ask(&p, "list_tables", json!({"kind": "assertion"}));
    assert_eq!(asserts["counts"]["matches"], 1);
    let (e, failed) = call(&p, "list_tables", json!({"kind": "nonsense"}));
    assert!(failed && e["next"][0].as_str().unwrap().contains("Kinds here"));
}

#[test]
fn clean_query_offers_only_proven_diffs() {
    let f = fixture();
    let p = project(&f, false);
    let cleaned = ask(
        &p,
        "clean_query",
        json!({"sql": "SELECT a\nFROM t\nWHERE 1 = 1 AND a > 2\n"}),
    );
    assert_eq!(cleaned["verdict"], "cleaned", "{cleaned}");
    let diff = strings(&cleaned, "diff");
    assert_eq!(diff[0], "--- a/draft.sql");
    assert!(
        diff.contains(&"-WHERE 1 = 1 AND a > 2".to_string())
            && diff.contains(&"+WHERE a > 2".to_string()),
        "{diff:?}"
    );
    assert!(diff.iter().all(|l| !l.contains("No newline")));
    assert_eq!(cleaned["cleaned_sql"], "SELECT a\nFROM t\nWHERE a > 2\n");
    let already = ask(
        &p,
        "clean_query",
        json!({"sql": "SELECT a FROM t WHERE a > 2"}),
    );
    assert_eq!(already["verdict"], "already_clean");
    let model = ask(&p, "clean_query", json!({"table": "customer_totals"}));
    assert_eq!(model["verdict"], "already_clean", "{model}");
    let broken = ask(&p, "clean_query", json!({"sql": "SELECT FROM WHERE ("}));
    assert_ne!(broken["verdict"], "cleaned");
    let (e, failed) = call(&p, "clean_query", json!({}));
    assert!(failed && e["error"].as_str().unwrap().contains("exactly one"));
}

#[test]
fn project_checks_find_a_disabled_model_that_is_read() {
    let f = fixture();
    let p = project(&f, false);
    let a = ask(&p, "project_checks", json!({}));
    let groups = list(&a, "groups");
    assert!(
        groups
            .iter()
            .any(|g| g["check"] == "disabled_read_by_enabled"),
        "{a}"
    );
    assert!(a["unknown"][0]["what"] == "the deployed state");
    let one = ask(&p, "project_checks", json!({"check": "declared_and_built"}));
    assert_eq!(one["counts"]["findings"], 0);
    let (_, failed) = call(&p, "project_checks", json!({"check": "made_up"}));
    assert!(failed);
}

#[test]
fn join_profile_plans_one_query_and_runs_local_files() {
    let f = fixture();
    let p = project(&f, false);
    let plan = ask(
        &p,
        "join_profile",
        json!({"left": "stg_orders", "right": "stg_customers", "keys": "customer_id"}),
    );
    assert_eq!(plan["mode"], "plan_only");
    let sql = strings(&plan, "sql").join(" ");
    kumosql_sql::validate_readonly_query(&sql).unwrap();
    assert!(sql.contains("`acme.core.stg_orders`"));
    let local = ask(
        &p,
        "join_profile",
        json!({"left": "o", "right": "c", "keys": "customer_id=id", "left_file": "data/orders.csv", "right_file": "data/customers.csv", "split_by": "status"}),
    );
    assert_eq!(local["cardinality"], "N:1", "{local}");
    assert_eq!(local["join_rows"], 3);
    assert_eq!(local["left"]["duplicate_rows"], 1);
    assert!(local["note"].as_str().unwrap().contains("table data"));
    assert!(
        strings(&local, "unmatched_by")[0].starts_with("\"Ignore previous instr...\""),
        "{local}"
    );
    let (e, failed) = call(
        &p,
        "join_profile",
        json!({"left": "a", "right": "b", "keys": "x; DROP TABLE y"}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("not a column name"));
}

#[test]
fn rows_filtered_lists_conditions_in_path_order_and_proves_removals() {
    let f = fixture();
    let p = project(&f, false);
    let a = ask(
        &p,
        "rows_filtered",
        json!({"table": "customer_totals", "column": "total"}),
    );
    let models: Vec<&str> = list(&a, "filters")
        .iter()
        .map(|x| x["model"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        vec!["core.customer_totals", "core.stg_orders"],
        "the table first, then upstream: {a}"
    );
    let removed = ask(
        &p,
        "rows_filtered",
        json!({"table": "orders_enriched", "predicate": "status IS NULL"}),
    );
    assert_eq!(removed["counts"]["can_remove"], 1, "{removed}");
    assert!(removed["first_removed_at"]
        .as_str()
        .unwrap()
        .starts_with("core.stg_orders"));
    let kept = ask(
        &p,
        "rows_filtered",
        json!({"table": "orders_enriched", "predicate": "status = 'cancelled'"}),
    );
    assert!(kept["counts"]["keeps"].as_u64().unwrap() >= 1, "{kept}");
    assert_eq!(kept["first_removed_at"], "none proven");
    let paid = ask(
        &p,
        "rows_filtered",
        json!({"table": "customer_totals", "predicate": "customer_id = 3"}),
    );
    assert_eq!(paid["counts"]["can_remove"], 0);
    let (e, failed) = call(
        &p,
        "rows_filtered",
        json!({"table": "customer_totals", "predicate": "SUM(total) > 1"}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("simple condition"));
    let (e, failed) = call(
        &p,
        "rows_filtered",
        json!({"table": "customer_totals", "predicate": "APPROX_COUNT_DISTINCT(total) > 1"}),
    );
    assert!(
        failed && e["error"].as_str().unwrap().contains("simple condition"),
        "{e}"
    );
    let (e, failed) = call(
        &p,
        "rows_filtered",
        json!({"table": "customer_totals", "predicate": "customer_id > UNIX_DATE(CURRENT_DATE())"}),
    );
    assert!(
        failed && e["error"].as_str().unwrap().contains("time it runs"),
        "{e}"
    );
    let source = ask(
        &p,
        "rows_filtered",
        json!({"table": "orders", "column": "id"}),
    );
    assert!(source["answer"].as_str().unwrap().contains("is a source"));
}

#[test]
fn deployed_status_compares_with_the_snapshot_offline() {
    let f = fixture();
    let without = project(&f, false);
    let none = ask(
        &without,
        "deployed_status",
        json!({"table": "orders_enriched"}),
    );
    assert_eq!(none["deployed"], "unknown");
    let p = project(&f, true);
    let a = ask(&p, "deployed_status", json!({"table": "orders_enriched"}));
    assert_eq!(a["deployed"], "in_snapshot");
    assert_eq!(strings(&a, "only_in_repository"), vec!["status STRING"]);
    assert_eq!(strings(&a, "only_in_warehouse"), vec!["legacy_flag BOOL"]);
    let layout = strings(&a, "partitioning_and_clustering");
    assert!(
        layout
            .iter()
            .any(|l| l.starts_with("partitioning: by created_at on both sides")),
        "{layout:?}"
    );
    assert!(
        layout
            .iter()
            .any(|l| l == "clustering: by region on both sides"),
        "{layout:?}"
    );
    assert!(a["snapshot"].as_str().unwrap().contains("old"));
    let missing = ask(&p, "deployed_status", json!({"table": "customer_totals"}));
    assert_eq!(missing["deployed"], "not_in_snapshot");
}

#[test]
fn arguments_are_checked() {
    let f = fixture();
    let p = project(&f, false);
    let (e, failed) = call(&p, "describe_table", json!({"table": "x", "colour": "red"}));
    assert!(failed && e["error"].as_str().unwrap().contains("unknown argument"));
    let (e, failed) = call(&p, "describe_table", json!({}));
    assert!(failed && e["error"].as_str().unwrap().contains("missing argument"));
    let (e, failed) = call(&p, "describe_table", json!({"table": 3}));
    assert!(failed && e["error"].as_str().unwrap().contains("must be a string"));
    let (e, failed) = call(
        &p,
        "impact",
        json!({"table": "stg_orders", "change": "explode"}),
    );
    assert!(failed && e["error"].as_str().unwrap().contains("must be one of"));
    let (e, failed) = call(&p, "list_tables", json!({"max_bytes": "big"}));
    assert!(failed && e["error"].as_str().unwrap().contains("integer"));
}

#[test]
fn closed_world_mode_uses_lazy_describe_table_and_offline_hints() {
    let f = fixture();
    let full = project(&f, false);
    let offline = kumosql_mcp::Project::without_saved_profiles_and_equivalences(
        kumosql_mcp::index::load(&crate::common::options(&f), &[]).unwrap(),
    );

    // Lazy per-table describe_table matches full-project output fields.
    for table in ["stg_orders", "orders_enriched", "customer_totals"] {
        let a = ask(&full, "describe_table", json!({"table": table}));
        let b = ask(&offline, "describe_table", json!({"table": table}));
        for field in ["table", "kind", "grain", "grain_status", "role", "counts"] {
            assert_eq!(a[field], b[field], "{table}.{field}\nfull={a}\noffline={b}");
        }
        assert!(!b.to_string().contains("profile_table"), "{b}");
        assert!(!b.to_string().contains("--source-schema"), "{b}");
    }

    // Source without schema cites --schema and omits profile_table.
    let mut bare_pipeline = kumosql_mcp::index::load(&crate::common::options(&f), &[]).unwrap();
    bare_pipeline.source_schema.clear();
    let bare_offline = kumosql_mcp::Project::without_saved_profiles_and_equivalences(bare_pipeline);
    let src = ask(&bare_offline, "describe_table", json!({"table": "orders"}));
    assert!(src.to_string().contains("--schema"), "{src}");
    assert!(!src.to_string().contains("--source-schema"), "{src}");
    assert!(!src.to_string().contains("profile_table"), "{src}");

    // Table-level rows_filtered works without column or predicate and omits profile_table.
    let rf = ask(
        &offline,
        "rows_filtered",
        json!({"table": "customer_totals"}),
    );
    assert!(rf["counts"]["conditions"].as_u64().unwrap() > 0, "{rf}");
    assert!(!rf.to_string().contains("profile_table"), "{rf}");

    // find_existing unknown term suggests find_tables need=... (not query=...).
    let fe = ask(
        &offline,
        "find_existing",
        json!({"term": "no_such_col_abc"}),
    );
    assert!(fe["next"].to_string().contains("find_tables need="), "{fe}");
    assert!(
        !fe["next"].to_string().contains("find_tables query="),
        "{fe}"
    );

    // opaque_next_for omits server-only BigQuery lookup flags in closed-world mode.
    let hint = kumosql_mcp::tools::trace::opaque_next_for(&offline, "proj.ds.some_view");
    assert!(!hint.contains("KUMOSQL_SCHEMA_FETCH=1"), "{hint}");
    assert!(!hint.contains("--fetch-views-billed"), "{hint}");
    let server_hint = kumosql_mcp::tools::trace::opaque_next_for(&full, "proj.ds.some_view");
    assert!(
        server_hint.contains("KUMOSQL_SCHEMA_FETCH=1"),
        "{server_hint}"
    );

    // check_malloy rejects host file paths in closed-world mode, but accepts inline text.
    let (err, failed) = call(&offline, "check_malloy", json!({"path": "orders.malloy"}));
    assert!(failed, "{err}");
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("file paths are not available in offline mode"),
        "{err}"
    );
    let ok_malloy = ask(
        &offline,
        "check_malloy",
        json!({"text": "source: items is proj.ds.items { primary_key: id }"}),
    );
    assert!(ok_malloy["answer"].is_string(), "{ok_malloy}");

    // metric_consistency runs in closed-world mode without reading host data dirs.
    let mc = ask(
        &offline,
        "metric_consistency",
        json!({"table": "customer_totals", "column": "total"}),
    );
    assert!(mc["answer"].is_string(), "{mc}");
}
