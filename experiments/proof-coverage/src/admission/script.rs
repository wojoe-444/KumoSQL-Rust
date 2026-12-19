//! Success projection of `prove_statements`, `statement_pair` and
//! `script_routine_calls_match`. Each function is matched token for token
//! with its guards as slots. Only the guards are translated. Every other
//! change fails closed. Statement dispatch, the parser, `columns_agree`,
//! `header_nondeterminism`, `statement_nondeterminism`, `written` and
//! `restrict` are parameters.
use super::{check, function, text, Result};
use std::fs;
use syn::{visit::Visit, Expr, File, ItemConst, LitStr};

fn source(path: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(path)?)?)
}

/// The `if` conditions of a function, in source order.
#[derive(Default)]
struct Guards<'a>(Vec<&'a Expr>);

impl<'a> Visit<'a> for Guards<'a> {
    fn visit_expr_if(&mut self, node: &'a syn::ExprIf) {
        self.0.push(&node.cond);
        syn::visit::visit_expr_if(self, node);
    }
}

fn guards<'a>(file: &'a File, name: &str) -> Result<Vec<&'a Expr>> {
    let item = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(f) if f.sig.ident == name => Some(f),
            _ => None,
        })
        .ok_or_else(|| format!("missing {name}"))?;
    let mut out = Guards::default();
    out.visit_block(&item.block);
    Ok(out.0)
}

/// Pin a function: its body must equal `expected` with the slots filled
/// from the source itself.
/// The pinned `header()` of `equivalence.rs`. rustfmt would wrap an arm of it in a block,
/// which changes its tokens.
#[rustfmt::skip]
fn header_template() -> syn::ItemFn {
    syn::parse_quote!(
        fn header(statement: &Statement) -> Option<(Statement, Query)> {
            let placeholder = || {
                Box::new(Query::from_select(Select::new(vec![SelectItem::expr(
                    Expr::Literal(Literal::int(1)),
                    None,
                )])))
            };
            let mut s = statement.clone();
            let q = match &mut s {
                Statement::CreateTable(c) => {
                    let q = c.query.take()?;
                    c.query = Some(placeholder());
                    *q
                }
                Statement::CreateView(c) => std::mem::replace(&mut c.query, placeholder())
                    .as_ref()
                    .clone(),
                Statement::Insert(i) => match &mut i.source {
                    InsertSource::Query(q) => std::mem::replace(q, placeholder()).as_ref().clone(),
                    InsertSource::Values(_) => return None,
                },
                _ => return None,
            };
            Some((s, q))
        }
    )
}

fn pin(file: &File, owner: &str, expected: syn::ItemFn) -> Result<()> {
    let name = expected.sig.ident.to_string();
    let body = function(file, owner, &name, &text(&expected.sig))?;
    check(text(body) == text(expected.block), &name)
}

fn guard(e: &Expr) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => guard(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", guard(&u.expr)?))
        }
        Expr::Binary(b)
            if b.attrs.is_empty() && matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) =>
        {
            Ok(format!(
                "({} {} {})",
                guard(&b.left)?,
                text(b.op),
                guard(&b.right)?
            ))
        }
        _ => Ok(match text(e).as_str() {
            "created . is_empty ()" => "cs.isEmpty",
            "created . contains (& f . upper_name ())" => "cs.contains (fold n)",
            "left . len () == right . len ()" => "(l.length == r.length)",
            "left . len () != right . len ()" => "(l.length != r.length)",
            "left . iter () . zip (right) . all (| (a , b) | calls (a) == calls (b))" => {
                "((l.zip r).all fun p => localCalls cs p.1 == localCalls cs p.2)"
            }
            "left . iter () . zip (right) . all (| (a , b) | calls (a) != calls (b))" => {
                "((l.zip r).all fun p => localCalls cs p.1 != localCalls cs p.2)"
            }
            "lh != rh" => "lh ≠ rh",
            "lh == rh" => "lh = rh",
            "view" => "view",
            "opts . schema . is_some ()" => "fs.isSome",
            "opts . schema . is_none ()" => "fs.isNone",
            "l == r" => "l = r",
            "l != r" => "l ≠ r",
            "blocking . is_empty ()" => "blocking.isEmpty",
            "blockers . is_empty ()" => "blockers.isEmpty",
            "dynamic" => "dynamic",
            "ls . len () != rs . len ()" => "ls.length != rs.length",
            "ls . len () == rs . len ()" => "ls.length == rs.length",
            "ls . is_empty ()" => "ls.isEmpty",
            "script_routine_calls_match (& ls , & rs)" => "routines ls rs",
            "ls . len () == 1" => "ls.length == 1",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported Rust in script guard {}", text(e)).into()),
        }
        .into()),
    }
}

