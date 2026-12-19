//! Common GoogleSQL reporting shapes: set operations that match columns by name, a JSON row
//! key as a join key, conditional distinct counts, `GROUP BY ALL`, `QUALIFY` as a dedupe and a
//! join to a calendar table.
//!
//! Each construct has positive fixtures (a refactor that proves, in both directions) and
//! negative ones (a change that is never proven, with the side condition it breaks). A
//! construct the prover does not rewrite carries a typed `unsupported_syntax` reason that names
//! it, and its positive fixture asserts that reason, not a proof.

use kumosql_prover::*;

fn schema() -> ProverSchema {
    let mut s = ProverSchema::new();
    s.add_table(
        "a",
        TableSchema::new(["k", "x", "y"]).with_types([
            ("k", "INT64"),
            ("x", "INT64"),
            ("y", "INT64"),
        ]),
    );
    s.add_table(
        "b",
        TableSchema::new(["k", "y", "z"]).with_types([
            ("k", "INT64"),
            ("y", "INT64"),
            ("z", "INT64"),
        ]),
    );
    s.add_table(
        "ev",
        TableSchema::new(["id", "k", "x"])
            .with_types([("id", "INT64"), ("k", "INT64"), ("x", "INT64")])
            .with_unique_key(["id"]),
    );
    s.add_table(
        "ord",
        TableSchema::new(["id", "d", "amt"])
            .with_types([("id", "INT64"), ("d", "DATE"), ("amt", "INT64")])
            .with_unique_key(["id"]),
    );
    s.add_table(
        "cal",
        TableSchema::new(["wk", "label"])
            .with_types([("wk", "DATE"), ("label", "STRING")])
            .with_unique_key(["wk"]),
    );
    s
}

fn options() -> ProveOptions {
    ProveOptions::default().with_schema(schema())
}

fn prove(l: &str, r: &str) -> EquivalenceResult {
    prove_equivalent(l, r, &options())
}

/// Proven in both directions.
fn proves(l: &str, r: &str) {
    for (x, y) in [(l, r), (r, l)] {
        let res = prove(x, y);
        assert!(
            res.proven(),
            "not proven: {x}\n        vs {y}\n  {}\n  left:  {}\n  right: {}",
            res.reason,
            res.normalized_left.clone().unwrap_or_default(),
            res.normalized_right.clone().unwrap_or_default()
        );
    }
}

/// Never proven in either direction.
fn never_proves(l: &str, r: &str) {
    for (x, y) in [(l, r), (r, l)] {
        let res = prove(x, y);
        assert!(
            !res.proven(),
            "a non-equivalent pair was proven: {x}\n        vs {y}\n  {}",
            res.reason
        );
    }
}

fn unsupported_reason(l: &str, r: &str, construct: &str) {
    let res = prove(l, r);
    assert_eq!(res.status, EquivalenceStatus::Unknown, "{l}\n{r}\n{res:#?}");
    let reason = res.unknown_reason.expect("a typed reason");
    assert_eq!(
        reason.code,
        UnknownReasonCode::UnsupportedSyntax,
        "{reason:#?}"
    );
    assert!(
        reason.location.scope.contains(construct),
        "the reason names {construct}: {reason:#?}"
    );
    assert!(
        reason.resolution.detail.contains(construct),
        "the resolution names {construct}: {reason:#?}"
    );
}

// ---------------------------------------------------------------------------------------------
// set operations that match columns by name

#[test]
fn full_outer_union_all_by_name_is_the_padded_positional_union() {
    proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x, NULL AS z FROM a UNION ALL SELECT k, NULL AS x, z FROM b",
    );
    // `OUTER` is optional
    proves(
        "SELECT k, x FROM a FULL UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
    );
}

#[test]
fn a_chain_of_full_outer_unions_pads_every_earlier_branch() {
    proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b \
         FULL OUTER UNION ALL BY NAME SELECT y, k FROM a",
        "SELECT k, x, NULL AS z, NULL AS y FROM a \
         UNION ALL SELECT k, NULL AS x, z, NULL AS y FROM b \
         UNION ALL SELECT k, NULL AS x, NULL AS z, y FROM a",
    );
}

