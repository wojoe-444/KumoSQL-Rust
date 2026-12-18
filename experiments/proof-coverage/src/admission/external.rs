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

/// A Boolean over what `side`, `add_source` and the head of `encode` read of
/// a query: its shape, a join, a base table's clauses and the table lists.
fn from_guard(e: &Expr) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => from_guard(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", from_guard(&u.expr)?))
        }
        Expr::Binary(b)
            if b.attrs.is_empty() && matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) =>
        {
            Ok(format!(
                "({} {} {})",
                from_guard(&b.left)?,
                text(b.op),
                from_guard(&b.right)?
            ))
        }
        Expr::Macro(m) if m.attrs.is_empty() && m.mac.path.is_ident("matches") => {
            let (value, pattern) = m.mac.parse_body_with(|s: syn::parse::ParseStream| {
                let value: Expr = s.parse()?;
                s.parse::<syn::Token![,]>()?;
                Ok((value, Pat::parse_multi(s)?))
            })?;
            check(text(value) == "join . kind", "z3 join guard")?;
            let cases: Vec<&Pat> = match &pattern {
                Pat::Or(o) if o.attrs.is_empty() && o.leading_vert.is_none() => {
                    o.cases.iter().collect()
                }
                p => vec![p],
            };
            let mut kinds = Vec::new();
            for case in cases {
                let Pat::Path(p) = case else {
                    return Err("unsupported Rust in z3 join guard".into());
                };
                check(p.attrs.is_empty() && p.qself.is_none(), "z3 join guard")?;
                kinds.push(format!(
                    ".{}",
                    variant(&p.path, "JoinKind").ok_or("unsupported Rust in z3 join guard")?
                ));
            }
            Ok(format!(
                "(match j.kind with | {} => true | _ => false)",
                kinds.join(" | ")
            ))
        }
        _ => Ok(match text(e).as_str() {
            "query . with . is_some ()" => "s.withSome",
            "query . order_by . is_empty ()" => "s.orderByEmpty",
            "query . limit . is_some ()" => "s.limitSome",
            "query . is_pipe ()" => "s.pipe",
            "select . distinct" => "s.distinct",
            "select . select_as . is_some ()" => "s.selectAsSome",
            "select . group_by . is_some ()" => "s.groupBySome",
            "select . having . is_some ()" => "s.havingSome",
            "select . qualify . is_some ()" => "s.qualifySome",
            "select . window . is_empty ()" => "s.windowEmpty",
            "select . from . is_empty ()" => "from_.isEmpty",
            "join . natural" => "j.natural",
            "system_time . is_some ()" => "systemTime",
            "sample . is_some ()" => "sample",
            "l . tables != r . tables" => "(lt != rt)",
            "l . tables == r . tables" => "(lt == rt)",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported Rust in z3 FROM guard {}", text(e)).into()),
        }
        .into()),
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
fn add_source_template(g: &Expr) -> syn::Block {
    syn::parse_quote!({
        let TableFactor::Table {
            name,
            alias,
            system_time,
            sample,
        } = factor
        else {
            return Err(
                "only base tables are encoded in FROM (no subquery, UNNEST, function or PIVOT)"
                    .into(),
            );
        };
        if #g {
            return Err("FOR SYSTEM_TIME and TABLESAMPLE are not encoded".into());
        }
        let identity = name.table_name();
        let key = identity.dotted();
        let columns = match self.schema {
            None => None,
            Some(schema) => {
                let found = schema
                    .tables
                    .iter()
                    .find(|(table, _)| TableName::parse(table) == identity);
                let Some((_, columns)) = found else {
                    return Err(format!("table {key} is not in the schema"));
                };
                let mut typed: Vec<(String, Ty)> = Vec::new();
                for (column, type_name) in columns {
                    let lower = column.to_lowercase();
                    if typed.iter().any(|(n, _)| *n == lower) {
                        return Err(format!("column {column} is listed twice in table {key}"));
                    }
                    let ty = column_type(type_name.as_deref(), &key, &lower);
                    typed.push((lower, ty));
                }
                Some(typed)
            }
        };
        let alias = match alias {
            Some(a) => a.value.to_lowercase(),
            None => name.base_name().to_lowercase(),
        };
        if self.sources.iter().any(|s| s.alias == alias) {
            return Err(format!(
                "the table name or alias {alias} is used twice in FROM"
            ));
        }
        self.sources.push(Source {
            alias,
            table: key,
            columns,
        });
        Ok(())
    })
}

