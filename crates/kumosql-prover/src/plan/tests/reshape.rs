use super::*;
use ReshapeLiteral::{Int, Null, String as Text};

fn layouts() -> Catalog {
    use Domain::*;
    let mut c = catalog();
    for (name, columns) in [
        (
            "facts",
            vec![
                ("id", Int64),
                ("kind", String(Some("".into()))),
                ("qty", Int64),
                ("batch", Float64),
            ],
        ),
        (
            "wide",
            vec![
                ("id", Int64),
                ("a", Int64),
                ("b", Bool),
                ("c", Int64),
                ("d", Bool),
            ],
        ),
    ] {
        c.tables.insert(
            source(name),
            columns
                .into_iter()
                .map(|(n, d)| (n.into(), Some(d)))
                .collect(),
        );
    }
    c
}

fn inspect(sql: &str, f: impl FnOnce(&Plan, &Node, &Node)) {
    let query = parse_query(sql).unwrap();
    let (plan, root) = Plan::lower(&query, &layouts()).unwrap();
    let root = &plan.nodes[root.0];
    let Op::Project(input) = root.op else {
        panic!()
    };
    f(&plan, root, &plan.nodes[input.0])
}

fn names<'p>(p: &'p Plan, node: &Node) -> Vec<&'p str> {
    node.slots
        .iter()
        .map(|s| p.slots[s.0].name.as_deref().unwrap())
        .collect()
}

#[test]
fn pivot_retains_hidden_keys_and_each_bucket_call_pair() {
    inspect(
        "SELECT x.n_again FROM facts x
        PIVOT(SUM(DISTINCT x.qty) AS total, COUNT(*) AS n, COUNT(qty) AS present
              FOR x.kind IN ('A', NULL AS missing, 'A' AS again)) x",
        |p, root, node| {
            let Op::Pivot {
                input,
                binding,
                keys,
                selector,
                buckets,
                aggregates,
            } = &node.op
            else {
                panic!()
            };
            let scan = &p.nodes[input.0];
            let Op::Scan(src, _) = scan.op else { panic!() };
            assert_ne!(src, *binding);
            assert_eq!(keys, &[scan.slots[0], scan.slots[3]]);
            assert!(node.arbitrary_representative);
            assert!(matches!(p.slots[node.slots[1].0].origin, Lineage::Copy(id) if id == keys[1]));
            assert_eq!(p.direct(*selector), Some(scan.slots[1]));
            assert_eq!(buckets, &[Text("A".into()), Null, Text("A".into())]);
            assert!(
                matches!(aggregates[0].function, PivotFunction::Sum(e) if p.direct(e) == Some(scan.slots[2]))
            );
            assert!(aggregates[0].distinct && aggregates[0].hazards.may_error);
            assert!(matches!(aggregates[1].function, PivotFunction::CountStar));
            assert!(
                matches!(aggregates[2].function, PivotFunction::Count(e) if p.direct(e) == Some(scan.slots[2]))
            );
            assert_eq!(
                names(p, node),
                [
                    "id",
                    "batch",
                    "total_A",
                    "n_A",
                    "present_A",
                    "total_missing",
                    "n_missing",
                    "present_missing",
                    "total_again",
                    "n_again",
                    "present_again"
                ]
            );
            for (i, s) in node.slots[2..].iter().enumerate() {
                let slot = &p.slots[s.0];
                assert!(matches!(slot.ty, Type::Known(Domain::Int64)));
                assert!(
                    matches!(slot.origin, Lineage::PivotCell { binding: b, bucket, aggregate } if b == *binding && bucket == i/3 && aggregate == i%3)
                );
                assert_eq!(
                    slot.nulls,
                    if i % 3 == 0 {
                        Nullability::MaybeNull
                    } else {
                        Nullability::NonNull
                    }
                );
            }
            assert_eq!(p.projected(root.slots[0]), Some(node.slots[9]));
        },
    );
}

