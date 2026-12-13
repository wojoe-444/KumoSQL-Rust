//! Translate the aligned predicate success path in static_proof_with.
//! Earlier exits (including canonical equality) lie outside this path.
use super::{check, domain, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, Stmt};

fn labels(stmts: &[Stmt]) -> Result<String> {
    let mut out = vec![];
    for stmt in stmts {
        out.push(match text(stmt).as_str() {
            "used . extend (a . fact_texts . iter () . cloned ()) ;" => "s.labels",
            "used . extend (proof . premises) ;" => "proof.premises",
            "used . extend (proof . notes) ;" => "proof.notes",
            _ => return Err("unsupported predicate assumption".into()),
        });
    }
    Ok(if out.is_empty() {
        "[]".into()
    } else {
        out.join(" ++ ")
    })
}

fn dedup_guard() -> Result<&'static str> {
    let util = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/util.rs")?)?;
    let f = function(
        &util,
        "",
        "dedup",
        &text(quote!(
            fn dedup<T: PartialEq + Clone>(items: impl IntoIterator<Item = T>) -> Vec<T>
        )),
    )?;
    let [_, Stmt::Expr(Expr::ForLoop(items), None), _] = f.stmts.as_slice() else {
        return Err("missing label loop".into());
    };
    let [Stmt::Expr(Expr::If(fresh), None)] = items.body.stmts.as_slice() else {
        return Err("missing label test".into());
    };
    let test = &fresh.cond;
    let expected: syn::Block = syn::parse_quote!({
        let mut out: Vec<T> = Vec::new();
        for item in items {
            if #test {
                out.push(item);
            }
        }
        out
    });
    check(text(&f) == text(expected), "label deduplication")?;
    match text(test).as_str() {
        "! out . contains (& item)" => Ok("!acc.contains t"),
        "out . contains (& item)" => Ok("acc.contains t"),
        _ => Err("unsupported deduplication guard".into()),
    }
}

fn mismatch(expr: &Expr) -> Result<String> {
    if let Expr::Binary(bin) = expr {
        if matches!(bin.op, syn::BinOp::Or(_) | syn::BinOp::And(_)) {
            let op = text(bin.op);
            return Ok(format!(
                "({} {op} {})",
                mismatch(&bin.left)?,
                mismatch(&bin.right)?
            ));
        }
    }
    match text(expr).as_str() {
        "ls . len () != rs . len ()" => Ok("xs.length != ys.length".into()),
        "query_to_sql_compact (& lq) != query_to_sql_compact (& rq)" => Ok("lt != rt".into()),
        "lq != rq" => Ok("left != right".into()),
        _ => Err("unsupported alignment condition".into()),
    }
}

fn alignment(file: &syn::File) -> Result<String> {
    let f = function(
        file,
        "",
        "align_impl",
        &text(quote!(
            fn align_impl(l: &Canonical, r: &Canonical, schema: Option<&ProverSchema>, rows: bool,) -> Option<Alignment>
        )),
    )?;
    let [.., Stmt::Expr(Expr::If(reject), None), _] = f.stmts.as_slice() else {
        return Err("missing slot alignment".into());
    };
    let guard = &reject.cond;
    let expected: syn::Block = syn::parse_quote!({
        let mut lq = l.query.clone();
        let mut rq = r.query.clone();
        let mut ls = Vec::new();
        let mut rs = Vec::new();
        let mut n = 0;
        slots_query(&mut lq, &l.aliases, schema, &mut ls, &mut n, rows);
        let mut m = 0;
        slots_query(&mut rq, &r.aliases, schema, &mut rs, &mut m, rows);
        if #guard {
            return None;
        }
        Some(Alignment {
            pairs: ls.into_iter().zip(rs).collect(),
        })
    });
    check(text(&f) == text(expected), "slot alignment")?;
    mismatch(guard)
}