/// `side`, with the shape guards (`g`) and the join guard (`join`) as slots.
/// After the FROM loop it encodes the conditions and the select list
/// (VP-09.O1); that part is matched but not translated. It returns the
/// tables of `self.sources`, which only `add_source` extends.
#[rustfmt::skip]
fn side_template(g: &[&Expr; 8], join: &Expr) -> syn::Block {
    let [g1, g2, g3, g4, g5, g6, g7, g8] = g;
    let result = side_result();
    syn::parse_quote!({
        self.sources.clear();
        self.strict.clear();
        self.lazy.clear();
        self.lazy_depth = 0;
        self.base_lazy = 0;
        if #g1 {
            return Err("WITH is not encoded".into());
        }
        if #g2 {
            return Err("ORDER BY and LIMIT are not encoded".into());
        }
        if #g3 {
            return Err("pipe syntax is not encoded".into());
        }
        let SetExpr::Select(select) = &query.body else {
            return Err(
                "only a single SELECT is encoded (no set operation or parenthesized query)".into(),
            );
        };
        if #g4 {
            return Err(
                "DISTINCT is not encoded (set semantics need containment, not a row check)".into(),
            );
        }
        if #g5 {
            return Err("SELECT AS STRUCT/VALUE is not encoded".into());
        }
        if #g6 {
            return Err("GROUP BY and HAVING are not encoded".into());
        }
        if #g7 {
            return Err("QUALIFY and windows are not encoded".into());
        }
        if #g8 {
            return Err("a query with no FROM clause is not encoded".into());
        }
        let total: usize = select.from.iter().map(|t| 1 + t.joins.len()).sum();
        // with several tables the engine chooses where a filter runs, so no arithmetic may overflow
        self.base_lazy = usize::from(total > 1);

        let mut conditions: Vec<Val> = Vec::new();
        for twj in &select.from {
            self.add_source(&twj.relation)?;
            for join in &twj.joins {
                if #join {
                    return Err(
                        "only INNER and CROSS joins are encoded (outer and NATURAL joins are not)"
                            .into(),
                    );
                }
                self.add_source(&join.relation)?;
                match &join.constraint {
                    JoinConstraint::On(on) => {
                        let v = self.bool_operand(on, "JOIN ... ON")?;
                        conditions.push(v);
                    }
                    JoinConstraint::None => {}
                    JoinConstraint::Using(_) => return Err("JOIN ... USING is not encoded".into()),
                }
            }
        }
        if let Some(w) = &select.where_clause {
            let v = self.bool_operand(w, "WHERE")?;
            conditions.push(v);
        }
        let keep_terms: Vec<String> = conditions.iter().map(Self::is_true).collect();
        let keep = match keep_terms.len() {
            0 => "true".to_string(),
            1 => keep_terms[0].clone(),
            _ => format!("(and {})", keep_terms.join(" ")),
        };
        let keep = self.define("Bool", keep);
        let filter_errors = self.strict.len();

        let mut outs = Vec::new();
        let mut names = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, .. } => {
                    names.push(item.output_name().unwrap_or_default().to_lowercase());
                    let v = self.expr(expr)?;
                    if v.ty == Ty::Null {
                        return Err("a bare NULL select item has no type".into());
                    }
                    outs.push(v);
                }
                SelectItem::Wildcard(options) => {
                    if !options.except.is_empty() || !options.replace.is_empty() {
                        return Err("SELECT * EXCEPT/REPLACE is not encoded".into());
                    }
                    let mut expanded = Vec::new();
                    for (index, source) in self.sources.iter().enumerate() {
                        let Some(columns) = &source.columns else {
                            return Err(
                                "SELECT * needs a schema listing the table's columns".into()
                            );
                        };
                        for (column, _) in columns {
                            expanded.push((index, source.alias.clone(), column.clone()));
                        }
                    }
                    for (_, alias, column) in expanded {
                        names.push(column.clone());
                        outs.push(self.column(Some(&alias), &column)?);
                    }
                }
                SelectItem::QualifiedWildcard { .. } => {
                    return Err("table.* is not encoded".into());
                }
            }
        }
        if outs.is_empty() {
            return Err("the query selects no column".into());
        }
        let projection_errors = self.strict.split_off(filter_errors);
        if !projection_errors.is_empty() {
            let on_kept_rows = format!("(and {keep} {})", disjunction(&projection_errors));
            let flag = self.define("Bool", on_kept_rows);
            self.strict.push(flag);
        }
        #result
    })
}

