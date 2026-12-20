//! Targeted rules: pairs aimed at one rule, premise or semantic edge each.
//!
//! Every pair goes through the public prover with exactly the schema listed here. Only a proven
//! pair is challenged; the others are reported as `not_proven` and never counted as coverage.
//! Some pairs are deliberately not equivalent: if a future prover proves one, the challenge must
//! catch it. The data is synthetic.

use kumosql::prover::{
    prove_equivalent, EquivalenceResult, ProveOptions, ProverSchema, TableSchema,
};

use super::challenge::{Candidate, RUN_TIMEOUT};

pub struct Target {
    pub id: &'static str,
    /// The rule, premise or edge the pair aims at.
    pub rule: &'static str,
    pub left: &'static str,
    pub right: &'static str,
    pub tables: &'static [(&'static str, &'static [(&'static str, &'static str)])],
    pub not_null: &'static [(&'static str, &'static str)],
    pub unique_keys: &'static [(&'static str, &'static [&'static str])],
    pub ordered: bool,
}

const T_FLOAT: &[(&str, &[(&str, &str)])] = &[("t", &[("x", "FLOAT64"), ("y", "INT64")])];
const T_INT: &[(&str, &[(&str, &str)])] = &[("t", &[("x", "INT64"), ("y", "INT64")])];
const ORDERS_CUSTOMERS: &[(&str, &[(&str, &str)])] = &[
    ("o", &[("id", "INT64"), ("cid", "INT64")]),
    ("c", &[("id", "INT64"), ("name", "STRING")]),
];
const KV: &[(&str, &[(&str, &str)])] = &[("t", &[("k", "INT64"), ("v", "STRING")])];
const MIXED: &[(&str, &[(&str, &str)])] =
    &[("t", &[("f", "FLOAT64"), ("x", "INT64"), ("y", "INT64")])];
const TWO: &[(&str, &[(&str, &str)])] = &[("t", &[("a", "INT64")]), ("u", &[("b", "INT64")])];
const DIV: &[(&str, &[(&str, &str)])] = &[("t", &[("a", "INT64"), ("b", "INT64")])];
const SCORES: &[(&str, &[(&str, &str)])] = &[("t", &[("id", "INT64"), ("score", "INT64")])];
const STRINGS: &[(&str, &[(&str, &str)])] = &[("t", &[("s", "STRING")])];

