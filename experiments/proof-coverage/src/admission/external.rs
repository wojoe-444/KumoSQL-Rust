//! Success projection of the external backends' verdicts: the end of
//! `prove_equivalent_z3` after Z3 has run, with `read_verdicts`,
//! `Check::marker` and the checks `encode` asks for, and the end of
//! `run_sqlsolver` after SQLSolver has run. Each function is matched token
//! for token with its decision guards as slots; only those guards are
//! translated. The derives of `Check` and `Verdict` (their equality) and the
//! control wrapper's constants are pinned too. Every other change fails
//! closed. The SMT-LIB encoding, the
//! Calcite translation, the solvers and the runners are parameters.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, File, ItemFn, Pat, Stmt};

fn source(path: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(path)?)?)
}

fn variant(path: &syn::Path, owner: &str) -> Option<String> {
    let segments: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    match segments.as_slice() {
        [o, v] if o == owner && path.segments.iter().all(|s| s.arguments.is_empty()) => {
            Some(v.to_lowercase())
        }
        _ => None,
    }
}

/// `Some(Verdict::X)` or `None`, as an expression or a pattern.
fn answer(e: &Expr) -> Result<String> {
    match e {
        Expr::Path(p) if p.attrs.is_empty() && text(p) == "None" => Ok("none".into()),
        Expr::Call(c) if c.attrs.is_empty() && text(&c.func) == "Some" && c.args.len() == 1 => {
            match &c.args[0] {
                Expr::Path(p) if p.attrs.is_empty() && p.qself.is_none() => {
                    let v = variant(&p.path, "Verdict").ok_or("unsupported Rust in z3 answer")?;
                    Ok(format!("(some .{v})"))
                }
                _ => Err("unsupported Rust in z3 answer".into()),
            }
        }
        _ => Err(format!("unsupported Rust in z3 answer {}", text(e)).into()),
    }
}

fn answer_pat(p: &Pat) -> Result<String> {
    match p {
        Pat::Ident(i) if i.attrs.is_empty() && i.ident == "None" && i.subpat.is_none() => {
            Ok("none".into())
        }
        Pat::TupleStruct(t)
            if t.attrs.is_empty() && text(&t.path) == "Some" && t.elems.len() == 1 =>
        {
            match &t.elems[0] {
                Pat::Path(p) if p.attrs.is_empty() && p.qself.is_none() => {
                    let v = variant(&p.path, "Verdict").ok_or("unsupported Rust in z3 arm")?;
                    Ok(format!("some .{v}"))
                }
                _ => Err("unsupported Rust in z3 arm".into()),
            }
        }
        _ => Err(format!("unsupported Rust in z3 arm {}", text(p)).into()),
    }
}

/// A Boolean over `verdict_of(Check::X) == answer` comparisons.
fn z3_guard(e: &Expr) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => z3_guard(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", z3_guard(&u.expr)?))
        }
        Expr::Binary(b) if b.attrs.is_empty() => {
            let op = match b.op {
                syn::BinOp::And(_) => "&&",
                syn::BinOp::Or(_) => "||",
                syn::BinOp::Eq(_) => "==",
                syn::BinOp::Ne(_) => "!=",
                _ => return Err(format!("unsupported Rust in z3 guard {}", text(e)).into()),
            };
            if matches!(op, "&&" | "||") {
                return Ok(format!(
                    "({} {op} {})",
                    z3_guard(&b.left)?,
                    z3_guard(&b.right)?
                ));
            }
            let Expr::Call(c) = &*b.left else {
                return Err(format!("unsupported Rust in z3 guard {}", text(e)).into());
            };
            let check = match (c.attrs.is_empty(), text(&c.func).as_str(), c.args.len()) {
                (true, "verdict_of", 1) => match &c.args[0] {
                    Expr::Path(p) if p.attrs.is_empty() && p.qself.is_none() => {
                        variant(&p.path, "Check").ok_or("unsupported Rust in z3 guard")?
                    }
                    _ => return Err("unsupported Rust in z3 guard".into()),
                },
                _ => return Err(format!("unsupported Rust in z3 guard {}", text(e)).into()),
            };
            Ok(format!(
                "(verdictOf vs .{check} {op} {})",
                answer(&b.right)?
            ))
        }
        _ => Err(format!("unsupported Rust in z3 guard {}", text(e)).into()),
    }
}