pub fn run() -> Result<()> {
    let fresh = dedup_guard()?;
    let file = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/smt.rs")?)?;
    domain(&file, "SlotKind", "Where,Having,Qualify,On,Projection")?;
    let mismatch = alignment(&file)?;
    let f = function(
        &file,
        "",
        "static_proof_with",
        &text(quote!(
            fn static_proof_with(l: &Query, r: &Query, schema: Option<&ProverSchema>, opts: &SmtOptions, propagate_constants: bool,) -> StaticProof
        )),
    )?;
    let [.., Stmt::Expr(Expr::If(aligned), None), failure] = f.stmts.as_slice() else {
        return Err("missing predicate path".into());
    };
    let [.., Stmt::Expr(Expr::ForLoop(pairs), None), Stmt::Expr(Expr::If(success), None)] =
        aligned.then_branch.stmts.as_slice()
    else {
        return Err("missing predicate loop".into());
    };
    let [_, Stmt::Local(filter), Stmt::Expr(Expr::If(filters), None), Stmt::Expr(Expr::Match(row), None)] =
        pairs.body.stmts.as_slice()
    else {
        return Err("unexpected predicate step".into());
    };
    let guard = &filter.init.as_ref().ok_or("missing slot kind")?.expr;
    let [Stmt::Expr(Expr::Match(first), None)] = filters.then_branch.stmts.as_slice() else {
        return Err("missing filter decision".into());
    };
    let [_, plain] = first.arms.as_slice() else {
        return Err("missing plain case".into());
    };
    let Expr::Block(block) = &*plain.body else {
        return Err("missing plain block".into());
    };
    let [_, Stmt::Expr(Expr::If(with_facts), None)] = block.block.stmts.as_slice() else {
        return Err("missing fact case".into());
    };
    let [facts @ .., _] = with_facts.then_branch.stmts.as_slice() else {
        return Err("missing continue".into());
    };
    let [proved, missing] = row.arms.as_slice() else {
        return Err("missing row decision".into());
    };
    let Expr::Block(body) = &*proved.body else {
        return Err("missing proof body".into());
    };
    let [used @ .., _, _, _] = body.block.stmts.as_slice() else {
        return Err("missing row effects".into());
    };
    let [_, Stmt::Expr(Expr::If(nan), None), _, _] = success.then_branch.stmts.as_slice() else {
        return Err("missing disclosure".into());
    };
    let disclosure = &nan.cond;
    let failed = &missing.body;
    let fallback = if text(failed)
        == text(quote!({
            diagnostics.extend(a.facts.inapplicable.iter().cloned());
            all = false;
            break;
        })) {
        "none"
    } else if text(failed)
        == text(quote!({
            diagnostics.extend(a.facts.inapplicable.iter().cloned());
            continue;
        }))
    {
        "some ⟨[], false⟩"
    } else {
        return Err("unsupported failed predicate decision".into());
    };

    let expected: syn::Block = syn::parse_quote!({
        if let Some(alignment) = align_with_rows(&lc, &rc, schema) {
            let mut all = true;
            let mut used = Vec::new();
            let mut scoped = false;
            let mut values = false;
            let mut beyond_solver = false;
            for (a, b) in &alignment.pairs {
                if a.expr == b.expr {
                    continue;
                }
                let is_filter = #guard;
                if is_filter {
                    match filter_equivalent(&a.expr, &b.expr, &PredicateFacts::default()) {
                        Decision::Holds => continue,
                        _ => {
                            let plain = a.facts.without_row_axioms();
                            if filter_equivalent(&a.expr, &b.expr, &plain).holds() {
                                #(#facts)*
                                continue;
                            }
                        }
                    }
                }
                match crate::row_conditions::prove_pair(&a.expr, &b.expr, is_filter, &a.facts) {
                    Some(proof) => {
                        #(#used)*
                        scoped = true;
                        values |= !is_filter;
                        beyond_solver = true;
                    }
                    None => #failed
                }
            }
            if all {
                assumptions.extend(used);
                if #disclosure {
                    assumptions.push(crate::canonical::NAN_ASSUMPTION.to_string());
                }
                let reason = match (scoped, values) {
                    (_, true) => "the canonical structures match, every differing filter keeps the same rows and every differing select-list expression is the same value in every row it sees (three-valued predicate proof; row conditions listed as assumptions)",
                    (true, false) => "the canonical structures match and every differing filter keeps the same rows (three-valued predicate proof; row conditions listed as assumptions)",
                    _ => "the canonical structures match and every differing filter keeps the same rows (three-valued predicate proof)",
                };
                return StaticProof {
                    proven: true,
                    reason: reason.into(),
                    method: "canonical + predicate solver".into(),
                    assumptions: crate::util::dedup(assumptions),
                    diagnostics,
                    normalized,
                    unsupported: false,
                };
            }
        }
        StaticProof {
            reason: "the normalized query structures differ".into(),
            diagnostics,
            normalized,
            ..StaticProof::default()
        }
    });
    check(
        text(quote!({#aligned #failure})) == text(expected),
        "predicate verdict",
    )?;
    let filter = match text(guard).as_str() {
        "a . kind != SlotKind :: Projection" => "s.kind != .projection",
        "true" => "true",
        _ => return Err("unsupported projection guard".into()),
    };
    let nan = match text(disclosure).as_str() {
        "beyond_solver" => "o.usesRows",
        "false" => "false",
        _ => return Err("unsupported NaN disclosure".into()),
    };

    let plain = labels(facts)?;
    check(!plain.contains("proof."), "out-of-scope proof")?;
    let row = labels(used)?;
    println!(
        r#"import VerdictInput

/- Generated from the predicate path in smt.rs and util.rs with --verdict. -/
namespace PredicateVerdict

def align {{Shape A : Type}} [DecidableEq Shape] (left right : Shape)
    (lt rt : String) (xs ys : List A) : Option (List (A × A)) :=
  if {mismatch} then none else some (xs.zip ys)

def insertLabel (acc : List String) (t : String) :=
  if {fresh} then acc ++ [t] else acc

def dedup (xs : List String) := xs.foldl insertLabel []

def step (s : Slot) : Option Outcome :=
  let filter := {filter}
  if s.identical || (filter && s.free) then some ⟨[], false⟩
  else if filter && s.plain then some ⟨{plain}, false⟩
  else match s.row filter with
    | none => {fallback}
    | some proof => some ⟨{row}, true⟩

def loop : List Slot → Option Outcome
  | [] => some ⟨[], false⟩
  | s :: ss => do
    let a ← step s
    let b ← loop ss
    return ⟨a.used ++ b.used, a.usesRows || b.usesRows⟩

def verdict (base : List String) (note : String) (ss : List Slot) : Option (List String) :=
  match loop ss with
  | none => none
  | some o => some (dedup (base ++ o.used ++ if {nan} then [note] else []))

end PredicateVerdict"#
    );
    Ok(())
}