pub fn targets() -> Vec<Target> {
    let t = |id, rule, left, right, tables| Target {
        id,
        rule,
        left,
        right,
        tables,
        not_null: &[],
        unique_keys: &[],
        ordered: false,
    };
    vec![
        t(
            "nan_not_lt_vs_ge",
            "#301 FLOAT64 negated comparison (NaN premise)",
            "SELECT x FROM t WHERE NOT (x < 0)",
            "SELECT x FROM t WHERE x >= 0",
            T_FLOAT,
        ),
        t(
            "nan_ge_vs_not_lt",
            "#301 reverse direction",
            "SELECT x FROM t WHERE x >= 0",
            "SELECT x FROM t WHERE NOT (x < 0)",
            T_FLOAT,
        ),
        t(
            "int_not_lt_vs_ge",
            "#301 INT64 control: no NaN premise needed",
            "SELECT x FROM t WHERE NOT (x < 0)",
            "SELECT x FROM t WHERE x >= 0",
            T_INT,
        ),
        t(
            "float_weaker_conjunct",
            "dropping an implied FLOAT64 conjunct",
            "SELECT x FROM t WHERE x > 1 AND x > 0",
            "SELECT x FROM t WHERE x > 1",
            T_FLOAT,
        ),
        t(
            "int_weaker_conjunct",
            "dropping an implied INT64 conjunct",
            "SELECT x FROM t WHERE x > 10 AND x > 5",
            "SELECT x FROM t WHERE x > 10",
            T_INT,
        ),
        Target {
            unique_keys: &[("c", &["id"])],
            ..t(
                "left_join_unique_key",
                "LEFT JOIN elimination needing a unique key",
                "SELECT o.id, o.cid FROM o LEFT JOIN c ON o.cid = c.id",
                "SELECT o.id, o.cid FROM o",
                ORDERS_CUSTOMERS,
            )
        },
        t(
            "left_join_without_key",
            "LEFT JOIN elimination without a key (not equivalent)",
            "SELECT o.id, o.cid FROM o LEFT JOIN c ON o.cid = c.id",
            "SELECT o.id, o.cid FROM o",
            ORDERS_CUSTOMERS,
        ),
        Target {
            unique_keys: &[("t", &["k"])],
            ..t(
                "distinct_on_unique_key",
                "DISTINCT removal on a declared key",
                "SELECT DISTINCT k, v FROM t",
                "SELECT k, v FROM t",
                KV,
            )
        },
        Target {
            not_null: &[("t", "v")],
            ..t(
                "count_not_null_column",
                "COUNT(column) as COUNT(*) on a NOT NULL column",
                "SELECT COUNT(v) AS n FROM t",
                "SELECT COUNT(*) AS n FROM t",
                KV,
            )
        },
        t(
            "float_int_equality_2_53",
            "#91 transitivity across INT64 and FLOAT64 (not equivalent)",
            "SELECT x FROM t WHERE f = x AND f = y",
            "SELECT x FROM t WHERE f = x AND f = y AND x = y",
            MIXED,
        ),
        t(
            "plus_minus_one",
            "arithmetic identity that can overflow",
            "SELECT x + 1 - 1 AS w FROM t",
            "SELECT x AS w FROM t",
            T_INT,
        ),
        t(
            "conjunct_order_division",
            "conjunct reordering around a failing division",
            "SELECT a FROM t WHERE b <> 0 AND a / b > 1",
            "SELECT a FROM t WHERE a / b > 1 AND b <> 0",
            DIV,
        ),
        t(
            "coalesce_ifnull",
            "COALESCE as IFNULL",
            "SELECT COALESCE(x, 0) AS v FROM t",
            "SELECT IFNULL(x, 0) AS v FROM t",
            T_INT,
        ),
        t(
            "in_vs_exists",
            "IN subquery as EXISTS",
            "SELECT a FROM t WHERE a IN (SELECT b FROM u)",
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.b = t.a)",
            TWO,
        ),
        t(
            "not_in_vs_not_exists",
            "NOT IN as NOT EXISTS with NULLs (not equivalent)",
            "SELECT a FROM t WHERE a NOT IN (SELECT b FROM u)",
            "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.b = t.a)",
            TWO,
        ),
        t(
            "union_all_commutes",
            "UNION ALL branch order",
            "SELECT a FROM t UNION ALL SELECT b FROM u",
            "SELECT b AS a FROM u UNION ALL SELECT a FROM t",
            TWO,
        ),
        t(
            "distinct_as_group_by",
            "DISTINCT as GROUP BY over FLOAT64 (NaN groups together)",
            "SELECT DISTINCT x FROM t",
            "SELECT x FROM t GROUP BY x",
            T_FLOAT,
        ),
        Target {
            ordered: true,
            ..t(
                "order_limit_ties",
                "ORDER BY with ties under LIMIT (not equivalent)",
                "SELECT id FROM t ORDER BY score LIMIT 1",
                "SELECT id FROM t ORDER BY score, id LIMIT 1",
                SCORES,
            )
        },
        t(
            "collated_equality",
            "case-insensitive collation (evaluator has none)",
            "SELECT s FROM t WHERE COLLATE(s, 'und:ci') = 'a'",
            "SELECT s FROM t WHERE LOWER(s) = 'a'",
            STRINGS,
        ),
        t(
            "string_equality_commutes",
            "binary STRING equality operand order",
            "SELECT s FROM t WHERE s = 'a'",
            "SELECT s FROM t WHERE 'a' = s",
            STRINGS,
        ),
        t(
            "int_float_literal",
            "INT64 column against a FLOAT64 literal (mixed coercion)",
            "SELECT x FROM t WHERE x = 1.0",
            "SELECT x FROM t WHERE x = 1",
            T_INT,
        ),
        t(
            "int_float_column_commutes",
            "INT64 against FLOAT64 column equality operand order",
            "SELECT x FROM t WHERE f = x",
            "SELECT x FROM t WHERE x = f",
            MIXED,
        ),
        t(
            "cast_rounds_at_2_53",
            "INT64 compared after a FLOAT64 cast (not equivalent above 2^53)",
            "SELECT x FROM t WHERE CAST(x AS FLOAT64) > 9007199254740992",
            "SELECT x FROM t WHERE x > 9007199254740992",
            T_INT,
        ),
        t(
            "min_vs_order_limit",
            "MIN against ORDER BY LIMIT 1 (not equivalent on empty input)",
            "SELECT MIN(x) AS m FROM t",
            "SELECT x AS m FROM t ORDER BY x LIMIT 1",
            T_INT,
        ),
        t(
            "float_sum_regroup",
            "FLOAT64 SUM over the same rows (inexact reduction premise)",
            "SELECT SUM(x) AS s FROM t",
            "SELECT SUM(x) AS s FROM (SELECT x FROM t)",
            T_FLOAT,
        ),
        t(
            "identity_control",
            "identical text: counted apart from substantive pairs",
            "SELECT x FROM t",
            "SELECT x FROM t",
            T_INT,
        ),
    ]
}

