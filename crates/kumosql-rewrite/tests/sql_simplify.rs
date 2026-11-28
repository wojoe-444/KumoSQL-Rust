//! Simpler equivalent forms of one query, and the tidy spelling.

use kumosql_prover::{prove_equivalent, ProveOptions, ProverSchema, TableSchema};
use kumosql_rewrite::sql_simplify::Columns;
use kumosql_rewrite::{simpler_forms, tidy};
use kumosql_sql::ast::*;

fn columns() -> Columns {
    let mut c = Columns::new();
    for (t, cols) in [
        ("m.orders", vec!["id", "customer_id", "amount", "status"]),
        ("m.customers", vec!["id", "name", "region"]),
        ("m.t", vec!["k", "x"]),
        ("m.a", vec!["id"]),
        ("m.b", vec!["id", "v"]),
    ] {
        c.insert(t.into(), cols.into_iter().map(String::from).collect());
    }
    c
}

const NESTED: &str =
    "SELECT customer_id, SUM(amount) AS total FROM (SELECT id, customer_id, amount, status FROM \
(SELECT id, customer_id, amount, status FROM m.orders) AS t1 WHERE amount > 0) AS t2 \
WHERE status = 'paid' GROUP BY customer_id";
const FOLDED: &str = "SELECT customer_id, SUM(amount) AS total FROM m.orders WHERE status = 'paid' AND amount > 0 GROUP BY customer_id";

fn names(sql: &str) -> Vec<Option<String>> {
    let Statement::Query(q) = kumosql_sql::parse_statement(sql).unwrap() else {
        panic!("not a query")
    };
    let mut body = &q.body;
    loop {
        match body {
            SetExpr::Select(s) => {
                return s
                    .projection
                    .iter()
                    .map(|i| {
                        if i.is_star() {
                            Some("*".into())
                        } else {
                            i.output_name()
                        }
                    })
                    .collect()
            }
            SetExpr::Query(inner) => body = &inner.body,
            SetExpr::SetOperation { left, .. } => body = left,
            SetExpr::From(_) => panic!("pipe"),
        }
    }
}

fn score(sql: &str) -> f64 {
    kumosql_sql::complexity(sql).unwrap().score
}

/// Every candidate parses, scores no worse than the input, keeps the output names and is tidy;
/// candidates are unique, never the input, and sorted by (score, length).
fn check_contract(sql: &str, out: &[String], cols: Option<&Columns>) {
    let base = score(sql);
    let unique: std::collections::BTreeSet<&String> = out.iter().collect();
    assert_eq!(unique.len(), out.len());
    assert!(!out.iter().any(|o| o == sql));
    let mut keys = Vec::new();
    for candidate in out {
        kumosql_sql::parse_statement(candidate).unwrap();
        let s = score(candidate);
        assert!(s <= base, "{candidate} scores {s} > {base}");
        let original = names(sql);
        assert!(
            names(candidate) == original || original.iter().any(|n| n.as_deref() == Some("*")),
            "{candidate}"
        );
        assert_eq!(tidy(candidate, cols), *candidate);
        keys.push((s, candidate.len()));
    }
    let mut sorted = keys.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(keys, sorted);
}

fn schema() -> ProverSchema {
    let mut s = ProverSchema::new();
    for (t, cols) in columns() {
        s.add_table(&t, TableSchema::new(cols));
    }
    s
}

fn proven(left: &str, right: &str) -> bool {
    let options = ProveOptions::default().with_schema(schema());
    prove_equivalent(left, right, &options).proven()
}

#[test]
fn nested_derived_tables_fold_into_one_select() {
    let cols = columns();
    for c in [Some(&cols), None] {
        let out = simpler_forms(NESTED, c);
        assert_eq!(out[0], FOLDED, "{out:?}");
        check_contract(NESTED, &out, c);
    }
    assert!(proven(NESTED, FOLDED));
}

#[test]
fn cte_chain_folds() {
    let sql = "WITH t1 AS (SELECT id, customer_id, amount, status FROM m.orders), \
               t2 AS (SELECT id, customer_id, amount, status FROM t1 WHERE amount > 0) \
               SELECT customer_id, SUM(amount) AS total FROM t2 WHERE status = 'paid' GROUP BY customer_id";
    let out = simpler_forms(sql, Some(&columns()));
    assert_eq!(out[0], FOLDED);
    check_contract(sql, &out, Some(&columns()));
    assert!(proven(sql, &out[0]));
}