#[test]
fn plain_by_name_matches_columns_whatever_their_order() {
    proves(
        "SELECT k, x FROM a UNION ALL BY NAME SELECT x, k FROM a",
        "SELECT k, x FROM a UNION ALL SELECT k, x FROM a",
    );
    // the output order is the left one
    proves(
        "SELECT x, k FROM a UNION ALL BY NAME SELECT k, x FROM a",
        "SELECT x, k FROM a UNION ALL SELECT x, k FROM a",
    );
}

#[test]
fn inner_left_and_correspondence_modes() {
    proves(
        "SELECT k, x FROM a INNER UNION ALL BY NAME SELECT k, y FROM b",
        "SELECT k FROM a UNION ALL SELECT k FROM b",
    );
    // CORRESPONDING without a mode keeps the shared columns
    proves(
        "SELECT k, x FROM a UNION ALL CORRESPONDING SELECT k, y FROM b",
        "SELECT k FROM a UNION ALL SELECT k FROM b",
    );
    proves(
        "SELECT k, x FROM a LEFT UNION ALL BY NAME SELECT k, y FROM b",
        "SELECT k, x FROM a UNION ALL SELECT k, NULL AS x FROM b",
    );
    proves(
        "SELECT k, x FROM a LEFT UNION ALL BY NAME ON (k) SELECT k, y FROM b",
        "SELECT k FROM a UNION ALL SELECT k FROM b",
    );
}

#[test]
fn the_distinct_quantifier_is_kept() {
    proves(
        "SELECT k, x FROM a FULL OUTER UNION DISTINCT BY NAME SELECT k, z FROM b",
        "SELECT k, x, NULL AS z FROM a UNION DISTINCT SELECT k, NULL AS x, z FROM b",
    );
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION DISTINCT BY NAME SELECT k, z FROM b",
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
    );
}

#[test]
fn by_name_negatives_are_never_proven() {
    // matching by position instead of by name
    never_proves(
        "SELECT k, x FROM a UNION ALL BY NAME SELECT x, k FROM a",
        "SELECT k, x FROM a UNION ALL SELECT x, k FROM a",
    );
    // the padding is NULL, not another value
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x, 0 AS z FROM a UNION ALL SELECT k, NULL AS x, z FROM b",
    );
    // the mode decides which columns survive
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, y FROM b",
        "SELECT k, x FROM a INNER UNION ALL BY NAME SELECT k, y FROM b",
    );
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, y FROM b",
        "SELECT k, x FROM a LEFT UNION ALL BY NAME SELECT k, y FROM b",
    );
    // the left operand's order sets the output order
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, z FROM b FULL OUTER UNION ALL BY NAME SELECT k, x FROM a",
    );
    // which table each side reads
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, y AS z FROM b",
    );
    // a by-name union is not the union of the left operand alone
    never_proves(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x FROM a",
    );
}

#[test]
fn a_by_name_set_operation_never_reports_the_left_operands_columns() {
    // three output columns on the left: a column-count refutation must not read two
    let res = prove(
        "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x, NULL AS z FROM a UNION ALL SELECT k, NULL AS x, z FROM b",
    );
    assert_eq!(res.status, EquivalenceStatus::Proven, "{}", res.reason);
}

#[test]
fn a_by_name_set_operation_the_prover_cannot_line_up_has_a_precise_reason() {
    // a star hides the columns
    unsupported_reason(
        "SELECT * FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x, z FROM a",
        "FULL UNION ALL BY NAME",
    );
    // plain BY NAME over different column sets is an error in the engine
    unsupported_reason(
        "SELECT k, x FROM a UNION ALL BY NAME SELECT k, z FROM b",
        "SELECT k, x FROM a",
        "UNION ALL BY NAME",
    );
    // dropping a computed column could hide an error, and DISTINCT would change the rows
    unsupported_reason(
        "SELECT k, x / y AS q FROM a INNER UNION ALL BY NAME SELECT k FROM b",
        "SELECT k FROM a",
        "INNER UNION ALL BY NAME",
    );
    unsupported_reason(
        "SELECT DISTINCT k, x FROM a INNER UNION ALL BY NAME SELECT k FROM b",
        "SELECT k FROM a",
        "INNER UNION ALL BY NAME",
    );
    unsupported_reason(
        "SELECT k, x FROM a UNION ALL STRICT CORRESPONDING SELECT k, z FROM b",
        "SELECT k, x FROM a",
        "CORRESPONDING",
    );
}