/// A Boolean over `answer == "EQ"` comparisons of SQLSolver's three answers.
fn sqlsolver_guard(e: &Expr) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => sqlsolver_guard(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", sqlsolver_guard(&u.expr)?))
        }
        Expr::Binary(b) if b.attrs.is_empty() => {
            let op = match b.op {
                syn::BinOp::And(_) => "&&",
                syn::BinOp::Or(_) => "||",
                syn::BinOp::Eq(_) => "==",
                syn::BinOp::Ne(_) => "!=",
                _ => return Err(format!("unsupported Rust in sqlsolver guard {}", text(e)).into()),
            };
            if matches!(op, "&&" | "||") {
                return Ok(format!(
                    "({} {op} {})",
                    sqlsolver_guard(&b.left)?,
                    sqlsolver_guard(&b.right)?
                ));
            }
            let name = match text(&b.left).as_str() {
                "main" => "main",
                "left_control" => "leftControl",
                "right_control" => "rightControl",
                _ => return Err(format!("unsupported Rust in sqlsolver guard {}", text(e)).into()),
            };
            let word = match &*b.right {
                Expr::Lit(l) if l.attrs.is_empty() => match &l.lit {
                    syn::Lit::Str(s) if s.value().chars().all(|c| c.is_ascii_uppercase()) => {
                        s.value()
                    }
                    _ => return Err("unsupported Rust in sqlsolver guard".into()),
                },
                _ => return Err(format!("unsupported Rust in sqlsolver guard {}", text(e)).into()),
            };
            Ok(format!("({name} {op} \"{word}\")"))
        }
        _ => Err(format!("unsupported Rust in sqlsolver guard {}", text(e)).into()),
    }
}

fn condition(stmt: &Stmt) -> Result<&Expr> {
    match stmt {
        Stmt::Expr(Expr::If(i), None) if i.attrs.is_empty() => Ok(&i.cond),
        _ => Err("unsupported Rust in external exit".into()),
    }
}

#[rustfmt::skip]
fn z3_tail(g1: &Expr, g2: &Expr, g3: &Expr, arm: &Pat) -> syn::Block {
    syn::parse_quote!({
        let verdicts = match read_verdicts(&stdout, &encoded.checks, false) {
            Ok(v) => v,
            Err(why) => {
                result.reason = format!("Z3 failed: {why}");
                return result;
            }
        };
        let verdict_of = |check: Check| {
            verdicts
                .iter()
                .find(|(c, _, _)| *c == check)
                .map(|(_, v, _)| v.clone())
        };
        // the controls: the row constraints are satisfiable and Z3 refutes a plain contradiction
        if #g1 {
            result.reason =
                "Z3 failed its sanity controls (the row constraints must be satisfiable and a plain contradiction must be unsat), so none of its answers is used".to_string();
            return result;
        }
        let unknown_check = verdicts.iter().find(|(_, v, _)| *v == Verdict::Unknown);
        if let Some((check, _, _)) = unknown_check {
            let slow = started.elapsed() >= timeout.saturating_sub(timeout / 10);
            if slow {
                return timed_out(result);
            }
            result.reason = format!(
                "Z3 answered unknown on the {} check: the pair is outside what it decides here",
                check.marker().trim_start_matches("kumo:")
            );
            return result;
        }
        if #g2 {
            result.reason = "arithmetic that BigQuery may or may not evaluate (under AND/OR/CASE/IF/COALESCE/IN/BETWEEN, or in a query with several tables) can overflow; whether that raises an error depends on the evaluation order, which is not modeled".to_string();
            return result;
        }
        if #g3 {
            result.reason = "Z3 found a row on which only one of the queries overflows INT64 (an error in BigQuery), so the pair is not proven".to_string();
            return result;
        }
        match verdict_of(Check::Rows) {
            #arm => {
                result.status = SmtStatus::Proven;
                result.method = Some(Z3_METHOD.to_string());
                result.reason = "Z3 proved the queries equivalent: on every row combination of the FROM tables they keep the same rows and produce the same output (unsat)".to_string();
                result.assumptions = encoded.assumptions;
                result
            }
            _ => {
                result.reason = "Z3 found a row combination on which the queries keep different rows or return different values (sat), so the pair is not proven".to_string();
                // ask once more for the model, if there is time
                let remaining = timeout.saturating_sub(started.elapsed());
                if !remaining.is_zero() {
                    if let Ok(with_model) = encode(&left, &right, schema, true) {
                        if let Ok(Z3Output::Completed(text)) =
                            runner.run(&exe, &with_model.script, remaining)
                        {
                            if let Ok(v) = read_verdicts(&text, &with_model.checks, true) {
                                if let Some((_, Verdict::Sat, model)) =
                                    v.iter().find(|(c, _, _)| *c == Check::Rows)
                                {
                                    if !model.is_empty() {
                                        result.diagnostics.push(model_diagnostic(model));
                                    }
                                }
                            }
                        }
                    }
                }
                result
            }
        }
    })
}

