use super::*;
use kumosql_sql::parse_query;

mod reshape;

fn source(table: &str) -> Source {
    Source {
        environment: "prod".into(),
        table: TableName::parse(table),
    }
}

fn catalog() -> Catalog {
    let mut c = Catalog {
        environment: "prod".into(),
        ..Catalog::default()
    };
    for t in ["orders", "dim", "p.ds.T"] {
        c.tables.insert(
            source(t),
            vec![
                ("K".into(), Some(Domain::Int64)),
                ("region".into(), Some(Domain::Int64)),
                ("price".into(), Some(Domain::Float64)),
                (
                    "label".into(),
                    Some(Domain::String(Some(
                        if t == "dim" { "" } else { "und:ci" }.into(),
                    ))),
                ),
                ("unknown_type".into(), None),
            ],
        );
    }
    c
}

fn check(sql: &str, f: impl FnOnce(&Plan, NodeId)) {
    let query = parse_query(sql).unwrap();
    let (p, root) = Plan::lower(&query, &catalog()).unwrap();
    f(&p, root)
}

fn refuses(sql: &str, b: Barrier) {
    assert_eq!(
        Plan::lower(&parse_query(sql).unwrap(), &catalog()).err(),
        Some(b)
    );
}

fn bound(sql: &str) -> Option<usize> {
    let query = parse_query(sql).unwrap();
    let (p, root) = Plan::lower(&query, &catalog()).unwrap();
    let Op::Project(join) = p.nodes[root.0].op else {
        panic!()
    };
    p.grouped_join_bound(join).map(|v| v.len())
}

const ORDERS: &str = "WITH d AS (SELECT K, region, COUNT(*) AS n FROM dim GROUP BY K, region)
 SELECT o.K FROM orders o LEFT JOIN d ON d.K=o.K AND o.region=d.region";

#[test]
fn complete_keys_in_cte_and_inline() {
    assert_eq!(bound(ORDERS), Some(2));
    for rhs in [
        "SELECT K AS id, region FROM dim GROUP BY id, 2",
        "SELECT DISTINCT K AS id, region FROM dim",
    ] {
        let tail = "d ON (d.id=o.K AND o.region=d.region)";
        assert_eq!(
            bound(&format!(
                "SELECT o.K FROM orders o LEFT JOIN ({rhs}) {tail}"
            )),
            Some(2)
        );
        assert_eq!(
            bound(&format!(
                "WITH d AS ({rhs}) SELECT o.K FROM orders o LEFT JOIN {tail}"
            )),
            Some(2)
        );
    }
}

#[test]
fn relaxed_premises_cannot_certify_a_bound() {
    // (1,1), (1,2) survive grouping and can both match a probe of 1.
    for rhs in [
        "SELECT K FROM dim GROUP BY K,region",
        "SELECT DISTINCT K,region FROM dim",
        "SELECT K,region FROM dim",
        "SELECT K,region FROM dim GROUP BY K,region",
    ] {
        assert_eq!(
            bound(&format!(
                "SELECT o.K FROM orders o JOIN ({rhs}) d ON o.K=d.K AND d.K=o.K"
            )),
            None
        );
    }
    for on in [
        "o.K=d.K OR o.region=d.region",
        "o.K=d.K AND d.region=d.region",
        "o.K=d.K AND o.region=o.region",
    ] {
        assert_eq!(
            bound(&format!(
                "SELECT o.K FROM orders o JOIN (SELECT DISTINCT K,region FROM dim) d ON {on}"
            )),
            None
        );
    }
    // 2^53 and 2^53+1 collapse as FLOAT64. 'A' and 'a' can match under und:ci.
    for (key, on) in [
        ("K", "o.price=d.K"),
        ("K", "CAST(d.K AS FLOAT64)=o.price"),
        ("label", "o.label=d.label"),
        ("unknown_type", "o.unknown_type=d.unknown_type"),
    ] {
        assert_eq!(
            bound(&format!(
                "SELECT o.K FROM orders o JOIN (SELECT DISTINCT {key} FROM dim) d ON {on}"
            )),
            None
        );
    }
    refuses(
        "SELECT COLLATE(label,'und:ci') FROM dim",
        Barrier::Collation,
    );
}