#[test]
fn by_name_inside_a_cte_is_read_too() {
    proves(
        "WITH u AS (SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b) \
         SELECT k, SUM(x) AS sx FROM u GROUP BY k",
        "WITH u AS (SELECT k, x, NULL AS z FROM a UNION ALL SELECT k, NULL AS x, z FROM b) \
         SELECT k, SUM(x) AS sx FROM u GROUP BY k",
    );
}

// ---------------------------------------------------------------------------------------------
// CTEs merged on a JSON row key

const KEYED: &str =
    "WITH l AS (SELECT TO_JSON_STRING(STRUCT(k, y)) AS jk, SUM(x) AS sx FROM a GROUP BY k, y), \
     r AS (SELECT TO_JSON_STRING(STRUCT(k, y)) AS jk, SUM(z) AS sz FROM b GROUP BY k, y) ";

#[test]
fn ctes_merged_on_a_json_row_key() {
    proves(
        &format!("{KEYED}SELECT l.jk, l.sx, r.sz FROM l JOIN r ON l.jk = r.jk"),
        &format!("{KEYED}SELECT l.jk, l.sx, r.sz FROM r JOIN l ON r.jk = l.jk"),
    );
    proves(
        &format!("{KEYED}SELECT l.jk, l.sx, r.sz FROM l JOIN r ON l.jk = r.jk"),
        &format!("{KEYED}SELECT l.jk, l.sx, r.sz FROM l JOIN r USING (jk)"),
    );
}

#[test]
fn a_json_row_key_negatives_are_never_proven() {
    let base = format!("{KEYED}SELECT l.jk, l.sx, r.sz FROM l JOIN r ON l.jk = r.jk");
    // the key built from other fields
    never_proves(
        &base,
        &base.replace(
            "TO_JSON_STRING(STRUCT(k, y)) AS jk, SUM(z)",
            "TO_JSON_STRING(STRUCT(y, k)) AS jk, SUM(z)",
        ),
    );
    never_proves(
        &base,
        &base.replace(
            "TO_JSON_STRING(STRUCT(k, y)) AS jk, SUM(z)",
            "TO_JSON_STRING(STRUCT(k)) AS jk, SUM(z)",
        ),
    );
    // a JSON key matches NULL to NULL; field equality does not
    never_proves(
        "SELECT x.k, y.z FROM a x JOIN b y ON TO_JSON_STRING(STRUCT(x.k, x.y)) = TO_JSON_STRING(STRUCT(y.k, y.y))",
        "SELECT x.k, y.z FROM a x JOIN b y ON x.k = y.k AND x.y = y.y",
    );
    // an outer join keeps the unmatched rows
    never_proves(&base, &base.replace("l JOIN r", "l LEFT JOIN r"));
}

// ---------------------------------------------------------------------------------------------
// conditional distinct counts

#[test]
fn conditional_distinct_counts() {
    proves(
        "SELECT k, COUNT(DISTINCT IF(x > 1, y, NULL)) AS n FROM a GROUP BY k",
        "SELECT k, COUNT(DISTINCT CASE WHEN x > 1 THEN y END) AS n FROM a GROUP BY k",
    );
    proves(
        "SELECT k, COUNT(DISTINCT IF(x > 1, y, NULL)) AS n FROM a GROUP BY k",
        "SELECT k, COUNT(DISTINCT CASE WHEN x > 1 THEN y ELSE NULL END) AS n FROM a GROUP BY k",
    );
}

