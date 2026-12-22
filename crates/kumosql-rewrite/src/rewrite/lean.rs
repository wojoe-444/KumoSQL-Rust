//! Offline observations from the verification entry points. All names and
//! queries in the generated examples are local equality-class IDs.
use super::*;
use kumosql_sql::{scripts, sqlx};

fn intern<T: PartialEq>(pool: &mut Vec<T>, item: T) -> usize {
    if let Some(i) = pool.iter().position(|value| value == &item) {
        return i;
    }
    pool.push(item);
    pool.len() - 1
}

fn structure(text: &str, words: &mut Vec<String>, fold: bool) -> String {
    let ranges: Vec<_> = scripts::leaf_statements(text)
        .into_iter()
        .filter(|s| scripts::is_rewriteable(&s.header))
        .map(|s| (s.start, s.end))
        .collect();
    let tokens: Vec<_> = scripts::lex(text)
        .into_iter()
        .map(|t| {
            let spelling = if fold && t.kind == scripts::TokKind::Word {
                t.up()
            } else {
                t.text
            };
            (t.start, intern(words, spelling))
        })
        .collect();
    format!("(ScriptSkeleton.skeleton {ranges:?} {tokens:?})")
}

fn structures() {
    let scripts = [
        "",
        "SELECT 1",
        "SELECT 2; SELECT 3",
        "DECLARE n INT64; SELECT n",
        "IF x THEN SELECT 1; END IF;",
        "IF X THEN SELECT 1; END IF;",
        "IF x THEN SELECT 2; END IF;",
        "IF x THEN SELECT 1; ELSE SELECT 2; END IF;",
        "BEGIN CALL p(); SELECT 1; END;",
        "BEGIN CALL P(); SELECT 1; END;",
        "BEGIN SET a = '<statement>'; SELECT a; END;",
        "BEGIN /* λ */ SET a = '<statement>'; SELECT 2; END;",
    ];
    for left in scripts {
        let mut words = Vec::new();
        let folded = structure(left, &mut words, true);
        let actual: Vec<_> = scripts::script_skeleton(left)
            .into_iter()
            .map(|t| {
                if t == "<statement>" {
                    "none".into()
                } else {
                    format!("some {}", intern(&mut words, t))
                }
            })
            .collect();
        println!(
            "FOLD example : {folded} = [{}] := by decide +kernel",
            actual.join(", ")
        );
        let a = structure(left, &mut words, false);
        for right in scripts {
            let b = structure(right, &mut words, false);
            let same = scripts::same_script_structure(left, right);
            println!("STRUCT example : ({a} == {b}) = {same} := by decide +kernel");
        }
    }
}

fn accepted_sql(a: &str, b: &str) -> bool {
    verify_sql(
        a,
        b,
        None,
        &ProveOptions::default(),
        &AdmissionPolicy::default(),
        Authorized::default(),
        &mut ProofNotes::default(),
    )
    .is_ok()
}

fn sql_pair(left: &str, right: &str) {
    let l = script_statements(left);
    let r = script_statements(right);
    let routines = match (&l, &r) {
        (Ok((xs, _)), Ok((ys, _))) => {
            kumosql_prover::equivalence::script_routine_calls_match(xs, ys)
        }
        _ => false,
    };
    let mut shells = Vec::new();
    let mut queries = Vec::new();
    let mut orders = Vec::new();
    let mut words = Vec::new();
    let mut parsed = |text: &str, result: Result<(Vec<Statement>, bool), String>| {
        let Ok((body, script)) = result else {
            return "none".to_owned();
        };
        let mut out = Vec::new();
        for stmt in body {
            let (shell, query) = statement_shell(&stmt);
            let sid = intern(&mut shells, shell);
            let q = if let Some(q) = query {
                let order = intern(&mut orders, q.order_by.clone());
                let known = unknown_type(&q).is_none();
                let id = intern(&mut queries, q);
                format!("some ⟨{id},{order},{known}⟩")
            } else {
                "none".to_string()
            };
            out.push(format!("⟨{sid},{q}⟩"));
        }
        let outside = structure(text, &mut words, false);
        format!("(some ⟨[{}],{script},{outside}⟩)", out.join(", "))
    };
    let a = parsed(left, l);
    let b = parsed(right, r);
    let mut proofs = Vec::new();
    for (i, x) in queries.iter().enumerate() {
        for (j, y) in queries.iter().enumerate() {
            if i == j {
                continue;
            }
            let left = kumosql_sql::query_to_sql(x);
            let right = kumosql_sql::query_to_sql(y);
            let opts = ProveOptions::default();
            let proof = prove_equivalent(&left, &right, &opts);
            if proof
                .admission(&left, &right, &opts, &AdmissionPolicy::default())
                .permitted
            {
                proofs.push((i, j));
            }
        }
    }
    println!("SQLCHECK example : RewriteGate.sql {} {routines} (facts {proofs:?}) {a} {b} = {} := by decide +kernel",
        layout_only_change(left,right), accepted_sql(left,right));
}

