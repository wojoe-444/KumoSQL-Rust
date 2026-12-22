//! `rewrite` and `minimize` drop CTE columns that nothing reads, and keep every column that
//! decides a value or a row.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
const PRUNE: &str = "prune_unused_cte_columns";

fn kumosql(args: &[&str]) -> Value {
    let out = Command::new(BIN)
        .args(args)
        .env_remove("RUST_BACKTRACE")
        .output()
        .expect("kumosql binary runs");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON document")
}

fn rewrite(sql: &str, extra: &[&str]) -> Value {
    let mut args = vec!["rewrite", "--no-config", sql];
    args.extend_from_slice(extra);
    kumosql(&args)
}

/// The proven SQL on one line.
fn proven(doc: &Value) -> String {
    assert_eq!(doc["status"], "proven", "{doc}");
    one_line(doc["sql"].as_str().expect("sql"))
}

fn one_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn applied(doc: &Value) -> bool {
    doc["applied_rules"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == PRUNE)
}

#[test]
fn an_unread_column_is_dropped_and_proved() {
    let doc = rewrite("WITH r AS (SELECT a, b, c FROM t) SELECT a, b FROM r", &[]);
    assert!(applied(&doc), "{doc}");
    assert_eq!(proven(&doc), "SELECT a, b FROM ( SELECT a, b FROM t ) AS r");
}

#[test]
fn a_chain_of_ctes_is_pruned_in_every_layer() {
    let doc = rewrite(
        "WITH r1 AS (SELECT a, b, c FROM t), r2 AS (SELECT a, b, c FROM r1) SELECT a FROM r2",
        &[],
    );
    assert_eq!(
        proven(&doc),
        "SELECT a FROM ( SELECT a FROM ( SELECT a FROM t ) AS r1 ) AS r2"
    );
}

#[test]
fn a_column_read_by_any_of_several_readers_stays() {
    let doc = rewrite(
        "WITH r AS (SELECT a, b, c, d FROM t) SELECT a FROM r UNION ALL SELECT b FROM r",
        &[],
    );
    assert!(
        proven(&doc).starts_with("WITH r AS ( SELECT a, b FROM t )"),
        "{doc}"
    );
    for reader in ["WHERE b > 0", "ORDER BY b"] {
        let doc = rewrite(
            &format!("WITH r AS (SELECT a, b, c FROM t) SELECT a FROM r {reader}"),
            &[],
        );
        assert!(proven(&doc).contains("SELECT a, b FROM t"), "{doc}");
    }
}

#[test]
fn ordinals_move_with_the_columns() {
    let doc = rewrite(
        "WITH r AS (SELECT c, a, b FROM t ORDER BY 3) SELECT a FROM r",
        &[],
    );
    assert_eq!(
        proven(&doc),
        "SELECT a FROM ( SELECT a, b FROM t ORDER BY 2 ) AS r"
    );
    let doc = rewrite(
        "WITH r AS (SELECT a, COUNT(c) AS unused, d, COUNT(b) AS n FROM t GROUP BY 1, 3) \
         SELECT a, d, n FROM r",
        &[],
    );
    assert!(
        proven(&doc).contains("COUNT(b) AS n FROM t GROUP BY 1, 2"),
        "{doc}"
    );
}

/// Every CTE column of these is needed, or is not named by what reads it.
#[test]
fn a_column_that_decides_a_value_or_a_row_is_kept() {
    for sql in [
        // the duplicates depend on every column
        "WITH r AS (SELECT DISTINCT a, b FROM t) SELECT a FROM r",
        // set operations pair columns by position
        "WITH r AS (SELECT a, b FROM t UNION DISTINCT SELECT a, b FROM u) SELECT a FROM r",
        "WITH r AS (SELECT a, b FROM t INTERSECT DISTINCT SELECT a, b FROM u) SELECT a FROM r",
        "WITH r AS (SELECT a, b FROM t EXCEPT DISTINCT SELECT a, b FROM u) SELECT a FROM r",
        "WITH r AS (SELECT a, b FROM t UNION ALL SELECT a, b FROM u) SELECT a FROM r",
        // read without being named
        "WITH r AS (SELECT a, b FROM t) SELECT * FROM r",
        "WITH r AS (SELECT a, b FROM t) SELECT r.* FROM r",
        "WITH r AS (SELECT a, b FROM t) SELECT * EXCEPT (b) FROM r",
        "WITH r AS (SELECT a, b FROM t) SELECT a FROM r NATURAL JOIN u",
        "WITH r AS (SELECT a, b FROM t) SELECT TO_JSON_STRING(r) FROM r",
        "WITH r AS (SELECT a, b FROM t) SELECT COUNT(r) FROM r",
        "WITH r AS (SELECT a, b FROM t) SELECT r FROM r",
        // the CTE's own clauses read the alias
        "WITH r AS (SELECT a, SUM(b) AS s FROM t GROUP BY a HAVING s > 1) SELECT a FROM r",
        // without GROUP BY the only aggregate makes it one row
        "WITH r AS (SELECT 1 AS one, SUM(b) AS s FROM t) SELECT one FROM r",
        "WITH r AS (SELECT 1 AS one, my_agg(b) AS s FROM t) SELECT one FROM r",
        // recursive
        "WITH RECURSIVE r AS (SELECT 1 AS a, 2 AS b UNION ALL SELECT a + 1, b FROM r \
         WHERE a < 3) SELECT a FROM r",
    ] {
        let doc = rewrite(sql, &[]);
        assert!(!applied(&doc), "{sql}: {doc}");
        assert!(
            doc["unadmitted"]["rules"]
                .as_array()
                .is_none_or(|rules| !rules.iter().any(|r| r == PRUNE)),
            "{sql}: {doc}"
        );
    }
}