#[test]
fn conditional_distinct_count_negatives_are_never_proven() {
    let base = "SELECT k, COUNT(DISTINCT IF(x > 1, y, NULL)) AS n FROM a GROUP BY k";
    // a different condition
    never_proves(
        base,
        "SELECT k, COUNT(DISTINCT IF(x >= 1, y, NULL)) AS n FROM a GROUP BY k",
    );
    // 0 counts as a value, NULL does not
    never_proves(
        base,
        "SELECT k, COUNT(DISTINCT IF(x > 1, y, 0)) AS n FROM a GROUP BY k",
    );
    // swapped branches: a NULL condition takes the other branch
    never_proves(
        base,
        "SELECT k, COUNT(DISTINCT IF(NOT (x > 1), NULL, y)) AS n FROM a GROUP BY k",
    );
    // the plain distinct count, and the non-distinct one
    never_proves(base, "SELECT k, COUNT(DISTINCT y) AS n FROM a GROUP BY k");
    never_proves(
        base,
        "SELECT k, COUNT(IF(x > 1, y, NULL)) AS n FROM a GROUP BY k",
    );
}

// ---------------------------------------------------------------------------------------------
// GROUP BY ALL

#[test]
fn group_by_all_is_the_explicit_key_list() {
    proves(
        "SELECT k, y, COUNT(*) AS n, SUM(x) AS s FROM a GROUP BY ALL",
        "SELECT k, y, COUNT(*) AS n, SUM(x) AS s FROM a GROUP BY k, y",
    );
    // an expression key, an aggregate wrapped in another expression and a window are not keys
    proves(
        "SELECT DATE_TRUNC(d, MONTH) AS m, COALESCE(SUM(amt), 0) AS total FROM ord GROUP BY ALL",
        "SELECT DATE_TRUNC(d, MONTH) AS m, COALESCE(SUM(amt), 0) AS total FROM ord GROUP BY DATE_TRUNC(d, MONTH)",
    );
    proves(
        "SELECT k, COUNT(*) AS n FROM a WHERE x > 0 GROUP BY ALL HAVING COUNT(*) > 1",
        "SELECT k, COUNT(*) AS n FROM a WHERE x > 0 GROUP BY k HAVING COUNT(*) > 1",
    );
    // a key listed twice is one key
    proves(
        "SELECT k, k AS k2, COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT k, k AS k2, COUNT(*) AS n FROM a GROUP BY k",
    );
}

#[test]
fn group_by_all_negatives_are_never_proven() {
    // fewer keys than the select lists
    never_proves(
        "SELECT k, y, COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT k, y, COUNT(*) AS n FROM a GROUP BY k",
    );
    // more keys than the select lists
    never_proves(
        "SELECT k, COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT k, COUNT(*) AS n FROM a GROUP BY k, y",
    );
    // a select item that is an expression of a key is part of the key
    never_proves(
        "SELECT k, x + 1 AS x1, COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT k, x + 1 AS x1, COUNT(*) AS n FROM a GROUP BY k",
    );
    // a name that is also an alias of another item is not expanded (an explicit `GROUP BY` name
    // would resolve to the alias first)
    never_proves(
        "SELECT x AS y, y AS x, COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT x AS y, y AS x, COUNT(*) AS n FROM a GROUP BY x, y",
    );
    // all aggregates: there is no key to expand, and a grouped constant is not a key list
    never_proves(
        "SELECT COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT COUNT(*) AS n FROM a GROUP BY 1",
    );
    never_proves(
        "SELECT 1 AS one, COUNT(*) AS n FROM a GROUP BY ALL",
        "SELECT 1 AS one, COUNT(*) AS n FROM a GROUP BY 1",
    );
}

// ---------------------------------------------------------------------------------------------
// QUALIFY with ROW_NUMBER as a dedupe

const LATEST: &str =
    "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) = 1";