#[rustfmt::skip]
fn z3_run() -> syn::Block {
    syn::parse_quote!({
        let started = Instant::now();
        let timed_out = |mut r: SmtEquivalenceResult| {
            r.timed_out = true;
            r.reason = format!(
                "{}Z3's {} ms time limit was reached before the pair was proven",
                crate::deadline::TIMED_OUT_PREFIX,
                timeout.as_millis()
            );
            r
        };
        let (l, r) = match crate::sqlx::Input::pair(left_sql, right_sql) {
            Ok(pair) => pair,
            Err(reason) => return SmtEquivalenceResult::unknown(reason),
        };
        if l.dynamic {
            return SmtEquivalenceResult::unknown(crate::sqlx::DYNAMIC);
        }
        let chosen = exe.map_or_else(locate_z3, z3_absolute);
        let exe = match chosen {
            Ok(path) => path,
            Err(why) => return SmtEquivalenceResult::unknown(format!("Z3 unavailable: {why}")),
        };
        let schema = schema.filter(|s| !s.is_empty());
        let bound = schema
            .and_then(|s| l.bindings(&s.tables))
            .map(|tables| SqlSolverSchema { tables });
        let schema = bound.as_ref().or(schema);
        let parse = |sql: &str, side: &str| {
            kumosql_sql::parse_query(sql).map_err(|e| format!("the {side} query does not parse: {e}"))
        };
        let (left, right) = match (parse(&l.sql, "left"), parse(&r.sql, "right")) {
            (Ok(l), Ok(r)) => (l, r),
            (Err(e), _) | (_, Err(e)) => return SmtEquivalenceResult::unknown(e),
        };
        let encoded = match encode(&left, &right, schema, false) {
            Ok(e) => e,
            Err(why) => {
                let mut out = SmtEquivalenceResult::unknown(format!("cannot encode for Z3: {why}"));
                out.diagnostics
                    .push("this was decided before Z3 ran; Z3 did not check the pair".to_string());
                return out;
            }
        };

        let prover_schema = schema.map(SqlSolverSchema::to_prover_schema);
        if let Some(result) = crate::smt::external_input_refusal(&left, &right, prover_schema.as_ref())
        {
            return result;
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return timed_out(SmtEquivalenceResult::unknown(""));
        }
        let version = match runner.version(&exe, remaining) {
            Ok(Some(v)) => v,
            Ok(None) => return timed_out(SmtEquivalenceResult::unknown("")),
            Err(why) => return SmtEquivalenceResult::unknown(format!("Z3 unavailable: {why}")),
        };
        let mut result = SmtEquivalenceResult::unknown("");
        result
            .diagnostics
            .push(format!("{version} ({})", exe.display()));
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return timed_out(result);
        }
        let stdout = match runner.run(&exe, &encoded.script, remaining) {
            Ok(Z3Output::Completed(text)) => text,
            Ok(Z3Output::TimedOut) => return timed_out(result),
            Err(why) => {
                result.reason = format!("Z3 failed: {why}");
                return result;
            }
        };
    })
}