#[test]
fn exact_identity_and_open_layout() {
    check("SELECT a.K,b.K,c.K,d.K FROM `p.ds.T` a JOIN ds.T b ON a.K=b.K JOIN p.ds.t c ON a.K=c.K JOIN q.ds.T d ON a.K=d.K", |p,root| {
        let types:Vec<_> = p.nodes[root.0].slots.iter().map(|s| &p.slots[s.0].ty).collect();
        assert!(matches!(types[0],Type::Known(Domain::Int64)));
        for (t,name) in types[1..].iter().zip(["ds.T","p.ds.t","q.ds.T"]) {
            assert!(**t==Type::Column(source(name),"k".into()));
        }
        assert!(!p.nodes[root.0].open);
        assert!(p.nodes.iter().any(|n|n.open));
    });
    let mut c = catalog();
    c.environment = "staging".into();
    let q = parse_query("SELECT K FROM p.ds.T").unwrap();
    let (p, root) = Plan::lower(&q, &c).unwrap();
    assert!(
        matches!(&p.slots[p.nodes[root.0].slots[0].0].ty,Type::Column(s,_) if s.environment=="staging")
    );
    refuses("SELECT * FROM ds.T", Barrier::OpenStar);
    refuses(
        "SELECT K FROM orders o JOIN missing m ON o.K=m.K",
        Barrier::Ambiguous,
    );
    refuses(
        "SELECT K FROM orders o JOIN dim d ON o.K=d.K",
        Barrier::Ambiguous,
    );
    refuses("SELECT absent FROM orders", Barrier::Unresolved);
}

#[test]
fn star_order_occurrences_and_symbolic_types() {
    check(
        "SELECT o.*,o.K AS Again FROM orders o WHERE o.K=1",
        |p, root| {
            let n = &p.nodes[root.0];
            let labels: Vec<_> = n
                .slots
                .iter()
                .map(|s| p.slots[s.0].name.as_deref().unwrap())
                .collect();
            assert_eq!(
                labels,
                ["K", "region", "price", "label", "unknown_type", "Again"]
            );
            assert!(matches!(
                p.expressions.last().unwrap().origin,
                Origin::Syntax(_)
            ));
            assert!(p
                .expressions
                .iter()
                .any(|e| matches!(e.origin, Origin::Star(_, 4))));
            assert!(p.expressions.iter().all(|e| e.span.is_none()));
            let Op::Project(input) = n.op else { panic!() };
            assert!(matches!(p.nodes[input.0].op, Op::Filter(..)));
        },
    );
    check(
        "SELECT a.K,a.k,b.K FROM absent a JOIN absent2 b ON a.K=b.K",
        |p, root| {
            let slots = &p.nodes[root.0].slots;
            let ty = |i: usize| &p.slots[slots[i].0].ty;
            assert!(ty(0) == ty(1) && ty(0) != ty(2));
        },
    );
}

#[test]
fn reads_are_fresh_and_nested_with_shadows_only_locally() {
    check("WITH d AS (SELECT K FROM orders) SELECT a.K,b.K,c.K FROM d a JOIN d b ON a.K=b.K JOIN (WITH d AS (SELECT K FROM dim) SELECT K FROM d) c ON b.K=c.K",|p,_| {
        let reads:Vec<_> = p.nodes.iter().filter_map(|n| match n.op {Op::Read{binding,definition}=>Some((binding,definition,n.slots[0])),_=>None}).collect();
        assert_eq!(reads.len(),4);
        assert_ne!(reads[0].0,reads[1].0);
        assert_eq!(reads[0].1,reads[1].1);
        assert_ne!(reads[0].2,reads[1].2);
        assert_ne!(reads[0].1,reads[2].1);
    });
    refuses("SELECT orders.K FROM orders o", Barrier::Unresolved);
    refuses(
        "SELECT o.K FROM orders o JOIN dim O ON o.K=o.K",
        Barrier::Duplicate,
    );
}

#[test]
fn correlation_requires_a_visible_unshadowed_binding() {
    check(
        "SELECT o.K FROM orders o WHERE EXISTS (SELECT 1 FROM dim d WHERE o.K=d.K)",
        |p, _| {
            assert!(p.expressions.iter().any(|e| matches!(
                e.kind,
                Scalar::Ref {
                    binding: BindingId(0),
                    depth: 1,
                    ..
                }
            )));
        },
    );
    refuses("SELECT o.K FROM orders o WHERE EXISTS (SELECT 1 FROM (SELECT region FROM dim) o WHERE o.K=1)",Barrier::Unresolved);
    refuses(
        "SELECT o.K FROM orders o JOIN (SELECT o.K) d ON o.K=d.K",
        Barrier::Unresolved,
    );
    refuses(
        "SELECT o.K FROM orders o WHERE EXISTS (SELECT 1 FROM missing WHERE K=1)",
        Barrier::Ambiguous,
    );
}