fn sqlx_pair(left: &str, right: &str) {
    let mut kinds = Vec::new();
    let mut texts = Vec::new();
    let mut masks = Vec::new();
    let mut sections = |text: &str| {
        let Ok(parts) = sqlx::split_sqlx_sections(text) else {
            return "none".to_owned();
        };
        let mut out = Vec::new();
        for part in parts {
            let block = part.is_block();
            let kind = if block {
                format!("some {}", intern(&mut kinds, part.kind))
            } else {
                "none".into()
            };
            let blank = part.text.trim().is_empty();
            let masked = if block {
                None
            } else {
                sqlx::mask_sqlx_by_content(&part.text)
                    .ok()
                    .filter(|_| sqlx::dynamic_sentinels(&part.text).is_ok_and(|d| d.is_empty()))
            };
            let mask = masked.map_or("none".into(), |m| {
                format!("some {}", intern(&mut masks, (m, part.text.clone())))
            });
            let id = intern(&mut texts, part.text);
            out.push(format!("⟨{kind},{id},{blank},{mask}⟩"));
        }
        format!("(some [{}])", out.join(", "))
    };
    let a = sections(left);
    let b = sections(right);
    let mut proofs = Vec::new();
    for (i, (x, source_x)) in masks.iter().enumerate() {
        for (j, (y, source_y)) in masks.iter().enumerate() {
            let source =
                (source_x != x || source_y != y).then_some((source_x.as_str(), source_y.as_str()));
            if verify_sql(
                x,
                y,
                source,
                &ProveOptions::default(),
                &AdmissionPolicy::default(),
                Authorized::default(),
                &mut ProofNotes::default(),
            )
            .is_ok()
            {
                proofs.push((i, j));
            }
        }
    }
    let ok = verify_sqlx(
        left,
        right,
        &ProveOptions::default(),
        &AdmissionPolicy::default(),
        Authorized::default(),
        &mut ProofNotes::default(),
    )
    .is_ok();
    println!(
        "XCHECK example : RewriteGate.sqlx (facts {proofs:?}) {a} {b} = {ok} := by decide +kernel"
    );
}

fn gates() {
    for (x, y) in [
        ("SELECT 1", "select 1"),
        ("SELECT 1", "SELECT 1 WHERE TRUE"),
        ("SELECT 1", "SELECT 2"),
        ("SELECT 1", "SELECT 1; SELECT 2"),
        (
            "SELECT x FROM t ORDER BY x",
            "SELECT x FROM t ORDER BY x DESC",
        ),
        ("CREATE TABLE a AS SELECT 1", "CREATE TABLE b AS SELECT 1"),
        (
            "CREATE VIEW a AS SELECT 1",
            "CREATE VIEW a AS SELECT 1 WHERE TRUE",
        ),
        ("INSERT INTO a SELECT 1", "INSERT INTO a SELECT 2"),
        ("SELECT CAST(x AS UUID) FROM t", "SELECT x FROM t"),
        ("SELECT (", "SELECT 1"),
        (
            "BEGIN CALL p(); SELECT 1; END;",
            "BEGIN CALL P(); SELECT 1; END;",
        ),
        (
            "IF x THEN SELECT 1; END IF;",
            "IF x THEN SELECT 1 WHERE TRUE; END IF;",
        ),
        ("IF x THEN SELECT 1; END IF;", "IF y THEN SELECT 1; END IF;"),
        (
            "CREATE TEMP FUNCTION f(x INT64) AS (x); SELECT f(1)",
            "CREATE TEMP FUNCTION f(x INT64) AS (x); SELECT F(1)",
        ),
    ] {
        sql_pair(x, y);
        sql_pair(y, x);
    }
    let cfg = "config { type: 'table' }\n";
    for (x, y) in [
        ("SELECT 1", "SELECT  1"),
        ("SELECT 1", "SELECT 2"),
        ("SELECT * FROM ${ref('x')}", "SELECT * FROM ${ref('y')}"),
        ("SELECT * FROM ${ref('x')}", "SELECT  * FROM ${ref('x')}"),
        ("SELECT ${x}", "SELECT  ${x}"),
        ("SELECT ${x}", "SELECT ${x}"),
        ("SELECT ${x", "SELECT 1"),
        (
            "js { const x = 1; }\nSELECT 1",
            "js { const x = 2; }\nSELECT 1",
        ),
        (
            "pre_operations { SELECT 1 }\nSELECT 1",
            "post_operations { SELECT 1 }\nSELECT 1",
        ),
        ("input \"x\" { SELECT 1 }", "input \"y\" { SELECT 1 }"),
        ("BEGIN CALL p(); END;", "BEGIN CALL P(); END;"),
        ("  ", "\n  "),
    ] {
        let a = format!("{cfg}{x}");
        let b = format!("{cfg}{y}");
        sqlx_pair(&a, &b);
        sqlx_pair(&b, &a);
    }
}