#[test]
fn qualify_dedupe_with_a_total_order() {
    // the order covers the unique key `id`, so the row picked is the same on every run
    proves(
        LATEST,
        "SELECT k, x FROM (SELECT k, x, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) AS rn \
         FROM ev) AS d WHERE rn = 1",
    );
    proves(
        LATEST,
        "SELECT k, x FROM ev WHERE TRUE QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) <= 1",
    );
    proves(
        LATEST,
        "SELECT k, x FROM ev QUALIFY 1 = ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id)",
    );
    // a renamed column, and the filter below the numbering
    proves(
        "SELECT k, x AS latest FROM ev WHERE x > 0 \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
        "SELECT d.k, d.x AS latest FROM (SELECT k, x, ROW_NUMBER() OVER \
         (PARTITION BY k ORDER BY x DESC, id) AS rn FROM ev WHERE x > 0) AS d WHERE d.rn = 1",
    );
}

#[test]
fn qualify_dedupe_over_a_grouped_select() {
    // grouping runs before the numbering in both spellings; the keys are unique per group
    proves(
        "SELECT k, COUNT(*) AS n FROM a GROUP BY k QUALIFY ROW_NUMBER() OVER (ORDER BY k) = 1",
        "SELECT d.k, d.n FROM (SELECT k, COUNT(*) AS n, ROW_NUMBER() OVER (ORDER BY k) AS rn \
         FROM a GROUP BY k) AS d WHERE d.rn = 1",
    );
}

#[test]
fn qualify_dedupe_negatives_are_never_proven() {
    // another direction, partition or number
    never_proves(
        LATEST,
        "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x, id) = 1",
    );
    never_proves(
        LATEST,
        "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (ORDER BY x DESC, id) = 1",
    );
    never_proves(
        LATEST,
        "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) <= 2",
    );
    // a filter above the numbering is not a filter below it
    never_proves(
        "SELECT k, x FROM ev WHERE x > 0 QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
        "SELECT k, x FROM (SELECT k, x, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) AS rn \
         FROM ev) AS d WHERE rn = 1 AND x > 0",
    );
    // DISTINCT runs after the filter in one query and before it in the other
    never_proves(
        "SELECT DISTINCT k FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
        "SELECT k FROM (SELECT DISTINCT k, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) AS rn \
         FROM ev) AS d WHERE rn = 1",
    );
    // RANK keeps ties, ROW_NUMBER picks one
    never_proves(
        LATEST,
        "SELECT k, x FROM ev QUALIFY RANK() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
    );
}

#[test]
fn a_dedupe_without_a_total_order_is_not_proven_equal_to_anything() {
    // the order does not cover a key: which row of a tie is numbered first is unspecified, so
    // even two spellings of the same dedupe stay unknown ...
    let tied = "SELECT k, x FROM a QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) = 1";
    let spelled =
        "SELECT k, x FROM (SELECT k, x, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x) AS rn \
                   FROM a) AS d WHERE rn = 1";
    let res = prove(tied, spelled);
    assert_eq!(res.status, EquivalenceStatus::Unknown, "{res:#?}");
    assert_eq!(
        res.unknown_reason.expect("a reason").code,
        UnknownReasonCode::Nondeterministic
    );
    never_proves(
        tied,
        "SELECT k, x FROM a QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC) = 1",
    );
    // ... unless the caller says ties are broken the same way in both
    let assumed = ProveOptions {
        same_tie_breaking: true,
        ..options()
    };
    let res = prove_equivalent(tied, spelled, &assumed);
    assert!(res.proven(), "{}", res.reason);
    assert!(
        res.assumptions.iter().any(|a| a.contains("tie")),
        "the tie-breaking assumption is recorded: {:?}",
        res.assumptions
    );
    // the assumption never turns a different order into the same one
    let res = prove_equivalent(
        tied,
        "SELECT k, x FROM a QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC) = 1",
        &assumed,
    );
    assert!(!res.proven(), "{}", res.reason);
}

// ---------------------------------------------------------------------------------------------
// joins to a calendar table on a week or period key

const WEEKLY: &str =
    "SELECT o.id, c.label FROM ord o JOIN cal c ON DATE_TRUNC(o.d, WEEK(MONDAY)) = c.wk";