#[test]
fn on_retains_original_operands_before_extension() {
    check(
        "SELECT d.K FROM orders o LEFT JOIN dim d ON o.price=d.K",
        |p, root| {
            let Op::Project(join) = p.nodes[root.0].op else {
                panic!()
            };
            let Op::Join { on, .. } = p.nodes[join.0].op else {
                panic!()
            };
            let Scalar::Binary(a, _, b, Coercion::RightToFloat) = p.expressions[on.0].kind else {
                panic!()
            };
            assert!(matches!(
                p.expressions[a.0].ty,
                Type::Known(Domain::Float64)
            ));
            assert!(matches!(p.expressions[b.0].ty, Type::Known(Domain::Int64)));
            assert_eq!(p.expressions[b.0].nulls, Nullability::MaybeNull);
            assert_eq!(
                p.slots[p.nodes[root.0].slots[0].0].nulls,
                Nullability::Extended
            );
        },
    );
}

#[test]
fn explicit_global_and_evaluation_obligations() {
    check("SELECT COUNT(*) AS n FROM orders", |p, r| {
        assert!(matches!(p.nodes[r.0].op, Op::Group(_, Grouping::Global)));
        assert!(p.expressions[0].hazards.may_error);
    });
    check(
        "SELECT RAND(),CAST(price AS INT64),SAFE_CAST(price AS INT64) FROM orders",
        |p, _| {
            assert!(p.expressions[0].hazards.volatile);
            assert!(p.expressions[2].hazards.may_error);
            assert!(!p.expressions[4].hazards.may_error);
        },
    );
    check("SELECT DISTINCT label FROM dim", |p, r| {
        assert!(p.nodes[r.0].arbitrary_representative)
    });
}

#[test]
fn barriers_are_not_transparent() {
    for (sql, b) in [
        ("SELECT K FROM dim LIMIT 1", Barrier::SortOrLimit),
        ("SELECT 1 UNION ALL SELECT 2", Barrier::SetOrPipe),
        ("SELECT * FROM orders JOIN dim USING(K)", Barrier::Join),
        ("SELECT * EXCEPT(K) FROM orders", Barrier::StarModifier),
        ("SELECT K FROM dim GROUP BY ROLLUP(K)", Barrier::Grouping),
        ("SELECT ROW_NUMBER() OVER() FROM dim", Barrier::Window),
        (
            "SELECT * FROM UNNEST([1]) x WITH OFFSET x",
            Barrier::Duplicate,
        ),
        ("SELECT @param", Barrier::Expression),
    ] {
        refuses(sql, b);
    }
}

#[test]
fn unnest_binds_the_input_before_the_element_and_extends_both_outputs() {
    let mut catalog = catalog();
    catalog
        .tables
        .get_mut(&source("orders"))
        .unwrap()
        .push(("items".into(), Some(Domain::Array(Box::new(Domain::Int64)))));
    let q =
        parse_query("SELECT x, i FROM orders o LEFT JOIN UNNEST(o.items) x WITH OFFSET i ON i > 0")
            .unwrap();
    let (p, root) = Plan::lower(&q, &catalog).unwrap();
    let Op::Project(expansion) = p.nodes[root.0].op else {
        panic!()
    };
    let Op::Unnest {
        input,
        array,
        element,
        offset: Some(offset),
        binding,
        on: Some(on),
        kind: JoinKind::Left,
    } = p.nodes[expansion.0].op
    else {
        panic!()
    };
    assert!(p.nodes[input.0].slots.contains(&p.direct(array).unwrap()));
    assert!(matches!(p.slots[element.0].origin, Lineage::Element(b) if b == binding));
    assert!(matches!(p.slots[offset.0].origin, Lineage::Offset(b) if b == binding));
    assert_eq!(p.slots[offset.0].nulls, Nullability::NonNull);
    assert!(
        matches!(p.expressions[on.0].kind, Scalar::Binary(i, ..) if p.direct(i) == Some(offset))
    );
    for (&out, before) in p.nodes[root.0].slots.iter().zip([element, offset]) {
        let slot = &p.slots[p.projected(out).unwrap().0];
        assert_eq!(slot.nulls, Nullability::Extended);
        assert!(matches!(slot.origin, Lineage::Copy(id) if id == before));
    }
}