#[test]
fn lateral_unnest_reads_pivot_outputs_after_grouping() {
    inspect(
        "SELECT elem FROM wide w PIVOT(
            MIN(w.a) AS lo, MAX(w.a) AS hi, COUNTIF(d) AS n FOR b IN (TRUE AS yes)
         ) p, UNNEST([p.lo_yes, p.hi_yes, p.n_yes]) elem",
        |p, _, node| {
            let Op::Unnest { input, array, .. } = node.op else {
                panic!()
            };
            let pivot = &p.nodes[input.0];
            let Op::Pivot {
                keys,
                buckets,
                aggregates,
                ..
            } = &pivot.op
            else {
                panic!()
            };
            assert_eq!(buckets, &[ReshapeLiteral::Bool(true)]);
            assert_eq!(keys.len(), 2);
            assert!(!pivot.arbitrary_representative);
            assert_eq!(names(p, pivot), ["id", "c", "lo_yes", "hi_yes", "n_yes"]);
            assert!(matches!(aggregates[2].function, PivotFunction::CountIf(_)));
            let Scalar::Array(values) = &p.expressions[array.0].kind else {
                panic!()
            };
            let reads: Vec<_> = values.iter().map(|&e| p.direct(e).unwrap()).collect();
            assert_eq!(reads, pivot.slots[2..]);
        },
    );
}

#[test]
fn global_pivot_has_no_keys_even_over_an_empty_unnamed_input() {
    inspect(
        "SELECT * FROM (SELECT id FROM facts WHERE FALSE)
        PIVOT(COUNT(*) FOR id IN (1, -2, 1 AS again))",
        |p, root, node| {
            let Op::Pivot {
                keys,
                buckets,
                binding,
                ..
            } = &node.op
            else {
                panic!()
            };
            assert!(keys.is_empty() && !node.arbitrary_representative);
            assert!(p.bindings[binding.0].alias.is_none());
            assert_eq!(buckets, &[Int(1), Int(-2), Int(1)]);
            assert_eq!(names(p, root), ["_1", "minus_2", "again"]);
        },
    );
}

#[test]
fn unpivot_preserves_repeated_reads_tuple_order_and_label_spelling() {
    inspect(
        "WITH src AS (SELECT * FROM wide)
        SELECT u.* FROM src UNPIVOT ((v, flag) FOR tag IN ((A,b), (c,d) AS 'A_b', (A,b))) u",
        |p, root, node| {
            let Op::Unpivot {
                input,
                binding,
                entries,
                include_nulls,
            } = &node.op
            else {
                panic!()
            };
            assert!(!include_nulls);
            let read = &p.nodes[input.0];
            assert!(matches!(read.op, Op::Read { .. }));
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[0].values, read.slots[1..3]);
            assert_eq!(entries[1].values, read.slots[3..5]);
            assert_eq!(entries[2].values, entries[0].values);
            assert!(entries.iter().all(|e| e.label == Text("A_b".into())));
            assert_eq!(names(p, root), ["id", "v", "flag", "tag"]);
            let slot = |i: usize| &p.slots[node.slots[i].0];
            assert!(matches!(slot(0).origin, Lineage::Copy(id) if id == read.slots[0]));
            assert!(matches!(slot(1).ty, Type::Known(Domain::Int64)));
            assert!(matches!(slot(2).ty, Type::Known(Domain::Bool)));
            for i in [1, 2] {
                assert!(
                    matches!(slot(i).origin, Lineage::UnpivotValue(b, j) if b == *binding && j == i-1)
                );
                assert_eq!(slot(i).nulls, Nullability::MaybeNull);
            }
            assert!(matches!(slot(3).origin, Lineage::UnpivotLabel(b) if b == *binding));
            assert!(matches!(slot(3).ty, Type::Known(Domain::String(None))));
            assert_eq!(slot(3).nulls, Nullability::NonNull);
        },
    );
}