fn status(s: VerificationStatus) -> &'static str {
    match s {
        VerificationStatus::Failed => ".failed",
        VerificationStatus::Proven => ".proven",
        VerificationStatus::Unchanged => ".unchanged",
        VerificationStatus::PlannerChecked => ".plannerChecked",
        VerificationStatus::Unproven => ".unproven",
    }
}

fn labels() {
    let outcomes = [
        (None, ".absent"),
        (Some("passed"), ".passed"),
        (Some("failed"), ".failed"),
        (Some("not_run"), ".notRun"),
        (Some("inconclusive"), ".other"),
    ];
    let source = "SELECT 1";
    for after in [source, "SELECT  1", "SELECT 1 WHERE TRUE", "SELECT 2"] {
        let same = source == after;
        let proof = accepted_sql(source, after);
        for success in [false, true] {
            for rule in [None, Some("format_sql")] {
                let independent = rule.is_none() || layout_only_change(source, after);
                for (planner, p) in outcomes {
                    let record = planner.map(|o| VerificationCheck::planner(o, "test"));
                    let v = verify_inner(
                        source,
                        after,
                        record,
                        success,
                        &[],
                        rule,
                        &ProveOptions::default(),
                        &AdmissionPolicy::default(),
                        Authorized::default(),
                    );
                    println!("STATUS example : result {same} {success} {independent} {proof} {p} = ({},{}) := by decide +kernel",
                        status(v.status),v.trusted());
                }
            }
        }
    }
    for s in VerificationStatus::ALL {
        for (outcome, p) in outcomes {
            if let Some(o) = outcome {
                let v = Verification::new(s, "test");
                let record = VerificationCheck::planner(o, "test");
                let after = replace_end_to_end_planner_check(&v, record);
                println!(
                    "ATTACH example : attach {} {p} = {} := by decide +kernel",
                    status(s),
                    status(after.status)
                );
            }
        }
    }
}

const INPUTS: [&str; 3] = ["SELECT 1", "SELECT  1", "SELECT 2"];

fn make_step(x: usize, y: usize, variant: usize) -> RewriteResult {
    let before = INPUTS[x];
    let after = INPUTS[y];
    let plan = match variant {
        2 => Some(VerificationCheck::planner("failed", "test")),
        3 => Some(VerificationCheck::planner("passed", "test")),
        _ => None,
    };
    let success = variant != 1;
    let rule = if variant == 4 { "format_sql" } else { "other" };
    let mut v = verify_inner(
        before,
        after,
        plan,
        success,
        &[],
        Some(rule),
        &ProveOptions::default(),
        &AdmissionPolicy::default(),
        Authorized::default(),
    );
    if variant == 5 {
        v.checks
            .push(VerificationCheck::new(INDEPENDENT_CHECK, "failed", "test"));
    }
    RewriteResult {
        rule: rule.into(),
        input_sql: before.into(),
        sql: after.into(),
        changes: usize::from(x != y),
        diagnostics: Vec::new(),
        verification: v,
        rule_success: success,
    }
}

fn pipeline(steps: Vec<RewriteResult>) {
    let mut terms = Vec::new();
    let id = |s: &str| INPUTS.iter().position(|&x| x == s).unwrap();
    for step in &steps {
        let failed = |kind| {
            step.verification
                .checks
                .iter()
                .any(|c| c.kind == kind && c.outcome == "failed")
        };
        terms.push(format!(
            "⟨{},{},{},{},{},{},{}⟩",
            id(&step.input_sql),
            id(&step.sql),
            step.rule_success,
            status(step.verification.status),
            step.rule == "format_sql",
            failed(INDEPENDENT_CHECK),
            failed("planner")
        ));
    }
    let actual = combine_steps(INPUTS[0], steps);
    let direct = verify_rewrite(INPUTS[0], &actual.sql, None).trusted();
    println!(
        "CHAIN example : pipeline [{}] {direct} = ({},{},{}) := by decide +kernel",
        terms.join(", "),
        id(&actual.sql),
        status(actual.verification.status),
        actual.success()
    );
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_verification() {
    structures();
    gates();
    labels();
    pipeline(Vec::new());
    for [a, b, c, d] in [
        [0, 0, 0, 0],
        [0, 1, 1, 1],
        [0, 2, 2, 0],
        [0, 2, 2, 1],
        [0, 1, 1, 2],
        [2, 2, 2, 2],
        [0, 0, 2, 2],
        [0, 1, 2, 0],
    ] {
        for i in 0..6 {
            for j in 0..6 {
                pipeline(vec![make_step(a, b, i), make_step(c, d, j)]);
            }
        }
    }
}