#[test]
fn a_calendar_join_on_a_week_key() {
    proves(
        WEEKLY,
        "SELECT o.id, c.label FROM cal c JOIN ord o ON c.wk = DATE_TRUNC(o.d, WEEK(MONDAY))",
    );
    proves(
        "SELECT c.label, SUM(o.amt) AS total FROM ord o JOIN cal c ON DATE_TRUNC(o.d, WEEK(MONDAY)) = c.wk GROUP BY c.label",
        "SELECT c.label, SUM(o.amt) AS total FROM cal c JOIN ord o ON c.wk = DATE_TRUNC(o.d, WEEK(MONDAY)) GROUP BY ALL",
    );
}

#[test]
fn calendar_join_negatives_are_never_proven() {
    // the first day of the week
    never_proves(
        WEEKLY,
        "SELECT o.id, c.label FROM ord o JOIN cal c ON DATE_TRUNC(o.d, WEEK(SUNDAY)) = c.wk",
    );
    // another period
    never_proves(
        WEEKLY,
        "SELECT o.id, c.label FROM ord o JOIN cal c ON DATE_TRUNC(o.d, MONTH) = c.wk",
    );
    // an outer join keeps the days that no calendar row covers
    never_proves(
        WEEKLY,
        "SELECT o.id, c.label FROM ord o LEFT JOIN cal c ON DATE_TRUNC(o.d, WEEK(MONDAY)) = c.wk",
    );
}

// ---------------------------------------------------------------------------------------------
// the rewrites agree with the evaluator

mod evaluated {
    use kumosql_eval::{evaluate, Database, EvalOptions, EvalType, Table, Value};
    use Value::{Int64 as I, Null as N};

    fn database() -> Database {
        let ints = |names: &[&str]| -> Vec<(String, EvalType)> {
            names
                .iter()
                .map(|n| (n.to_string(), EvalType::Int64))
                .collect()
        };
        let mut db = Database::new();
        // duplicates, NULL values and NULL keys, so a padding or a grouping mistake shows
        db.add(
            "a",
            Table::new(
                ints(&["k", "x", "y"]),
                vec![
                    vec![I(1), I(5), I(7)],
                    vec![I(1), I(5), I(7)],
                    vec![I(1), N, I(8)],
                    vec![I(2), I(3), N],
                    vec![N, I(4), I(4)],
                    vec![N, I(4), I(4)],
                ],
            ),
        );
        db.add(
            "b",
            Table::new(
                ints(&["k", "y", "z"]),
                vec![
                    vec![I(1), I(7), I(9)],
                    vec![I(2), N, N],
                    vec![N, I(4), I(1)],
                    vec![N, I(4), I(1)],
                ],
            ),
        );
        db.add(
            "ev",
            Table::new(
                ints(&["id", "k", "x"]),
                vec![
                    vec![I(1), I(1), I(5)],
                    vec![I(2), I(1), I(5)],
                    vec![I(3), I(1), I(2)],
                    vec![I(4), I(2), N],
                    vec![I(5), N, I(1)],
                    vec![I(6), N, I(1)],
                ],
            ),
        );
        db
    }

    fn bag(sql: &str) -> Vec<String> {
        let result = evaluate(sql, &database(), &EvalOptions::default())
            .unwrap_or_else(|e| panic!("{sql}\n  failed: {e}"));
        let mut rows: Vec<String> = result.rows.iter().map(|r| format!("{r:?}")).collect();
        rows.sort();
        rows
    }

    fn same(l: &str, r: &str) {
        assert_eq!(bag(l), bag(r), "{l}\n  vs {r}");
    }