#[rustfmt::skip]
fn read_verdicts_template() -> ItemFn {
    syn::parse_quote!(
        fn read_verdicts(
            stdout: &str,
            checks: &[Check],
            with_model: bool,
        ) -> Result<Vec<(Check, Verdict, String)>, String> {
            let lines: Vec<&str> = stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if let Some(error) = lines.iter().find(|l| l.starts_with("(error")) {
                return Err(format!("Z3 reported an error: {error}"));
            }
            if !with_model && lines.len() != 2 * checks.len() {
                return Err("Z3 returned an unexpected number of response lines".to_string());
            }
            let mut out = Vec::new();
            let mut at = 0usize;
            for check in checks {
                let marker = check.marker();
                if lines.get(at) != Some(&marker) {
                    return Err(format!("Z3's output has no {marker} line"));
                }
                let verdict_at = at + 1;
                let word = lines.get(verdict_at).copied().unwrap_or("");
                let verdict = match word {
                    "sat" => Verdict::Sat,
                    "unsat" => Verdict::Unsat,
                    "unknown" | "timeout" => Verdict::Unknown,
                    other => return Err(format!("Z3 answered {other:?} after {marker}")),
                };
                // the model of a sat answer follows up to the next marker
                let next = if with_model {
                    lines[verdict_at + 1..]
                        .iter()
                        .position(|l| l.starts_with("kumo:"))
                        .map_or(lines.len(), |p| verdict_at + 1 + p)
                } else {
                    verdict_at + 1
                };
                out.push((*check, verdict, lines[verdict_at + 1..next].join("\n")));
                at = next;
            }
            Ok(out)
        }
    )
}

#[rustfmt::skip]
fn marker_template() -> ItemFn {
    syn::parse_quote!(
        fn marker(self) -> &'static str {
            match self {
                Check::Domain => "kumo:domain",
                Check::Control => "kumo:control",
                Check::Lazy => "kumo:lazy",
                Check::Errors => "kumo:errors",
                Check::Rows => "kumo:rows",
            }
        }
    )
}

/// The statements of `encode` that choose the checks, write the script and
/// return it with the assumptions.
#[rustfmt::skip]
fn checks_template() -> syn::Block {
    syn::parse_quote!({
        let mut checks = vec![Check::Domain, Check::Control];
        let mut body = String::new();
        body.push_str("(set-option :produce-models true)\n");
        for sort in enc.sorts.values() {
            body.push_str(&format!("(declare-sort {sort} 0)\n"));
        }
        for line in &enc.decls {
            body.push_str(line);
            body.push('\n');
        }
        for constraint in &enc.domain {
            body.push_str(&format!("(assert {constraint})\n"));
        }
        body.push_str("(echo \"kumo:domain\")\n(check-sat)\n");
        body.push_str("(echo \"kumo:control\")\n(push 1)\n(declare-const kc Int)\n(assert (> kc 3))\n(assert (< kc 2))\n(check-sat)\n(pop 1)\n");
        if !lazy.is_empty() {
            checks.push(Check::Lazy);
            body.push_str(&format!(
                "(echo \"kumo:lazy\")\n(push 1)\n(assert {})\n(check-sat)\n(pop 1)\n",
                disjunction(&lazy)
            ));
        }
        if !(l.strict.is_empty() && r.strict.is_empty()) {
            checks.push(Check::Errors);
            body.push_str(&format!(
                "(echo \"kumo:errors\")\n(push 1)\n(assert (not (= {err_l} {err_r})))\n(check-sat)\n(pop 1)\n"
            ));
        }
        checks.push(Check::Rows);
        body.push_str(&format!(
            "(echo \"kumo:rows\")\n(push 1)\n(assert (not {err_l}))\n(assert (not {err_r}))\n(assert (not {agree}))\n(check-sat)\n"
        ));
        if model {
            body.push_str("(get-model)\n");
        }
        body.push_str("(pop 1)\n");

        let mut assumptions = vec![Z3_ASSUMPTION_BAG.to_string()];
        if enc.used_arith {
            assumptions.push(Z3_ASSUMPTION_ERRORS.to_string());
        }
        if enc.used_strings {
            assumptions.push(Z3_ASSUMPTION_STRINGS.to_string());
        }
        if schema.is_none() {
            assumptions.push(Z3_ASSUMPTION_NO_SCHEMA.to_string());
        } else {
            assumptions.push(
                "the schema supplies the complete column lists in table order and their declared types"
                    .to_string(),
            );
        }
        Ok(Encoded {
            script: body,
            checks,
            assumptions,
        })
    })
}