/// The end of `side`: the source tables of the side it returns.
#[rustfmt::skip]
fn side_result() -> Expr {
    syn::parse_quote!(
        Ok(Side {
            keep,
            outs,
            names,
            tables: self.sources.iter().map(|s| s.table.clone()).collect(),
            strict: std::mem::take(&mut self.strict),
            lazy: std::mem::take(&mut self.lazy),
        })
    )
}

/// The head of `encode`: both sides from one encoder, then the table check.
#[rustfmt::skip]
fn encode_head(g: &Expr) -> syn::Block {
    syn::parse_quote!({
        let mut enc = Encoder::new(schema);
        let l = enc.side(left)?;
        let r = enc.side(right)?;
        if #g {
            return Err(format!(
                "the queries read different tables or in a different order ({} vs {}): only a pairing of the FROM tables by position is encoded",
                l.tables.join(", "),
                r.tables.join(", ")
            ));
        }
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

/// `self.sources` changes only where the matched `side` clears it and the
/// matched `add_source` pushes to it, and only `side` calls `add_source`:
/// elsewhere z3.rs may read it (`iter`, `len`, indexing) but not change it.
fn sources_fixed(z3: &File) -> Result<()> {
    let all = text(z3);
    let mut pushes = 0;
    let mut clears = 0;
    for (i, _) in all.match_indices(". sources ") {
        let next = &all[i + ". sources ".len()..];
        if next.starts_with(". push (") {
            pushes += 1;
        } else if next.starts_with(". clear ()") {
            clears += 1;
        } else {
            check(
                next.starts_with(". iter () ")
                    || next.starts_with(". len () ")
                    || next.starts_with("["),
                "z3 sources",
            )?;
        }
    }
    check(
        pushes == 1
            && clears == 1
            && all.matches("sources").count() == all.matches(". sources ").count() + 2
            && all.matches("add_source").count() == 3,
        "z3 sources",
    )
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

    let ast = source("crates/kumosql-sql/src/ast.rs")?;
    super::domain(&ast, "JoinKind", "Inner,Left,Right,Full,Cross")?;
    sources_fixed(&z3)?;
    let encoder = "Encoder < 'a >";
    let add = function(
        &z3,
        encoder,
        "add_source",
        &text(quote!(fn add_source(&mut self, factor: &TableFactor) -> R<()>)),
    )?;
    let clauses = condition(add.stmts.get(1).ok_or("unsupported Rust in add_source")?)?;
    check(
        text(&add) == text(add_source_template(clauses)),
        "add_source",
    )?;
    let side = function(
        &z3,
        encoder,
        "side",
        &text(quote!(fn side(&mut self, query: &Query) -> R<Side>)),
    )?;
    let at = |i: usize| -> Result<&Expr> {
        condition(side.stmts.get(i).ok_or("unsupported Rust in side")?)
    };
    let shape = [
        at(5)?,
        at(6)?,
        at(7)?,
        at(9)?,
        at(10)?,
        at(11)?,
        at(12)?,
        at(13)?,
    ];
    let join = match side.stmts.get(17) {
        Some(Stmt::Expr(Expr::ForLoop(outer), None)) => match outer.body.stmts.get(1) {
            Some(Stmt::Expr(Expr::ForLoop(inner), None)) => {
                condition(inner.body.stmts.first().ok_or("unsupported Rust in side")?)?
            }
            _ => return Err("unsupported Rust in side".into()),
        },
        _ => return Err("unsupported Rust in side".into()),
    };
    check(text(&side) == text(side_template(&shape, join)), "side")?;
    let head = encode.stmts.get(..4).ok_or("unsupported Rust in encode")?;
    let tables = condition(&head[3])?;
    let expected = encode_head(tables);
    let expected = &expected.stmts;
    check(
        text(quote!(#(#head)*)) == text(quote!(#(#expected)*)),
        "encode",
    )?;
    let [sw, so, sp, sd, sa, sg, sq, sf] = shape.map(from_guard);
    let (sw, so, sp, sd, sa, sg, sq, sf) = (sw?, so?, sp?, sd?, sa?, sg?, sq?, sf?);
    let (clauses, join, tables) = (from_guard(clauses)?, from_guard(join)?, from_guard(tables)?);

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

/-! The FROM clauses `encode` accepts (`side`, `add_source`). -/

/-- What `side` reads of a query besides its FROM clause: `query.with`,
    `query.order_by`, `query.limit`, `query.is_pipe()`, whether `query.body`
    is one SELECT, and that SELECT's `distinct`, `select_as`, `group_by`,
    `having`, `qualify` and `window`. -/
structure Shape where
  withSome : Bool
  orderByEmpty : Bool
  limitSome : Bool
  pipe : Bool
  single : Bool
  distinct : Bool
  selectAsSome : Bool
  groupBySome : Bool
  havingSome : Bool
  qualifySome : Bool
  windowEmpty : Bool

/-- `JoinKind`. -/
inductive Kind where
  | inner | left | right | full | cross
  deriving DecidableEq

/-- A `TableFactor`: a base table with its key (`name.table_name().dotted()`)
    and whether it has `FOR SYSTEM_TIME AS OF` and `TABLESAMPLE`, or any other
    item. -/
inductive Factor where
  | table (key : String) (systemTime sample : Bool)
  | other

/-- A `JoinConstraint`; the ON condition itself is encoded (VP-09.O1). -/
inductive Constraint where
  | on | using | none
  deriving DecidableEq

/-- A `Join`: its kind, `natural`, relation and constraint. -/
structure Join where
  kind : Kind
  natural : Bool
  relation : Factor
  constraint : Constraint

/-- A `TableWithJoins` of the FROM clause. -/
structure Twj where
  relation : Factor
  joins : List Join

set_option linter.unusedVariables false in
/-- `add_source`: the key it pushes to `self.sources`, or none when it
    refuses. It also refuses a table missing from the schema and an alias used
    twice, which only removes successes and is not modeled. -/
def source : Factor → Option String
  | .table key systemTime sample => if {clauses} then none else some key
  | .other => none

/-- One join of the FROM loop of `side`: the key `add_source` pushes for its
    relation, or none when the loop refuses. -/
def joined (j : Join) : Option String :=
  if {join} then none else
  match source j.relation with
  | none => none
  | some key =>
    match j.constraint with
    | .using => none
    | _ => some key

/-- The FROM loop of `side`: the tables of the side, in `self.sources` order. -/
def fromTables : List Twj → Option (List String)
  | [] => some []
  | t :: ts =>
    match source t.relation, t.joins.mapM joined, fromTables ts with
    | some key, some keys, some rest => some (key :: keys ++ rest)
    | _, _, _ => none

/-- `side`: the `tables` of the side it returns, or none when it refuses.
    Encoding the conditions and the select list may also refuse, which only
    removes successes and is not modeled. -/
def side (s : Shape) (from_ : List Twj) : Option (List String) :=
  if {sw} then none else
  if {so} then none else
  if {sp} then none else
  if !s.single then none else
  if {sd} then none else
  if {sa} then none else
  if {sg} then none else
  if {sq} then none else
  if {sf} then none else
  fromTables from_

/-- The table check of `encode` on the two sides' tables: true when it lets
    the pair through. -/
def sameTables (lt rt : List String) : Bool :=
  if {tables} then false else true

end RustExternal"#
    );
    Ok(())
}