    #[test]
    fn by_name_and_its_positional_form_return_the_same_rows() {
        same(
            "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
            "SELECT k, x, NULL AS z FROM a UNION ALL SELECT k, NULL AS x, z FROM b",
        );
        same(
            "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b \
             FULL OUTER UNION ALL BY NAME SELECT y, k FROM a",
            "SELECT k, x, NULL AS z, NULL AS y FROM a \
             UNION ALL SELECT k, NULL AS x, z, NULL AS y FROM b \
             UNION ALL SELECT k, NULL AS x, NULL AS z, y FROM a",
        );
        same(
            "SELECT k, x FROM a UNION ALL BY NAME SELECT x, k FROM a",
            "SELECT k, x FROM a UNION ALL SELECT k, x FROM a",
        );
        same(
            "SELECT k, x FROM a INNER UNION ALL BY NAME SELECT k, y FROM b",
            "SELECT k FROM a UNION ALL SELECT k FROM b",
        );
        same(
            "SELECT k, x FROM a UNION ALL CORRESPONDING SELECT k, y FROM b",
            "SELECT k FROM a UNION ALL SELECT k FROM b",
        );
        same(
            "SELECT k, x FROM a LEFT UNION ALL BY NAME SELECT k, y FROM b",
            "SELECT k, x FROM a UNION ALL SELECT k, NULL AS x FROM b",
        );
        same(
            "SELECT k, x FROM a LEFT UNION ALL BY NAME ON (k) SELECT k, y FROM b",
            "SELECT k FROM a UNION ALL SELECT k FROM b",
        );
        // NULL matches NULL when the rows are compared
        same(
            "SELECT k, x FROM a FULL OUTER UNION DISTINCT BY NAME SELECT k, z FROM b",
            "SELECT k, x, NULL AS z FROM a UNION DISTINCT SELECT k, NULL AS x, z FROM b",
        );
        same(
            "SELECT k, y FROM a FULL OUTER INTERSECT DISTINCT BY NAME SELECT k, y FROM b",
            "SELECT k, y FROM a INTERSECT DISTINCT SELECT k, y FROM b",
        );
        same(
            "SELECT k, y FROM a FULL OUTER EXCEPT DISTINCT BY NAME SELECT y, k FROM b",
            "SELECT k, y FROM a EXCEPT DISTINCT SELECT k, y FROM b",
        );
    }

    #[test]
    fn group_by_all_and_its_explicit_keys_return_the_same_rows() {
        same(
            "SELECT k, y, COUNT(*) AS n, SUM(x) AS s FROM a GROUP BY ALL",
            "SELECT k, y, COUNT(*) AS n, SUM(x) AS s FROM a GROUP BY k, y",
        );
        same(
            "SELECT k + 1 AS k1, COALESCE(SUM(x), 0) AS s FROM a GROUP BY ALL",
            "SELECT k + 1 AS k1, COALESCE(SUM(x), 0) AS s FROM a GROUP BY k + 1",
        );
    }

    #[test]
    fn a_dedupe_and_its_qualify_form_return_the_same_rows() {
        same(
            "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
            "SELECT k, x FROM (SELECT k, x, ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) AS rn \
             FROM ev) AS d WHERE rn = 1",
        );
        same(
            "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
            "SELECT k, x FROM ev QUALIFY ROW_NUMBER() OVER (PARTITION BY k ORDER BY x DESC, id) <= 1",
        );
    }
}

#[test]
fn a_by_name_set_operation_left_as_written_is_never_read_as_positional() {
    // each pair differs only in that one spelling matches by name; none of the by-name
    // operations can be lined up (a star, a computed column that would be dropped, DISTINCT)
    for (by_name, positional) in [
        (
            "SELECT k, x FROM a FULL OUTER UNION ALL BY NAME SELECT * FROM b",
            "SELECT k, x FROM a UNION ALL SELECT * FROM b",
        ),
        (
            "SELECT * FROM a FULL OUTER UNION ALL BY NAME SELECT k, z FROM b",
            "SELECT * FROM a UNION ALL SELECT k, z FROM b",
        ),
        (
            "SELECT DISTINCT k, x FROM a INNER UNION ALL BY NAME SELECT k, y FROM b",
            "SELECT DISTINCT k, x FROM a UNION ALL SELECT k, y FROM b",
        ),
        (
            "SELECT k, x / y AS q FROM a INNER UNION ALL BY NAME SELECT k, z AS w FROM b",
            "SELECT k, x / y AS q FROM a UNION ALL SELECT k, z AS w FROM b",
        ),
    ] {
        never_proves(by_name, positional);
        let res = prove(by_name, positional);
        assert_ne!(res.status, EquivalenceStatus::Proven, "{by_name}");
    }
}