#[rustfmt::skip]
fn sqlsolver_template(g1: &Expr, g2: &Expr) -> syn::Block {
    syn::parse_quote!({
        let located;
        let runtime = match runtime {
            Some(runtime) => runtime,
            None => match locate_runtime(None) {
                Ok(found) => {
                    located = found;
                    &located
                }
                Err(why) => {
                    return SmtEquivalenceResult::unknown(format!("SQLSolver unavailable: {why}"))
                }
            },
        };
        let translated = translate_query(left_sql, schema).and_then(|left| {
            let right = translate_query(right_sql, schema)?;
            let ddl = schema_to_ddl(schema)?;
            Ok((left, right, ddl))
        });
        let (left, right, ddl) = match translated {
            Ok(t) => t,
            Err(e) => {
                return SmtEquivalenceResult::unknown(format!("cannot translate for SQLSolver: {e}"))
            }
        };
        let control = |sql: &str| format!("{LIMITED_WRAPPER_PREFIX}{sql}{LIMITED_WRAPPER_SUFFIX}");
        // SQLSolver answers EQ when both queries fail its semantic checks, so each query is also
        // compared with an always-empty wrapper of itself: a control that is EQ voids the proof.
        let pairs = vec![
            (left.clone(), right.clone()),
            (left.clone(), control(&left)),
            (right.clone(), control(&right)),
        ];
        let verdicts = match runner.run(&pairs, &ddl, runtime, timeout) {
            Ok(v) => v,
            Err(e) => return SmtEquivalenceResult::unknown(format!("SQLSolver failed: {e}")),
        };
        let [main, left_control, right_control] = match <[String; 3]>::try_from(verdicts) {
            Ok(v) => v,
            Err(v) => {
                return SmtEquivalenceResult::unknown(format!(
                    "SQLSolver failed: SQLSolver returned {} results for 3 pairs",
                    v.len()
                ))
            }
        };
        if #g1 {
            return SmtEquivalenceResult::unknown(
                "SQLSolver did not accept one of the queries (check the schema column types)",
            );
        }
        if #g2 {
            let mut result = SmtEquivalenceResult::unknown("SQLSolver proved the queries equivalent");
            result.status = SmtStatus::Proven;
            result.method = Some("sqlsolver".to_string());
            result.assumptions = SQLSOLVER_ASSUMPTIONS
                .iter()
                .map(|s| s.to_string())
                .collect();
            return result;
        }
        SmtEquivalenceResult::unknown(format!("SQLSolver result: {main}"))
    })
}

/// The attributes of the enum `name` other than docs are exactly `derive`.
/// The derived `PartialEq` is the equality `verdict_of`, the unknown check and
/// the guards use, and the projection's `DecidableEq`. A hand-written impl
/// would conflict with the derive, so pinning the derive pins the equality.
fn derives(file: &File, name: &str, derive: syn::Attribute) -> Result<()> {
    let found: Vec<_> = file
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Enum(e) if e.ident == name => Some(e),
            _ => None,
        })
        .collect();
    let [e] = found.as_slice() else {
        return Err(format!("missing or ambiguous enum {name}").into());
    };
    let rest: Vec<_> = e
        .attrs
        .iter()
        .filter(|a| !a.path().is_ident("doc"))
        .collect();
    check(
        rest.len() == 1 && text(rest[0]) == text(&derive),
        &format!("{name} derives"),
    )
}

/// The constant `name` of `file` is exactly `expected`.
fn constant(file: &File, name: &str, expected: syn::ItemConst) -> Result<()> {
    let found: Vec<_> = file
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Const(c) if c.ident == name => Some(c),
            _ => None,
        })
        .collect();
    let [c] = found.as_slice() else {
        return Err(format!("missing or ambiguous {name}").into());
    };
    check(text(c) == text(&expected), name)
}

/// The statements of `encode` from the one that creates `checks` to the end.
fn encode_tail(encode: &syn::Block) -> Result<&[Stmt]> {
    let start = encode
        .stmts
        .iter()
        .position(|s| text(s) == text(&checks_template().stmts[0]))
        .ok_or("unsupported Rust in encode")?;
    Ok(&encode.stmts[start..])
}