#[test]
fn readers_that_name_the_column_keep_it() {
    for (sql, kept) in [
        (
            "WITH r AS (SELECT a, b, c FROM t) SELECT r.a, u.x FROM r JOIN u ON r.b = u.b",
            "SELECT a, b FROM t",
        ),
        (
            "WITH r AS (SELECT a, b, c FROM t) SELECT a FROM r GROUP BY a, b",
            "SELECT a, b FROM t",
        ),
        (
            "WITH r AS (SELECT a, b, c, d FROM t) SELECT x.a, y.b FROM r AS x JOIN r AS y \
             ON x.c = y.c",
            "SELECT a, b, c FROM t",
        ),
        (
            "WITH r AS (SELECT a, b FROM t) SELECT COUNT(*) FROM r",
            "SELECT a FROM t",
        ),
    ] {
        let doc = rewrite(sql, &[]);
        assert!(proven(&doc).contains(kept), "{sql}: {doc}");
    }
}

/// `USING` and a tie-dependent `QUALIFY` are not proven: the pruned SQL is shown, not applied.
#[test]
fn an_unproved_pruning_is_shown_and_not_applied() {
    for (sql, premise) in [
        (
            "WITH r AS (SELECT a, b, c FROM t) SELECT a, x FROM r JOIN u USING (b)",
            "using_column_types",
        ),
        (
            "WITH r AS (SELECT a, b, c FROM t) SELECT a FROM r \
             QUALIFY ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) = 1",
            "tie_breaking",
        ),
    ] {
        let doc = rewrite(sql, &[]);
        assert!(!applied(&doc), "{doc}");
        let unadmitted = &doc["unadmitted"];
        let candidate = one_line(unadmitted["sql"].as_str().expect("unproven SQL"));
        assert!(candidate.contains("SELECT a, b FROM t"), "{candidate}");
        assert_ne!(one_line(doc["sql"].as_str().unwrap()), candidate);
        assert!(
            unadmitted["missing_premises"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["code"] == premise),
            "{doc}"
        );
        assert!(unadmitted["check_sql"].is_string(), "{doc}");
    }
}

/// A dropped expression that can fail needs `--admit universal`.
#[test]
fn dropping_an_expression_that_can_fail_needs_universal() {
    for sql in [
        "WITH r AS (SELECT a, b / 0 AS c FROM t) SELECT a FROM r",
        "WITH r AS (SELECT a, SUM(b) AS s FROM t GROUP BY a) SELECT a FROM r",
        "WITH r AS (SELECT SUM(b) AS s, MAX(c) AS m FROM t) SELECT m FROM r",
    ] {
        let plain = rewrite(sql, &[]);
        assert!(!applied(&plain), "{plain}");
        assert_eq!(
            plain["unadmitted"]["admit"],
            serde_json::json!(["universal"]),
            "{plain}"
        );
        let admitted = rewrite(sql, &["--admit", "universal"]);
        assert!(applied(&admitted), "{admitted}");
        assert_eq!(
            proven(&admitted),
            one_line(plain["unadmitted"]["sql"].as_str().unwrap())
        );
    }
}

/// `prove` reads an unread aggregate of a grouped subquery the same way, but never the one that
/// makes the subquery return one row, nor a change of the groups.
#[test]
fn prove_drops_only_the_aggregates_that_do_not_decide_the_rows() {
    let status = |left: &str, right: &str| kumosql(&["prove", "--no-config", left, right]);
    let doc = status(
        "SELECT a FROM (SELECT a, MAX(b) AS m FROM t GROUP BY a) AS r",
        "SELECT a FROM (SELECT a FROM t GROUP BY a) AS r",
    );
    assert_eq!(doc["status"], "proven", "{doc}");
    for (left, right) in [
        (
            "SELECT COUNT(*) FROM (SELECT MAX(b) AS m FROM t) AS r",
            "SELECT COUNT(*) FROM (SELECT b FROM t) AS r",
        ),
        (
            "SELECT COUNT(*) FROM (SELECT a, MAX(b) AS m FROM t GROUP BY a) AS r",
            "SELECT COUNT(*) FROM (SELECT a FROM t) AS r",
        ),
    ] {
        let doc = status(left, right);
        assert_ne!(doc["status"], "proven", "{doc}");
    }
}

#[test]
fn minimize_drops_the_unread_column() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("kumosql-prune-cte-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let tables = dir.join("tables.json");
    fs::write(
        &tables,
        serde_json::json!({
            "kept": "WITH r AS (SELECT order_id, amount, note FROM shop.orders) \
                     SELECT order_id, amount FROM r",
            "whole": "WITH r AS (SELECT order_id, note FROM shop.orders) \
                      SELECT TO_JSON_STRING(r) AS j FROM r",
        })
        .to_string(),
    )
    .unwrap();
    let doc = kumosql(&[
        "minimize",
        tables.to_str().unwrap(),
        "--protect",
        "kept",
        "--protect",
        "whole",
        "--no-config",
    ]);
    let table = |name: &str| one_line(doc["tables"][name].as_str().unwrap());
    assert_eq!(table("kept"), "SELECT order_id, amount FROM shop.orders");
    assert!(table("whole").contains("note"), "{doc}");
    fs::remove_dir_all(&dir).unwrap();
}
