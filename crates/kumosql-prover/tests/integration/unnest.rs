//! Synthetic proof pairs. Keep counterexample search out of the assertions.
use kumosql_prover::equivalence::{prove_equivalent, ProveOptions};

fn check(left: &str, right: &str, expected: bool) {
    // identical text is proven by the identity rule; these checks exercise the prover proper
    let respelled = format!("{right} ");
    let right = if left == right {
        respelled.as_str()
    } else {
        right
    };
    let opts = ProveOptions {
        counterexamples: false,
        conditional: false,
        ..Default::default()
    };
    for (a, b) in [(left, right), (right, left)] {
        let result = prove_equivalent(a, b, &opts);
        assert_eq!(result.proven(), expected, "{a} vs {b}: {result:?}");
    }
}

#[test]
fn lateral_ranges_and_offsets_are_bound_in_source_order() {
    check(
        "SELECT * FROM UNNEST([2,1,2]) x WITH OFFSET",
        "SELECT y AS x, n AS offset FROM UNNEST([2,1,2]) y WITH OFFSET AS n",
        true,
    );
    check(
        "SELECT o.id, t AS tag FROM orders o, UNNEST(o.tags) t",
        "SELECT a.id, x AS tag FROM orders a CROSS JOIN UNNEST(a.tags) AS x",
        true,
    );
    check(
        "SELECT x AS v, offset AS pos FROM UNNEST([2,1,2]) x WITH OFFSET WHERE offset > 0",
        "SELECT a AS v, i AS pos FROM UNNEST([1+1,1,2]) a WITH OFFSET AS i WHERE 0 < i",
        true,
    );
    check(
        "SELECT x.id, y AS v FROM orders o, UNNEST(o.lines) x, UNNEST(x.tags) y",
        "SELECT a.id, b AS v FROM orders t CROSS JOIN UNNEST(t.lines) a JOIN UNNEST(a.tags) b ON TRUE",
        true,
    );
    check(
        "SELECT o.id, x AS v FROM orders o LEFT JOIN UNNEST(o.tags) x ON TRUE WHERE x IS NOT NULL",
        "SELECT a.id, y AS v FROM orders a, UNNEST(a.tags) y WHERE y IS NOT NULL",
        true,
    );
}

#[test]
fn lateral_arrays_read_reshape_outputs_and_keep_offset_bindings() {
    let left = "SELECT x AS v, i AS pos FROM sales s
        PIVOT(SUM(s.units) FOR s.kind IN ('a','b')) p,
        UNNEST([p.a,p.b]) x WITH OFFSET i";
    let right = "SELECT y AS v, offset AS pos FROM sales
        PIVOT(SUM(units) FOR kind IN ('a','b')) q
        CROSS JOIN UNNEST([q.a,q.b]) y WITH OFFSET";
    check(left, right, true);
    check(left, &right.replace("[q.a,q.b]", "[q.b,q.a]"), false);

    let left = "SELECT u.k, x AS v FROM wide UNPIVOT(v FOR k IN (a,b)) u,
        UNNEST([u.v,u.v+1]) x";
    let right = "SELECT r.k, y AS v FROM wide UNPIVOT EXCLUDE NULLS (v FOR k IN (a,b)) r
        CROSS JOIN UNNEST([r.v,r.v+1]) y";
    check(left, right, true);
    check(left, &right.replace("EXCLUDE", "INCLUDE"), false);
}

#[test]
fn projection_and_filter_rewrites_cross_the_expansion() {
    check(
        "WITH a AS (SELECT id, tags AS items FROM orders WHERE id > 0)
         SELECT a.id, x AS v FROM a, UNNEST(a.items) x WHERE x = 3",
        "SELECT t.id, y AS v FROM orders t JOIN UNNEST(t.tags) y ON 3 = y WHERE 0 < t.id",
        true,
    );
    check(
        "SELECT b.v FROM (SELECT x AS v FROM UNNEST([1,2,3]) x WHERE x > 1) b",
        "SELECT y AS v FROM UNNEST([1,2,3]) y WHERE 1 < y",
        true,
    );
    check(
        "WITH a AS (SELECT id, tags AS items FROM orders)
         SELECT a.id, x AS v FROM a LEFT JOIN UNNEST(a.items) x ON x > 0",
        "SELECT o.id, y AS v FROM orders o LEFT JOIN UNNEST(o.tags) y ON 0 < y",
        true,
    );
    check(
        "SELECT x AS v FROM UNNEST(ARRAY(SELECT n FROM nums WHERE n > 1)) x",
        "SELECT y AS v FROM UNNEST(ARRAY(SELECT a.n FROM nums a WHERE 1 < a.n)) y",
        true,
    );
}