#[test]
fn single_value_exclusion_differs_from_include_and_join_extension() {
    for policy in ["", "EXCLUDE NULLS", "INCLUDE NULLS"] {
        inspect(
            &format!("SELECT v, tag FROM wide UNPIVOT {policy} (v FOR tag IN (a AS 7, c AS 7))"),
            |p, root, node| {
                let Op::Unpivot {
                    entries,
                    include_nulls,
                    ..
                } = &node.op
                else {
                    panic!()
                };
                assert_eq!(*include_nulls, policy == "INCLUDE NULLS");
                assert_eq!(entries.len(), 2);
                assert!(entries.iter().all(|e| e.label == Int(7)));
                assert_eq!(
                    p.slots[root.slots[0].0].nulls,
                    if *include_nulls {
                        Nullability::MaybeNull
                    } else {
                        Nullability::NonNull
                    }
                );
                assert!(matches!(
                    p.slots[root.slots[1].0].ty,
                    Type::Known(Domain::Int64)
                ));
            },
        );
    }
    inspect(
        "SELECT u.tag FROM facts f LEFT JOIN wide f UNPIVOT(v FOR tag IN (a, c)) u ON f.id=u.v",
        |p, root, node| {
            let Op::Join { right, on, .. } = node.op else {
                panic!()
            };
            let Scalar::Binary(_, _, rhs, _) = p.expressions[on.0].kind else {
                panic!()
            };
            assert_eq!(p.direct(rhs), Some(p.nodes[right.0].slots[3]));
            assert_eq!(p.expressions[rhs.0].nulls, Nullability::NonNull);
            assert_eq!(p.slots[root.slots[0].0].nulls, Nullability::Extended);
            let Op::Project(join) = root.op else { panic!() };
            assert!(p.grouped_join_bound(join).is_none());
        },
    );
}

#[test]
fn reshape_refuses_uncertain_domains_layouts_and_scope_leaks() {
    for sql in [
        "SELECT * FROM absent PIVOT(COUNT(*) FOR k IN (1))",
        "SELECT * FROM orders UNPIVOT(v FOR tag IN (K, region))",
        "SELECT * FROM (SELECT label FROM orders) PIVOT(COUNT(*) FOR label IN ('a'))",
        "SELECT * FROM (SELECT a, a AS A FROM wide) UNPIVOT(v FOR tag IN (a))",
        "SELECT * FROM facts PIVOT(SUM(qty) FOR kind IN ('a', 1))",
        "SELECT * FROM facts PIVOT(SUM(qty) FOR kind IN ('a', 'A'))",
        "SELECT * FROM facts PIVOT(SUM(qty) FOR kind IN ('ID'))",
        "SELECT * FROM facts PIVOT(SUM(qty) FOR kind IN (@bucket))",
        "SELECT * FROM facts PIVOT(SUM(qty + id) FOR kind IN ('a'))",
        "SELECT * FROM facts PIVOT(SUM(qty), COUNT(*) FOR kind IN ('a'))",
        "SELECT * FROM facts PIVOT(COUNT(*) FOR batch IN (1))",
        "SELECT * FROM facts PIVOT(MAX(qty) OVER() FOR kind IN ('a'))",
        "SELECT * FROM wide UNPIVOT(v FOR tag IN (a, b))",
        "SELECT * FROM wide UNPIVOT((v,w) FOR tag IN ((a,b), (d,c)))",
        "SELECT * FROM wide UNPIVOT((v,w) FOR tag IN ((a,b), (c)))",
        "SELECT * FROM wide UNPIVOT(v FOR tag IN (a AS 1, c))",
        "SELECT * FROM wide UNPIVOT(v FOR tag IN (a AS TRUE))",
        "SELECT * FROM wide UNPIVOT(v FOR id IN (a,c))",
        "SELECT * FROM wide UNPIVOT(v FOR tag IN (missing))",
        "SELECT s.id FROM facts s PIVOT(SUM(qty) FOR kind IN ('a')) p",
        "SELECT wide.id FROM wide UNPIVOT(v FOR tag IN (a,c))",
        "SELECT u.a FROM wide UNPIVOT(v FOR tag IN (a,c)) u",
        "SELECT * FROM wide w JOIN facts PIVOT(SUM(w.a) FOR kind IN ('a')) p ON w.id=p.id",
        "SELECT * FROM wide w JOIN facts PIVOT(SUM(qty) FOR kind IN ('a')) W ON w.id=1",
        "SELECT 1 FROM wide w WHERE EXISTS (SELECT * FROM facts PIVOT(SUM(w.a) FOR kind IN ('a')))",
    ] {
        let query = parse_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(Plan::lower(&query, &layouts()).is_err(), "{sql}");
    }
}