#[test]
fn literal_and_correlated_arrays_preserve_positions_and_membership() {
    check(
        "SELECT x, offset FROM UNNEST([2,1,2]) x WITH OFFSET",
        |p, root| {
            let Op::Project(input) = p.nodes[root.0].op else {
                panic!()
            };
            let Op::Unnest {
                array,
                offset: Some(_),
                ..
            } = p.nodes[input.0].op
            else {
                panic!()
            };
            assert!(
                matches!(&p.expressions[array.0].kind, Scalar::Array(items) if items.len() == 3)
            );
        },
    );
    check(
        "SELECT x NOT IN UNNEST([o.K, 1]) FROM orders o, UNNEST([o.K]) x",
        |p, root| {
            let Lineage::Output(id) = p.slots[p.nodes[root.0].slots[0].0].origin else {
                panic!()
            };
            assert!(matches!(
                p.expressions[id.0].kind,
                Scalar::InUnnest { negated: true, .. }
            ));
            assert_eq!(p.expressions[id.0].nulls, Nullability::MaybeNull);
        },
    );
}

#[test]
fn stable_ids_and_distinct_group_occurrences() {
    let q = parse_query(ORDERS).unwrap();
    let c = catalog();
    let run = || {
        let (p, root) = Plan::lower(&q, &c).unwrap();
        let Op::Project(join) = p.nodes[root.0].op else {
            panic!()
        };
        let refs: Vec<_> = p
            .expressions
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let Scalar::Ref {
                    binding,
                    slot,
                    depth,
                } = e.kind
                else {
                    return None;
                };
                Some((ExprId(i), e.scope, binding, slot, depth))
            })
            .collect();
        let Op::Group(_, Grouping::Keys(keys)) = &p.nodes[1].op else {
            panic!()
        };
        let Origin::Syntax(key) = p.expressions[keys[0].0].origin else {
            panic!()
        };
        let Origin::Syntax(output) = p.expressions[0].origin else {
            panic!()
        };
        assert!(!std::ptr::eq(key, output));
        (refs, root, join, p.grouped_join_bound(join).unwrap())
    };
    assert_eq!(run(), run());
}

#[test]
fn later_on_sees_earlier_extension_only() {
    check(
        "SELECT a.K,b.K,c.K FROM orders a LEFT JOIN dim b ON a.K=b.K FULL JOIN dim c ON b.K=c.K",
        |p, root| {
            let Op::Project(join) = p.nodes[root.0].op else {
                panic!()
            };
            let Op::Join { on, .. } = p.nodes[join.0].op else {
                panic!()
            };
            let Scalar::Binary(b, _, c, _) = p.expressions[on.0].kind else {
                panic!()
            };
            assert_eq!(p.expressions[b.0].nulls, Nullability::Extended);
            assert_eq!(p.expressions[c.0].nulls, Nullability::MaybeNull);
            assert!(p.nodes[root.0]
                .slots
                .iter()
                .all(|s| p.slots[s.0].nulls == Nullability::Extended));
        },
    );
}

#[test]
#[ignore = "manual warm lowering measurement"]
fn warm_cost() {
    let q = parse_query(ORDERS).unwrap();
    let c = catalog();
    let run = || {
        let (p, r) = Plan::lower(&q, &c).unwrap();
        let Op::Project(join) = p.nodes[r.0].op else {
            panic!()
        };
        std::hint::black_box(p.grouped_join_bound(join).unwrap());
    };
    for _ in 0..100 {
        run();
    }
    let start = std::time::Instant::now();
    for _ in 0..10000 {
        run();
    }
    eprintln!(
        "warm lower + bound, 10000 runs without parse: {:?}/run",
        start.elapsed() / 10000
    );
}

fn items_catalog() -> Catalog {
    let mut c = catalog();
    // `o.items` is an unrelated physical table whose k is INT64, unlike the outer array's.
    for t in ["parents", "o.items", "items", "other.items"] {
        c.tables
            .insert(source(t), vec![("k".into(), Some(Domain::Int64))]);
    }
    c
}

fn lower_items(sql: &str) -> Result<Plan<'static>> {
    let query = Box::leak(Box::new(parse_query(sql).unwrap()));
    Plan::lower(query, &items_catalog()).map(|(p, _)| p)
}