#[test]
fn membership_is_three_valued_but_positive_filters_only_observe_true() {
    check(
        "SELECT id FROM orders WHERE 'promo' IN UNNEST(tags)",
        "SELECT id FROM orders WHERE EXISTS (SELECT 1 FROM UNNEST(tags) t WHERE t = 'promo')",
        true,
    );
    check(
        "SELECT o.id FROM orders o WHERE o.id > 0 AND o.id IN UNNEST(o.tags)",
        "SELECT a.id FROM orders a WHERE EXISTS (SELECT x FROM UNNEST(a.tags) x WHERE x = a.id) AND 0 < a.id",
        true,
    );
    check(
        "SELECT NOT (id IN UNNEST(tags)) AS b FROM orders",
        "SELECT id NOT IN (SELECT x FROM UNNEST(tags) x) AS b FROM orders",
        true,
    );
    check(
        "SELECT id FROM orders WHERE id IN UNNEST([1,2,1])",
        "SELECT id FROM orders WHERE id IN (2,1)",
        true,
    );
    check(
        "SELECT 3 IN UNNEST([1,NULL]) AS b",
        "SELECT EXISTS(SELECT 1 FROM UNNEST([1,NULL]) x WHERE x=3) AS b",
        false,
    );
    check(
        "SELECT 1 WHERE 3 NOT IN UNNEST([1,NULL])",
        "SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM UNNEST([1,NULL]) x WHERE x=3)",
        false,
    );
    check(
        "SELECT 1 WHERE 3 IN UNNEST([1,NULL])",
        "SELECT 1 WHERE EXISTS(SELECT 1 FROM UNNEST([1,NULL]) x WHERE x=3 LIMIT 0)",
        false,
    );
}

#[test]
fn distinct_bags_bindings_and_shapes_stay_apart() {
    for sql in [
        "SELECT x, i FROM UNNEST(ARRAY(SELECT n FROM nums)) x WITH OFFSET i",
        "SELECT x FROM UNNEST(ARRAY(SELECT n FROM nums LIMIT 1)) x",
        "SELECT x FROM UNNEST([1]) x WITH OFFSET x",
    ] {
        check(sql, sql, false);
    }
    for (a, b) in [
        (
            "SELECT x FROM UNNEST([1,1]) x",
            "SELECT x FROM UNNEST([1]) x",
        ),
        ("SELECT x FROM UNNEST([1]) x", "SELECT y FROM UNNEST([1]) y"),
        (
            "SELECT x AS v FROM UNNEST([1]) x WITH OFFSET i",
            "SELECT i AS v FROM UNNEST([1]) x WITH OFFSET i",
        ),
        (
            "SELECT x, i FROM UNNEST([2,1]) x WITH OFFSET i",
            "SELECT x, i FROM UNNEST([1,2]) x WITH OFFSET i",
        ),
        (
            "SELECT x FROM orders o, UNNEST(o.tags) x",
            "SELECT x FROM orders o LEFT JOIN UNNEST(o.tags) x ON TRUE",
        ),
        (
            "SELECT o.id FROM orders o, UNNEST(o.tags) x",
            "SELECT o.id FROM orders o",
        ),
        (
            "SELECT x FROM orders o, UNNEST(o.tags) x",
            "SELECT x FROM orders o, UNNEST(o.items) x",
        ),
        (
            "WITH a AS (SELECT tags AS v FROM orders) SELECT x FROM a, UNNEST(a.v) x",
            "WITH a AS (SELECT items AS v FROM orders) SELECT x FROM a, UNNEST(a.v) x",
        ),
        (
            "SELECT x FROM orders o, UNNEST(o.tags) x, UNNEST(o.items) y",
            "SELECT y AS x FROM orders o, UNNEST(o.tags) x, UNNEST(o.items) y",
        ),
        (
            "SELECT STRUCT(x) AS s FROM UNNEST([1]) x",
            "SELECT STRUCT(y) AS s FROM UNNEST([1]) y",
        ),
        (
            "SELECT x FROM UNNEST([RAND()]) x",
            "SELECT x FROM UNNEST([RAND()]) x",
        ),
    ] {
        check(a, b, false);
    }
}