/// The single printable literal of a `const` item.
fn constant(file: &File, name: &str) -> Result<String> {
    let item = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Const(c) if c.ident == name => Some(c),
            _ => None,
        })
        .ok_or_else(|| format!("missing {name}"))?;
    let ItemConst { ty, expr, .. } = item;
    check(text(ty) == "& str", name)?;
    let Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(s),
        ..
    }) = &**expr
    else {
        return Err(format!("unsupported Rust in {name}").into());
    };
    let value = LitStr::value(s);
    check(
        value.bytes().all(|c| matches!(c, b' '..=b'~')) && !value.contains('"'),
        name,
    )?;
    Ok(value)
}

pub fn run() -> Result<()> {
    let equivalence = source("crates/kumosql-prover/src/equivalence.rs")?;
    let ast = source("crates/kumosql-sql/src/ast.rs")?;
    let premise = constant(&equivalence, "MASKED_PREMISE")?;

    // A call's folded name is its dotted name in ASCII upper case.
    pin(
        &ast,
        "Function",
        syn::parse_quote!(
            fn upper_name(&self) -> String {
                self.name.dotted().to_ascii_uppercase()
            }
        ),
    )?;
    // Dotted names keep their spelling: a quoted part holding dots is split, nothing is folded.
    pin(
        &ast,
        "ObjectName",
        syn::parse_quote!(
            fn dotted(&self) -> String {
                self.parts().join(".")
            }
        ),
    )?;
    pin(
        &ast,
        "ObjectName",
        syn::parse_quote!(
            fn parts(&self) -> Vec<String> {
                let mut parts = Vec::new();
                for ident in &self.0 {
                    if ident.quoted && ident.value.contains('.') {
                        parts.extend(
                            ident
                                .value
                                .split('.')
                                .filter(|p| !p.is_empty())
                                .map(str::to_string),
                        );
                    } else {
                        parts.push(ident.value.clone());
                    }
                }
                parts
            }
        ),
    )?;
    pin(
        &equivalence,
        "EquivalenceResult",
        syn::parse_quote!(
            fn proven(&self) -> bool {
                self.status == EquivalenceStatus::Proven
            }
        ),
    )?;

    // `header()`: the statement with its query replaced by `SELECT 1` (the dispatch primitive).
    pin(&equivalence, "", header_template())?;
    let routine = guards(&equivalence, "script_routine_calls_match")?;
    let [empty, _, contains] = routine.as_slice() else {
        return Err("unsupported Rust in script_routine_calls_match control flow".into());
    };
    let tail = {
        let f = equivalence
            .items
            .iter()
            .find_map(|item| match item {
                syn::Item::Fn(f) if f.sig.ident == "script_routine_calls_match" => Some(f),
                _ => None,
            })
            .ok_or("missing script_routine_calls_match")?;
        match f.block.stmts.last() {
            Some(syn::Stmt::Expr(e, None)) => e.clone(),
            _ => return Err("unsupported Rust in script_routine_calls_match".into()),
        }
    };
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn script_routine_calls_match(left: &[Statement], right: &[Statement]) -> bool {
                let created: HashSet<_> = left
                    .iter()
                    .chain(right)
                    .filter_map(|s| match s {
                        Statement::CreateFunction(f) => Some(f.name.dotted().to_ascii_uppercase()),
                        _ => None,
                    })
                    .collect();
                if #empty {
                    return true;
                }
                let calls = |s: &Statement| {
                    let mut names = Vec::new();
                    s.walk_exprs(|e| {
                        if let Expr::Function(f) = e {
                            if #contains {
                                names.push(f.name.dotted());
                            }
                        }
                    });
                    names
                };
                #tail
            }
        ),
    )?;
    let syn::Expr::Binary(conj) = &tail else {
        return Err("unsupported Rust in script_routine_calls_match tail".into());
    };
    check(
        matches!(conj.op, syn::BinOp::And(_)),
        "script_routine_calls_match tail",
    )?;

    let pair = guards(&equivalence, "statement_pair")?;
    let [different, view_facts, not_proven, view_note, columns, consumed, view_note2, identical, blocking, dynamic] =
        pair.as_slice()
    else {
        return Err("unsupported Rust in statement_pair control flow".into());
    };
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn statement_pair(
                l: &Statement,
                r: &Statement,
                opts: &ProveOptions,
                dynamic: bool,
            ) -> EquivalenceResult {
                match (l, r) {
                    (Statement::Query(a), Statement::Query(b)) => prove_parsed(a, b, opts, dynamic, &[]),
                    _ => match (header(l), header(r)) {
                        (Some((lh, lq)), Some((rh, rq))) => {
                            if #different {
                                return EquivalenceResult::unknown(
                                    "the statements write different objects, or the same object with different options",
                                );
                            }
                            let view = matches!(lh, Statement::CreateView(_));
                            let fact_free;
                            let inner_opts = if #view_facts {
                                fact_free = ProveOptions {
                                    schema: None,
                                    ..opts.clone()
                                };
                                &fact_free
                            } else {
                                opts
                            };
                            let mut inner = prove_parsed(&lq, &rq, inner_opts, dynamic, &[]);
                            if #not_proven {
                                if #view_note {
                                    inner.diagnostics.push(VIEW_FACTS_NOTE.to_string());
                                }
                                return inner;
                            }
                            let names = !matches!(lh, Statement::Insert(_));
                            if #columns {
                                let mut out = EquivalenceResult::unknown(format!(
                                    "the queries return the same rows, but the written columns are not shown to agree: {why}"
                                ));
                                out.diagnostics = inner.diagnostics;
                                return out;
                            }
                            let (blockers, premises) = crate::statement_premises::header_nondeterminism(
                                &lh,
                                &lq,
                                &rq,
                                inner_opts.schema.as_ref(),
                                opts.same_tie_breaking,
                            );
                            if #consumed {
                                let mut out = EquivalenceResult::unknown(
                                    "the queries return the same rows, but the statements' effect was not shown to be deterministic",
                                );
                                out.diagnostics = inner.diagnostics;
                                out.diagnostics.extend(blockers);
                                return out;
                            }
                            inner.assumptions.extend(premises);
                            inner.assumptions = crate::util::dedup(inner.assumptions);
                            inner.reason = format!(
                                "both statements write the same object with the same options and columns; {}",
                                inner.reason
                            );
                            if #view_note2 {
                                inner.diagnostics.push(VIEW_FACTS_NOTE.to_string());
                            }
                            inner
                        }
                        _ => {
                            if #identical {
                                let (blocking, assumptions) =
                                    crate::statement_premises::statement_nondeterminism(
                                        l,
                                        opts.schema.as_ref(),
                                        opts.same_tie_breaking,
                                    );
                                if #blocking {
                                    let mut out = EquivalenceResult::unknown(
                                        "the statements are identical, but their effect was not shown to be deterministic",
                                    );
                                    out.diagnostics = blocking;
                                    return out;
                                }
                                let mut out = EquivalenceResult::unknown("the statements are identical");
                                out.status = EquivalenceStatus::Proven;
                                out.proof_method = Some("identical".into());
                                out.assumptions = assumptions;
                                if #dynamic {
                                    out.assumptions.push(MASKED_PREMISE.into());
                                    out.diagnostics.push("masked SQLX expression".into());
                                }
                                out
                            } else {
                                EquivalenceResult::unknown(
                                    "the statements differ and are not queries the prover reads",
                                )
                            }
                        }
                    },
                }
            }
        ),
    )?;
    // Diagnostic guards only add notes, but stay pinned to the view test.
    for (g, expected) in [
        (not_proven, "! inner . proven ()"),
        (view_note, "view && opts . schema . is_some ()"),
        (view_note2, "view && opts . schema . is_some ()"),
        (
            columns,
            "let Err (why) = crate :: statement_premises :: columns_agree (& lq , & rq , inner_opts . schema . as_ref () , names ,)",
        ),
    ] {
        check(text(g) == expected, "statement_pair guard")?;
    }

    let script = guards(&equivalence, "prove_statements_inner")?;
    let [lengths, none, routines, one, _, not_pair, restricted] = script.as_slice() else {
        return Err("unsupported Rust in prove_statements control flow".into());
    };
    check(
        text(not_pair) == "! r . proven ()",
        "prove_statements guard",
    )?;
    check(
        text(restricted) == "pair_opts . is_some ()",
        "prove_statements guard",
    )?;
    // The public entry point only attaches a typed reason to an unknown result (`settle`, pinned in
    // identity.rs, never changes a status), so the verdict of `prove_statements_inner` is public.
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn prove_statements(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
                let result = prove_statements_inner(left, right, opts);
                settle(result, left, right, opts.extended_syntax)
            }
        ),
    )?;
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn prove_statements_inner(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
                let (left, right) = match Input::pair(left, right) {
                    Ok(pair) => pair,
                    Err(reason) => return EquivalenceResult::unsupported(reason),
                };
                let bound = bound_options(&left, opts);
                let opts = bound.as_ref().unwrap_or(opts);
                let dynamic = left.dynamic;
                let parse = statement_parser(opts.extended_syntax);
                let ls = match parse(&left.sql) {
                    Ok(s) => s,
                    Err(e) => {
                        return EquivalenceResult::unsupported(format!("the left SQL does not parse: {e}"))
                    }
                };
                let rs = match parse(&right.sql) {
                    Ok(s) => s,
                    Err(e) => {
                        return EquivalenceResult::unsupported(format!("the right SQL does not parse: {e}"))
                    }
                };
                if #lengths {
                    return EquivalenceResult::unknown(format!(
                        "the scripts hold {} and {} statements",
                        ls.len(),
                        rs.len()
                    ));
                }
                if #none {
                    return EquivalenceResult::unknown("no statements");
                }
                if #routines {
                    return EquivalenceResult::unknown("a call to a case-sensitive script function changed");
                }
                if #one {
                    let mut out = match (&ls[0], &rs[0]) {
                        (Statement::Query(a), Statement::Query(b)) => {
                            prove_parsed(a, b, opts, dynamic, &left.output_keys())
                        }
                        (a, b) => statement_pair(a, b, opts, dynamic),
                    };
                    if !dynamic
                        && !left.interpolated()
                        && matches!((&ls[0], &rs[0]), (Statement::Query(_), Statement::Query(_)))
                    {
                        out.verifier_sql = build_bag_verifier_sql(&left.sql, &right.sql);
                    }
                    left.restore_equivalence(&mut out);
                    return out;
                }
                let mut assumptions = Vec::new();
                let mut diagnostics = Vec::new();
                let mut writes = crate::statement_premises::Writes::default();
                for (i, (a, b)) in ls.iter().zip(&rs).enumerate() {
                    let restricted = opts
                        .schema
                        .as_ref()
                        .map(|schema| {
                            crate::statement_premises::restrict(schema, &left.aliased_writes(&writes))
                        })
                        .filter(|restricted| Some(restricted) != opts.schema.as_ref());
                    let pair_opts = restricted.map(|schema| ProveOptions {
                        schema: Some(schema),
                        ..opts.clone()
                    });
                    let mut r = statement_pair(a, b, pair_opts.as_ref().unwrap_or(opts), dynamic);
                    if #not_pair {
                        let inner = r
                            .unknown_reason
                            .clone()
                            .unwrap_or_else(|| reason_of(&r, None, "query"));
                        if #restricted {
                            r.diagnostics.push(format!(
                                "declared facts of relations that earlier statements write ({}) were not used",
                                writes.names().join(", ")
                            ));
                        }
                        let mut out = EquivalenceResult::unknown(format!(
                            "statement {} was not proven equivalent: {}",
                            i + 1,
                            r.reason
                        ));
                        diagnostics.extend(r.diagnostics);
                        out.diagnostics = crate::util::dedup(diagnostics);
                        out.counterexample = r.counterexample;
                        out.conditions = r.conditions;
                        out.unsupported = r.unsupported;
                        out.timed_out = r.timed_out;
                        out.unknown_reason = Some(inner.within(&format!("statement {}", i + 1)));
                        assumptions.extend(r.conditional_assumptions);
                        out.conditional_assumptions = crate::util::dedup(assumptions);
                        left.restore_equivalence(&mut out);
                        return out;
                    }
                    assumptions.extend(r.assumptions);
                    diagnostics.extend(r.diagnostics);
                    writes.extend(crate::statement_premises::written(a));
                    writes.extend(crate::statement_premises::written(b));
                }
                let mut out = EquivalenceResult::unknown(format!(
                    "all {} statements are pairwise equivalent",
                    ls.len()
                ));
                out.status = EquivalenceStatus::Proven;
                out.proof_method = Some("statement by statement".into());
                out.assumptions = crate::util::dedup(assumptions);
                out.diagnostics = crate::util::dedup(diagnostics);
                left.restore_equivalence(&mut out);
                out
            }
        ),
    )?;

    println!(
        r#"import ScriptRoutines
import RustVerdict

/- Generated with --script from crates/kumosql-prover/src/equivalence.rs. Do not edit. -/
namespace RustScript
open ScriptRoutines

/-- `MASKED_PREMISE`. -/
def premise := {premise:?}

/-- `script_routine_calls_match`. A statement is read as the folded name of
    the function it creates and the dotted names of its calls in walk order. -/
def created (l r : List St) : List Name :=
  (l ++ r).filterMap fun s => s.creates.map fold

def localCalls (cs : List Name) (s : St) : List Name :=
  s.calls.filter fun n => {contains}

def routinesMatch (l r : List St) : Bool :=
  let cs := created l r
  if {empty} then true else
    {tail}

/-- The parser's dispatch of one statement: its query, or its header and
    query, and the header's kind. -/
structure Shape (S H Q : Type) where
  query : S → Option Q
  header : S → Option (H × Q)
  view : H → Bool
  insert : H → Bool

/-- `statement_pair`, successful verdicts only. `fs` is the schema, `parsed`
    the assumptions of a Proven `prove_parsed`, `cols` a passing
    `columns_agree`, `order` the blockers and assumptions of
    `header_nondeterminism` and `gate` those of `statement_nondeterminism`. -/
def statementPair {{S H Q F : Type}} [DecidableEq S] [DecidableEq H] (p : Shape S H Q)
    (parsed : Option F → Bool → Q → Q → Option (List String))
    (cols : Option F → Bool → Q → Q → Bool)
    (order : Option F → H → Q → Q → List String × List String)
    (gate : Option F → S → List String × List String)
    (fs : Option F) (dynamic : Bool) (l r : S) : Option (List String) :=
  match p.query l, p.query r with
  | some a, some b => parsed fs dynamic a b
  | _, _ =>
    match p.header l, p.header r with
    | some (lh, lq), some (rh, rq) =>
      if {different} then none else
      let view := p.view lh
      let inner := if {view_facts} then none else fs
      match parsed inner dynamic lq rq with
      | none => none
      | some xs =>
        if cols inner (!p.insert lh) lq rq then
          let (blockers, premises) := order inner lh lq rq
          if {consumed} then none else some (PredicateVerdict.dedup (xs ++ premises))
        else none
    | _, _ =>
      if {identical} then
        let (blocking, assumptions) := gate fs l
        if {blocking} then none else
          some (if {dynamic} then assumptions ++ [premise] else assumptions)
      else none

/-- The loop of `prove_statements`: pair `i` is proven with the facts the
    writes `w` of the earlier statements leave. -/
def pairs {{S W : Type}} (pair : W → S → S → Option (List String)) (written : S → W)
    (union : W → W → W) : W → List S → List S → List String → Option (List String)
  | w, a :: as, b :: bs, acc =>
    match pair w a b with
    | some xs => pairs pair written union (union (union w (written a)) (written b)) as bs (acc ++ xs)
    | none => none
  | _, _, _, acc => some acc

/-- `prove_statements` after pairing and parsing, successful verdicts only.
    `single` is the verdict of a one-statement script and `render` the
    restoration of masked text. -/
def script {{S W : Type}} (pair : W → S → S → Option (List String))
    (single : S → S → Option (List String)) (written : S → W) (union : W → W → W)
    (empty : W) (routines : List S → List S → Bool) (render : String → String)
    (ls rs : List S) : Option (List String) :=
  if {lengths} then none else
  if {none} then none else
  if {routines} then none else
  let out :=
    if {one} then
      match ls, rs with
      | a :: _, b :: _ => single a b
      | _, _ => none
    else (pairs pair written union empty ls rs []).map PredicateVerdict.dedup
  out.map (List.map render)

end RustScript"#,
        contains = guard(contains)?,
        empty = guard(empty)?,
        tail = guard(&tail)?,
        different = guard(different)?,
        view_facts = guard(view_facts)?,
        consumed = guard(consumed)?,
        identical = guard(identical)?,
        blocking = guard(blocking)?,
        dynamic = guard(dynamic)?,
        lengths = guard(lengths)?,
        none = guard(none)?,
        routines = guard(routines)?,
        one = guard(one)?,
    );
    Ok(())
}