#[test]
fn join_of_two_folded_tables() {
    let sql = "SELECT o.id, c.name FROM (SELECT id, customer_id FROM m.orders WHERE amount > 0) AS o \
               JOIN (SELECT id, name FROM m.customers WHERE region = 'EU') AS c ON o.customer_id = c.id";
    let out = simpler_forms(sql, Some(&columns()));
    assert!(!out.is_empty());
    let metrics = kumosql_sql::complexity(&out[0]).unwrap().metrics;
    assert_eq!(
        (metrics.subqueries, metrics.ctes, metrics.joins),
        (0, 0, 1),
        "{}",
        out[0]
    );
    check_contract(sql, &out, Some(&columns()));
    assert!(proven(sql, &out[0]), "{}", out[0]);
}

#[test]
fn filter_over_grouped_table_becomes_having() {
    let sql = "SELECT k, n FROM (SELECT k, COUNT(*) AS n FROM m.t GROUP BY k) AS d WHERE n > 1";
    let out = simpler_forms(sql, Some(&columns()));
    assert_eq!(
        out[0],
        "SELECT k, COUNT(*) AS n FROM m.t GROUP BY k HAVING COUNT(*) > 1"
    );
    // the filter never lands in a WHERE below the grouping
    assert!(out
        .iter()
        .all(|o| !o.contains("WHERE COUNT") && !o.contains("GROUP BY k WHERE")));
    check_contract(sql, &out, Some(&columns()));
}

#[test]
fn aggregate_over_folded_table() {
    let sql = "SELECT customer_id, total FROM (SELECT customer_id, SUM(amount) AS total FROM \
               (SELECT customer_id, amount FROM m.orders WHERE status = 'paid') AS t1 GROUP BY customer_id) AS t2 \
               WHERE total > 100";
    let out = simpler_forms(sql, Some(&columns()));
    assert_eq!(
        out[0],
        "SELECT customer_id, SUM(amount) AS total FROM m.orders WHERE status = 'paid' \
         GROUP BY customer_id HAVING SUM(amount) > 100"
    );
    check_contract(sql, &out, Some(&columns()));
}

#[test]
fn filter_moves_under_distinct_only_when_every_column_is_kept() {
    let kept = "SELECT x, k FROM (SELECT DISTINCT k, x FROM m.t) AS d WHERE x > 1";
    let out = simpler_forms(kept, Some(&columns()));
    assert_eq!(out[0], "SELECT DISTINCT x, k FROM m.t WHERE x > 1");
    let dropped = "SELECT x FROM (SELECT DISTINCT k, x FROM m.t) AS d WHERE x > 1";
    let out = simpler_forms(dropped, Some(&columns()));
    assert!(
        !out.is_empty() && out.iter().all(|o| o.contains("DISTINCT k, x")),
        "{out:?}"
    );
    check_contract(dropped, &out, Some(&columns()));
}

#[test]
fn filter_stays_above_limit() {
    let sql = "SELECT x FROM (SELECT x FROM m.t ORDER BY x LIMIT 10) AS d WHERE x > 1";
    for candidate in simpler_forms(sql, Some(&columns())) {
        let Statement::Query(q) = kumosql_sql::parse_statement(&candidate).unwrap() else {
            panic!()
        };
        let mut limited = Vec::new();
        let mut check = |q: &Query| {
            if q.limit.is_some() {
                if let SetExpr::Select(s) = &q.body {
                    limited.push(s.where_clause.is_none());
                }
            }
        };
        check(&q);
        if let Some(w) = &q.with {
            for c in &w.ctes {
                check(&c.query);
            }
        }
        assert!(
            !limited.is_empty() && limited.iter().all(|ok| *ok),
            "{candidate}"
        );
    }
}

#[test]
fn nondeterministic_values_are_not_copied() {
    for call in ["RAND()", "CURRENT_TIMESTAMP()", "GENERATE_UUID()"] {
        let sql = format!("SELECT r, r AS r2 FROM (SELECT {call} AS r FROM m.t) AS d");
        let name = call.split('(').next().unwrap();
        for candidate in simpler_forms(&sql, Some(&columns())) {
            assert_eq!(
                candidate.to_uppercase().matches(name).count(),
                1,
                "{candidate}"
            );
        }
    }
}

#[test]
fn computed_column_of_outer_joined_table_is_not_merged() {
    let sql = "SELECT a.id, b.v FROM m.a AS a LEFT JOIN (SELECT id, COALESCE(v, 0) AS v FROM m.b) AS b ON a.id = b.id";
    let out = simpler_forms(sql, Some(&columns()));
    for candidate in &out {
        let Statement::Query(q) = kumosql_sql::parse_statement(candidate).unwrap() else {
            panic!()
        };
        let SetExpr::Select(root) = &q.body else {
            panic!()
        };
        for item in &root.projection {
            assert!(
                !kumosql_sql::printer::to_sql_compact(&Statement::Query(Box::new(
                    Query::from_select(Select::new(vec![item.clone()]))
                )))
                .contains("COALESCE"),
                "{candidate}"
            );
        }
    }
    check_contract(sql, &out, Some(&columns()));
}