#[test]
fn derived_tables_do_not_bind_enclosing_range_paths_to_physical_tables() {
    for sql in [
        // The reported grandparent case: o.items is the outer array, not the catalog table.
        "SELECT 1 FROM parents o WHERE EXISTS (SELECT 1 FROM (SELECT x.k FROM o.items x) p JOIN (SELECT DISTINCT k FROM dim) d ON p.k=d.k)",
        // An intermediate expression subquery does not hide the enclosing range.
        "SELECT 1 FROM parents o WHERE EXISTS (SELECT 1 FROM dim d WHERE EXISTS (SELECT 1 FROM (SELECT x.k FROM o.items x) p))",
        // Same-level siblings are declined, not guessed, including through nesting.
        "SELECT 1 FROM parents o JOIN (SELECT x.k FROM o.items x) p ON o.k=p.k",
        "SELECT 1 FROM parents o JOIN (SELECT 1 AS one FROM dim d WHERE EXISTS (SELECT 1 FROM (SELECT x.k FROM O.items x) p)) q ON o.k=q.one",
    ] {
        assert_eq!(lower_items(sql).err(), Some(Barrier::Factor), "{sql}");
    }
}

#[test]
fn derived_tables_keep_enclosing_scopes_and_unrelated_tables() {
    let p = lower_items(
        "SELECT 1 FROM parents o WHERE EXISTS (SELECT 1 FROM (SELECT d.K FROM dim d WHERE d.K=o.k) p)",
    )
    .unwrap();
    assert!(p.expressions.iter().any(|e| matches!(
        e.kind,
        Scalar::Ref {
            binding: BindingId(0),
            depth: 1,
            ..
        }
    )));
    for sql in [
        // Ordinary sibling and ordinary physical table, as in the reported query.
        "SELECT 1 FROM parents o WHERE EXISTS (SELECT 1 FROM (SELECT x.k FROM items x) p JOIN (SELECT DISTINCT k FROM dim) d ON p.k=d.K)",
        "SELECT 1 FROM parents o JOIN (SELECT x.k FROM items x) p ON o.k=p.k",
        // A path whose first part is no visible range variable stays a physical table.
        "SELECT 1 FROM parents o WHERE EXISTS (SELECT 1 FROM (SELECT x.k FROM other.items x) p)",
        "SELECT 1 FROM parents o JOIN (SELECT x.k FROM other.items x) p ON o.k=p.k",
    ] {
        let p = lower_items(sql).unwrap_or_else(|b| panic!("{sql}: {b:?}"));
        let physical = source(if sql.contains("other.items") {
            "other.items"
        } else {
            "items"
        });
        let scan = p
            .nodes
            .iter()
            .find(|n| matches!(&n.op, Op::Scan(_, s) if *s == physical))
            .unwrap_or_else(|| panic!("{sql}"));
        assert!(!scan.open);
        assert!(matches!(
            p.slots[scan.slots[0].0].ty,
            Type::Known(Domain::Int64)
        ));
    }
}

/// Coercions of each ON equality, relative to (probe, key), plus whether probe is on the left.
fn oriented(on: &str) -> Vec<(bool, Coercion)> {
    let sql =
        format!("SELECT o.K FROM orders o JOIN (SELECT DISTINCT K, price FROM dim) d ON {on}");
    let query = parse_query(&sql).unwrap();
    let (p, root) = Plan::lower(&query, &catalog()).unwrap();
    let Op::Project(join) = p.nodes[root.0].op else {
        panic!()
    };
    let Op::Join {
        left, right, on, ..
    } = p.nodes[join.0].op
    else {
        panic!()
    };
    let (left, right) = (&p.nodes[left.0], &p.nodes[right.0]);
    let mut out = vec![];
    p.equalities(on, left, right, &mut out).unwrap();
    out.into_iter()
        .map(|(probe, key, _, c)| (left.slots.contains(&probe) && right.slots.contains(&key), c))
        .collect()
}

#[test]
fn coercion_follows_probe_and_key_not_operand_order() {
    use Coercion::*;
    // o.K is INT64 and o.price FLOAT64, as are d.K and d.price.
    for (on, expected) in [
        ("o.K=d.K", Identity),
        ("d.K=o.K", Identity),
        ("o.price=d.K", RightToFloat),
        ("d.K=o.price", RightToFloat),
        ("o.K=d.price", LeftToFloat),
        ("d.price=o.K", LeftToFloat),
    ] {
        assert_eq!(oriented(on), [(true, expected)], "{on}");
    }
    // Widening is not yet an acceptable match, in either orientation.
    for on in ["o.price=d.K", "d.K=o.price", "o.K=d.price", "d.price=o.K"] {
        assert_eq!(
            bound(&format!(
                "SELECT o.K FROM orders o JOIN (SELECT DISTINCT K, price FROM dim) d ON {on}"
            )),
            None
        );
    }
}