pub fn run() -> Result<()> {
    let z3 = source("crates/kumosql-prover/src/z3.rs")?;
    super::domain(&z3, "Check", "Domain,Control,Lazy,Errors,Rows")?;
    super::domain(&z3, "Verdict", "Sat,Unsat,Unknown")?;
    derives(
        &z3,
        "Check",
        syn::parse_quote!(#[derive(Debug, Clone, Copy, PartialEq, Eq)]),
    )?;
    derives(
        &z3,
        "Verdict",
        syn::parse_quote!(#[derive(Debug, Clone, PartialEq, Eq)]),
    )?;

    let marker = marker_template();
    let body = function(&z3, "Check", "marker", &text(&marker.sig))?;
    check(text(body) == text(&marker.block), "Check::marker")?;

    let read = read_verdicts_template();
    let body = function(&z3, "", "read_verdicts", &text(&read.sig))?;
    check(text(body) == text(&read.block), "read_verdicts")?;

    let encode = function(
        &z3,
        "",
        "encode",
        &text(quote!(
            fn encode(left: &Query, right: &Query, schema: Option<&SqlSolverSchema>, model: bool,) -> R<Encoded>
        )),
    )?;
    let tail = encode_tail(&encode)?;
    let expected = checks_template();
    let expected = &expected.stmts;
    check(
        text(quote!(#(#tail)*)) == text(quote!(#(#expected)*)),
        "encode",
    )?;

    let f = function(
        &z3,
        "",
        "prove_equivalent_z3",
        &text(quote!(
            fn prove_equivalent_z3(left_sql: &str, right_sql: &str, schema: Option<&SqlSolverSchema>, timeout: Duration, runner: &dyn Z3Runner, exe: Option<&Path>,) -> SmtEquivalenceResult
        )),
    )?;
    let run = z3_run();
    let n = run.stmts.len();
    check(f.stmts.len() == n + 8, "prove_equivalent_z3")?;
    let (head, rest) = f.stmts.split_at(n);
    let g1 = condition(&rest[2])?;
    let g2 = condition(&rest[5])?;
    let g3 = condition(&rest[6])?;
    let Some(Stmt::Expr(Expr::Match(rows), None)) = rest.last() else {
        return Err("unsupported Rust in z3 exit".into());
    };
    check(
        rows.arms.len() == 2 && rows.arms[0].guard.is_none(),
        "z3 exit",
    )?;
    let arm = &rows.arms[0].pat;
    let tail = z3_tail(g1, g2, g3, arm);
    let (run, tail) = (&run.stmts, &tail.stmts);
    check(
        text(quote!(#(#head)*)) == text(quote!(#(#run)*))
            && text(quote!(#(#rest)*)) == text(quote!(#(#tail)*)),
        "prove_equivalent_z3",
    )?;
    let (control, lazy, errors, rows) = (
        z3_guard(g1)?,
        z3_guard(g2)?,
        z3_guard(g3)?,
        answer_pat(arm)?,
    );

    let sqlsolver = source("crates/kumosql-prover/src/sqlsolver.rs")?;
    // the control closure's text, which the wrapper premise names
    constant(
        &sqlsolver,
        "LIMITED_WRAPPER_PREFIX",
        syn::parse_quote!(
            const LIMITED_WRAPPER_PREFIX: &str = "SELECT * FROM (";
        ),
    )?;
    constant(
        &sqlsolver,
        "LIMITED_WRAPPER_SUFFIX",
        syn::parse_quote!(
            const LIMITED_WRAPPER_SUFFIX: &str = ") AS kumosql_control WHERE 1 = 0";
        ),
    )?;
    let f = function(
        &sqlsolver,
        "",
        "run_sqlsolver",
        &text(quote!(
            fn run_sqlsolver(left_sql: &str, right_sql: &str, schema: &SqlSolverSchema, runtime: Option<&SqlSolverRuntime>, timeout: Duration, runner: &dyn SqlSolverRunner,) -> SmtEquivalenceResult
        )),
    )?;
    let k = f.stmts.len();
    check(k >= 3, "run_sqlsolver")?;
    let (s1, s2) = (condition(&f.stmts[k - 3])?, condition(&f.stmts[k - 2])?);
    let expected = sqlsolver_template(s1, s2);
    check(text(&f) == text(&expected), "run_sqlsolver")?;
    let (refused, proven) = (sqlsolver_guard(s1)?, sqlsolver_guard(s2)?);

    println!(
        r#"/- Generated with --external from crates/kumosql-prover/src/z3.rs and
   crates/kumosql-prover/src/sqlsolver.rs. Do not edit. -/
namespace RustExternal

/-- `Check` of z3.rs, one per `(check-sat)` of the script. -/
inductive Check
  | domain
  | control
  | lazy
  | errors
  | rows
deriving DecidableEq, Repr

/-- `Verdict` of z3.rs. -/
inductive Verdict
  | sat
  | unsat
  | unknown
deriving DecidableEq, Repr

/-- `Check::marker`. -/
def Check.marker : Check → String
  | .domain => "kumo:domain"
  | .control => "kumo:control"
  | .lazy => "kumo:lazy"
  | .errors => "kumo:errors"
  | .rows => "kumo:rows"

/-- The checks `encode` asks for, in script order. `hasLazy` is
    `!lazy.is_empty()` and `hasStrict` is
    `!(l.strict.is_empty() && r.strict.is_empty())`. -/
def checksFor (hasLazy hasStrict : Bool) : List Check :=
  [.domain, .control] ++ (if hasLazy then [.lazy] else []) ++
    (if hasStrict then [.errors] else []) ++ [.rows]

/-- The answer word of `read_verdicts`. -/
def word : String → Option Verdict
  | "sat" => some .sat
  | "unsat" => some .unsat
  | "unknown" => some .unknown
  | "timeout" => some .unknown
  | _ => none

/-- The loop of `read_verdicts` without a model, from line `pos` (`at`). -/
def readFrom (lines : List String) : Nat → List Check → Option (List (Check × Verdict))
  | _, [] => some []
  | pos, c :: cs =>
    if lines[pos]? != some c.marker then none else
    match word ((lines[pos + 1]?).getD "") with
    | none => none
    | some v => ((c, v) :: ·) <$> readFrom lines (pos + 1 + 1) cs

/-- `read_verdicts(&stdout, checks, false)` over `lines`, the trimmed
    non-empty lines of `stdout`. -/
def readVerdicts (lines : List String) (checks : List Check) : Option (List (Check × Verdict)) :=
  if lines.any (·.startsWith "(error") then none else
  if lines.length != 2 * checks.length then none else
  readFrom lines 0 checks

/-- The `verdict_of` closure. -/
def verdictOf (vs : List (Check × Verdict)) (c : Check) : Option Verdict :=
  (vs.find? (·.1 == c)).map (·.2)

/-- The end of `prove_equivalent_z3` once `read_verdicts` gave `vs`:
    the assumptions of a Proven result, none otherwise. -/
def verdict (assumptions : List String) (vs : List (Check × Verdict)) : Option (List String) :=
  if {control} then none else
  if vs.any (·.2 == .unknown) then none else
  if {lazy} then none else
  if {errors} then none else
  match verdictOf vs .rows with
  | {rows} => some assumptions
  | _ => none

/-- `prove_equivalent_z3` after Z3 completed with the output lines `lines`:
    the assumptions of a Proven result (`encoded.assumptions`), none otherwise. -/
def z3 (hasLazy hasStrict : Bool) (assumptions lines : List String) : Option (List String) :=
  match readVerdicts lines (checksFor hasLazy hasStrict) with
  | none => none
  | some vs => verdict assumptions vs

/-- `run_sqlsolver` after the runner returned `verdicts` for the pairs
    `(left, right)`, `(left, control left)` and `(right, control right)`:
    the assumptions of a Proven result (`SQLSOLVER_ASSUMPTIONS`), none otherwise. -/
def sqlsolver (assumptions verdicts : List String) : Option (List String) :=
  match verdicts with
  | [main, leftControl, rightControl] =>
    if {refused} then none else
    if {proven} then some assumptions else none
  | _ => none

end RustExternal"#
    );
    Ok(())
}