#[test]
fn output_names_keep_their_spelling() {
    let sql = "SELECT CustomerId, `Total`, SUM(n) FROM (SELECT customer_id AS CustomerId, SUM(amount) AS Total, \
               COUNT(*) AS n FROM m.orders GROUP BY customer_id) AS d GROUP BY CustomerId, `Total`";
    let out = simpler_forms(sql, Some(&columns()));
    for candidate in &out {
        assert_eq!(
            names(candidate),
            [
                Some("CustomerId".to_string()),
                Some("Total".to_string()),
                None
            ]
        );
    }
    check_contract(sql, &out, Some(&columns()));
}

#[test]
fn star_folds_without_known_columns() {
    let sql = "WITH t1 AS (SELECT * FROM m.unknown), t2 AS (SELECT * FROM t1 WHERE amount > 0) \
               SELECT k, COUNT(*) AS n FROM t2 GROUP BY k";
    let out = simpler_forms(sql, None);
    assert_eq!(
        out[0],
        "SELECT k, COUNT(*) AS n FROM m.unknown AS t2 WHERE amount > 0 GROUP BY k"
    );
    check_contract(sql, &out, None);
}

#[test]
fn star_expands_only_to_known_columns() {
    let sql = "SELECT * FROM (SELECT * FROM m.orders WHERE amount > 0) AS d";
    let out = simpler_forms(sql, Some(&columns()));
    assert_eq!(out[0], "SELECT * FROM m.orders WHERE amount > 0", "{out:?}");
    assert!(proven(sql, &out[0]));
}

#[test]
fn no_cte_shadows_a_dataset() {
    let sql =
        "SELECT x FROM (SELECT x, COUNT(*) AS n FROM m.t GROUP BY x) AS m JOIN m.a ON m.x = a.id";
    for candidate in simpler_forms(sql, Some(&columns())) {
        assert!(!candidate.contains("WITH m AS"), "{candidate}");
    }
}

#[test]
fn tidy_spelling() {
    assert_eq!(
        tidy(
            "SELECT `orders`.`id` AS id, orders.amount AS amt FROM `m.orders` AS orders WHERE orders.id = 1 AND (orders.id = 1)",
            None
        ),
        "SELECT id, amount AS amt FROM m.orders WHERE id = 1"
    );
    // a qualifier naming another scope stays; so does one a select-list alias would capture
    assert_eq!(
        tidy(
            "SELECT a.x FROM m.a AS a WHERE EXISTS (SELECT 1 FROM m.b AS b WHERE b.y = a.x)",
            None
        ),
        "SELECT x FROM m.a WHERE EXISTS (SELECT 1 FROM m.b WHERE y = a.x)"
    );
    assert_eq!(
        tidy(
            "SELECT t.a AS b, t.b AS a FROM m.t AS t GROUP BY t.a, t.b",
            None
        ),
        "SELECT a AS b, b AS a FROM m.t GROUP BY t.a, t.b"
    );
    // joins keep their qualifiers; reserved words keep their quotes
    assert_eq!(
        tidy(
            "SELECT o.id, `select` FROM m.orders AS o JOIN m.p AS p ON o.id = p.id",
            None
        ),
        "SELECT o.id, `select` FROM m.orders AS o JOIN m.p ON o.id = p.id"
    );
    assert_eq!(
        tidy("SELECT x AS X FROM m.t", None),
        "SELECT x AS X FROM m.t"
    );
}

#[test]
fn garbage_gives_nothing() {
    for sql in [
        "garbage (",
        "",
        "DELETE FROM m.t WHERE TRUE",
        "SELECT 1; SELECT 2",
    ] {
        assert!(simpler_forms(sql, Some(&columns())).is_empty(), "{sql}");
        assert_eq!(tidy(sql, None), sql);
    }
}

#[test]
fn already_simple_query_gives_nothing() {
    assert!(simpler_forms("SELECT id FROM m.orders WHERE amount > 0", Some(&columns())).is_empty());
}

#[test]
fn a_star_except_source_is_not_folded_into_its_table() {
    for sql in [
        "SELECT * FROM (SELECT * EXCEPT (b) FROM p.d.t) AS d",
        "WITH c AS (SELECT * EXCEPT (b) FROM p.d.t) SELECT * FROM c",
    ] {
        let out = simpler_forms(sql, None);
        assert!(out.iter().all(|form| form.contains("EXCEPT")), "{out:?}");
        assert!(tidy(sql, None).contains("EXCEPT"));
    }
}

#[test]
fn forms_are_deterministic() {
    let first = simpler_forms(NESTED, Some(&columns()));
    let second = simpler_forms(NESTED, Some(&columns()));
    assert_eq!(first, second);
}
