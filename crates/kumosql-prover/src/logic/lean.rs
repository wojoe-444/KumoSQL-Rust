//! Export the formula passed to search on a closed suite of nullable BOOL
//! questions. Only the opt-in test requests a capture. No SQL is emitted.
use super::*;
use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value as Cell};
use kumosql_sql::parse_expr;
use std::cell::RefCell;

mod ordered;

#[derive(Default)]
struct Capture {
    formula: Option<(F, Vec<usize>)>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

fn boolean_ids(s: &Solver<'_>) -> Vec<usize> {
    s.atoms
        .iter()
        .map(|a| {
            let (term, bit) = match a {
                Atom::Null(i) => (*i, 0),
                Atom::BoolTrue(i) => (*i, 1),
                _ => panic!("unexpected non-Boolean atom"),
            };
            let column = match s.terms[term].key.as_str() {
                "p" => 0,
                "q" => 1,
                "r" => 2,
                _ => panic!("unexpected term"),
            };
            2 * column + bit
        })
        .collect()
}

pub(super) fn capture(s: &Solver<'_>, f: &F) {
    ACTIVE.with_borrow_mut(|state| {
        let Some(record) = state else { return };
        assert!(record.formula.is_none(), "expected one solver call");
        let ids = boolean_ids(s);
        record.formula = Some((f.clone(), ids));
    });
}

// Preserve polarity and order. Only re-associate n-ary AND/OR to binary nodes.
fn render(f: &F, ids: &[usize]) -> String {
    match f {
        F::True => "(.const true)".into(),
        F::False => "(.const false)".into(),
        F::Lit(i, sign) => format!("(.lit {} {sign})", ids[*i]),
        F::And(items) | F::Or(items) => {
            let (op, unit) = if matches!(f, F::And(_)) {
                ("both", true)
            } else {
                ("either", false)
            };
            items
                .iter()
                .map(|x| render(x, ids))
                .reduce(|x, y| format!("(.{op} {x} {y})"))
                .unwrap_or_else(|| format!("(.const {unit})"))
        }
    }
}

// Reconstruct a propositional refutation using the solver's partial evaluator
// and branching heuristic. A theory-pruned answer cannot close a leaf here.
fn tree(f: &F, ids: &[usize], assignment: &mut [Option<bool>]) -> String {
    match eval(f, assignment) {
        Some(false) => ".closed".into(),
        Some(true) => panic!("live assignment in claimed proof"),
        None => {
            let i = first_open(f, assignment).expect("open atom");
            assert!(assignment[i].is_none());
            assignment[i] = Some(true);
            let yes = tree(f, ids, assignment);
            assignment[i] = Some(false);
            let no = tree(f, ids, assignment);
            assignment[i] = None;
            format!("(.split {} {yes} {no})", ids[i])
        }
    }
}

fn boolean_table() -> Table {
    let mut rows = Vec::new();
    let domain = [Cell::Bool(false), Cell::Bool(true), Cell::Null];
    for p in &domain {
        for q in &domain {
            for r in &domain {
                rows.push(vec![
                    Cell::Int64(rows.len() as i64),
                    p.clone(),
                    q.clone(),
                    r.clone(),
                ]);
            }
        }
    }
    Table::with_types(
        &[("id", "INT64"), ("p", "BOOL"), ("q", "BOOL"), ("r", "BOOL")],
        rows,
    )
    .unwrap()
}

fn bit(x: &Cell) -> u8 {
    match x {
        Cell::Bool(b) => u8::from(*b),
        Cell::Null => 2,
        _ => panic!("expected boolean result"),
    }
}

type Predicate = (&'static str, &'static str);

const P: Predicate = ("p", ".p");
const Q: Predicate = ("q", ".q");
const NOT_P: Predicate = ("NOT p", "(.neg .p)");
const POS: Predicate = ("p IS TRUE", "(.test .p .isTrue false)");
const NEG: Predicate = ("p IS NOT TRUE", "(.test .p .isTrue true)");
const NULL: Predicate = ("p IS NULL", "(.test .p .unknown false)");
const BOTH: Predicate = ("q AND r", "(.conj .q .r)");

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_boolean_search() {
    let db = Database::with_tables([("t", boolean_table())]);
    // Each independent Lean expression is checked against evaluation of
    // the same SQL that was passed to the decision procedure.
    let cases = [
        ("filter", P, POS, None, true),
        ("full", P, POS, None, false),
        ("filter", NOT_P, NEG, None, false),
        (
            "full",
            NOT_P,
            ("p IS FALSE", "(.test .p .isFalse false)"),
            None,
            false,
        ),
        (
            "filter",
            NOT_P,
            ("p IS FALSE", "(.test .p .isFalse false)"),
            None,
            true,
        ),
        (
            "full",
            NEG,
            (
                "(p IS FALSE) OR (p IS UNKNOWN)",
                "(.disj (.test .p .isFalse false) (.test .p .unknown false))",
            ),
            None,
            true,
        ),
        (
            "filter",
            (
                "NOT p OR p IS NULL",
                "(.disj (.neg .p) (.test .p .unknown false))",
            ),
            NEG,
            None,
            true,
        ),
        (
            "full",
            ("NOT (p AND q)", "(.neg (.conj .p .q))"),
            ("NOT p OR NOT q", "(.disj (.neg .p) (.neg .q))"),
            None,
            true,
        ),
        (
            "full",
            ("NOT (p OR q)", "(.neg (.disj .p .q))"),
            ("NOT p AND NOT q", "(.conj (.neg .p) (.neg .q))"),
            None,
            true,
        ),
        (
            "full",
            ("NOT (p AND q)", "(.neg (.conj .p .q))"),
            ("NOT p AND NOT q", "(.conj (.neg .p) (.neg .q))"),
            None,
            false,
        ),
        (
            "full",
            ("CASE WHEN p THEN q ELSE r END", "(.branch .p .q .r)"),
            ("IF(p,q,r)", "(.branch .p .q .r)"),
            None,
            true,
        ),
        (
            "full",
            ("COALESCE(p,q,r)", "(.coalesce .p (.coalesce .q .r))"),
            ("IFNULL(p,IFNULL(q,r))", "(.coalesce .p (.coalesce .q .r))"),
            None,
            true,
        ),
        (
            "full",
            (
                "CASE WHEN p THEN q WHEN r THEN TRUE END",
                "(.branch .p .q (.branch .r (.lit .isTrue) (.lit .unknown)))",
            ),
            (
                "IF(p,q,IF(r,TRUE,NULL))",
                "(.branch .p .q (.branch .r (.lit .isTrue) (.lit .unknown)))",
            ),
            None,
            true,
        ),
        ("disjoint", P, NOT_P, None, true),
        ("disjoint", NEG, NULL, None, false),
        (
            "never",
            ("p AND NOT p", "(.conj .p (.neg .p))"),
            P,
            None,
            true,
        ),
        ("never", NULL, P, None, false),
        ("implies", BOTH, Q, None, true),
        ("implies", BOTH, P, Some(false), true),
        ("implies", BOTH, P, Some(true), false),
        (
            "implies",
            BOTH,
            ("p IS NOT FALSE", "(.test .p .isFalse true)"),
            Some(true),
            true,
        ),
        ("implies", Q, P, Some(false), false),
        ("implies", ("r", ".r"), P, Some(false), false),
    ];
    for (id, (kind, (a, left), (b, right), scoped, expected)) in cases.into_iter().enumerate() {
        let mut facts = PredicateFacts::default();
        let premise = if let Some(unknown_permitted) = scoped {
            facts.row_axioms.push(RowAxiom {
                label: None,
                scope: Some(parse_expr("q").unwrap()),
                predicate: parse_expr("p").unwrap(),
                unknown_permitted,
                present_when: Some(parse_expr("r").unwrap()),
            });
            format!("(.scoped {unknown_permitted})")
        } else {
            ".free".into()
        };
        let (x, y) = (parse_expr(a).unwrap(), parse_expr(b).unwrap());
        ACTIVE.set(Some(Capture::default()));
        let decision = match kind {
            "filter" => filter_equivalent(&x, &y, &facts),
            "full" => equivalent_3vl(&x, &y, &facts),
            "implies" => implies(&x, &y, &facts),
            "disjoint" => disjoint(&x, &y, &facts),
            "never" => never_true(&x, &facts),
            _ => unreachable!(),
        };
        let (f, ids) = ACTIVE.take().unwrap().formula.unwrap();
        assert!(!matches!(decision, Decision::Unknown(_)), "unknown {id}");
        assert_eq!(decision.holds(), expected, "unexpected decision {id}");
        let query = format!("SELECT ({a}), ({b}) FROM t ORDER BY id");
        let sqlx = query.replace("FROM t", r#"FROM ${ref("t")}"#);
        let execute = |sql: &str| {
            let result = evaluate(sql, &db, &EvalOptions::default())
                .unwrap_or_else(|_| panic!("evaluation {id}"));
            assert!(result.deterministic);
            result
                .rows
                .iter()
                .map(|row| match row.as_slice() {
                    [x, y] => 3 * bit(x) + bit(y),
                    _ => panic!("unexpected width"),
                })
                .collect::<Vec<_>>()
        };
        let actual = execute(&query);
        assert_eq!(execute(&sqlx), actual);
        let formula = render(&f, &ids);
        let claim = format!("(Claim.mk .{kind} {left} {right} {premise})");
        let term = if decision.holds() {
            let cert = tree(&f, &ids, &mut vec![None; ids.len()]);
            format!("certified {claim} {formula} {actual:?} {cert} (by decide) (by decide)")
        } else {
            format!("separated {claim} {formula} {actual:?} (by decide) (by decide)")
        };
        println!("PRED {id} {term}");
    }
}

#[test]
#[ignore = "run by experiments/check_lean.py"]
fn replay_choices() {
    let db = Database::with_tables([("t", boolean_table())]);
    for (name, sql) in [
        ("branch", "IF(p, q, r)"),
        ("single", "CASE WHEN p THEN q ELSE r END"),
        ("omitted", "CASE WHEN p THEN q END"),
        (
            "several",
            "CASE WHEN p THEN r WHEN q THEN p WHEN r THEN TRUE ELSE q END",
        ),
        ("first", "COALESCE(p, q, r)"),
        ("fallback", "IFNULL(p, q)"),
        ("nested", "COALESCE(CASE WHEN p THEN q END, IF(r, p, q))"),
    ] {
        let expr = parse_expr(sql).unwrap();
        let facts = PredicateFacts::default();
        let mut solver = Solver::new(&facts);
        let (t, f) = solver.pred(&expr);
        assert!(solver.problem.is_none() && solver.axioms.is_empty());
        let ids = boolean_ids(&solver);
        let run = |table: &str| {
            let query = format!("SELECT {sql} FROM {table} ORDER BY id");
            let result = evaluate(&query, &db, &EvalOptions::default()).unwrap();
            assert!(result.deterministic);
            result
                .rows
                .into_iter()
                .map(|row| {
                    assert_eq!(row.len(), 1);
                    bit(&row[0])
                })
                .collect::<Vec<_>>()
        };
        let actual = run("t");
        assert_eq!(actual, run(r#"${ref("t")}"#));
        println!(
            "BOOLCASE example : Checked .{name} {} {} {actual:?} := checked (by decide +kernel)",
            render(&t, &ids),
            render(&f, &ids)
        );
    }
}