pub fn schema(target: &Target) -> ProverSchema {
    let mut schema = ProverSchema::new();
    for (name, cols) in target.tables {
        let mut t = TableSchema::new(cols.iter().map(|(c, _)| *c))
            .with_types(cols.iter().map(|(c, ty)| (*c, *ty)));
        let nn: Vec<&str> = target
            .not_null
            .iter()
            .filter(|(tn, _)| tn == name)
            .map(|(_, c)| *c)
            .collect();
        if !nn.is_empty() {
            t = t.with_not_null(nn);
        }
        for (tn, key) in target.unique_keys {
            if tn == name {
                t = t.with_unique_key(key.iter().copied());
            }
        }
        schema.add_table(name, t);
    }
    schema
}

pub fn prove(target: &Target) -> EquivalenceResult {
    let options = ProveOptions {
        schema: Some(schema(target)),
        ignore_row_order: !target.ordered,
        timeout: Some(RUN_TIMEOUT),
        ..ProveOptions::default()
    };
    prove_equivalent(target.left, target.right, &options)
}

/// The candidate for a target, or the unproven result (boxed: it is large).
pub fn candidate(target: &Target) -> Result<Candidate, Box<EquivalenceResult>> {
    let result = prove(target);
    if !result.proven() {
        return Err(Box::new(result));
    }
    Ok(Candidate {
        id: target.id.to_string(),
        origin: "targeted",
        family: target.rule.to_string(),
        mode: "targeted",
        left_sql: target.left.to_string(),
        right_sql: target.right.to_string(),
        tables: target
            .tables
            .iter()
            .map(|(n, cols)| {
                (
                    n.to_string(),
                    cols.iter()
                        .map(|(c, t)| (c.to_string(), t.to_string()))
                        .collect(),
                )
            })
            .collect(),
        schema: Some(schema(target)),
        ordered: target.ordered,
        compare_names: true,
        same_tie_breaking: false,
        discharged: Vec::new(),
        identity: target
            .left
            .split_whitespace()
            .eq(target.right.split_whitespace()),
        // the facts the proof actually consumed, not the facts supplied
        evidence_mode: if super::premises::premises(&result.assumptions, &[])
            .iter()
            .any(|p| p.authorized)
        {
            "authorized_assumptions".into()
        } else {
            "names_and_types".into()
        },
        analyst_outcome: "not_scored".into(),
        proof: result,
    })
}
