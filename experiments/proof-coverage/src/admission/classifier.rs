//! Extract the ordered discharge match and the note-only exception.
//! Registry contents and structural analysis are explicit parameters.
use super::{boolean, check, condition, function, text, Result};
use quote::quote;
use syn::{Expr, File, Stmt};

fn discharge(expr: &Expr) -> Result<String> {
    match expr {
        Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => {
            let [Stmt::Expr(value, None)] = b.block.stmts.as_slice() else {
                return Err("expected discharge expression".into());
            };
            discharge(value)
        }
        Expr::If(i) if i.attrs.is_empty() => {
            let [Stmt::Expr(yes, None)] = i.then_branch.stmts.as_slice() else {
                return Err("expected single discharge".into());
            };
            let (_, no) = i
                .else_branch
                .as_ref()
                .ok_or("missing alternate discharge")?;
            Ok(format!(
                "(if {} then {} else {})",
                boolean(&i.cond)?,
                discharge(yes)?,
                discharge(no)?
            ))
        }
        Expr::Call(c) if c.attrs.is_empty() && text(&c.func) == "Discharge :: Proved" => {
            let [Expr::MethodCall(detail)] = c.args.iter().collect::<Vec<_>>().as_slice() else {
                return Err("expected single proof detail".into());
            };
            check(
                detail.attrs.is_empty()
                    && detail.method == "to_string"
                    && detail.args.is_empty()
                    && detail.turbofish.is_none()
                    && matches!(&*detail.receiver, Expr::Lit(l) if l.attrs.is_empty() && matches!(l.lit,syn::Lit::Str(_))),
                "proof detail",
            )?;
            Ok(".proved".into())
        }
        _ => Ok(match text(expr).as_str() {
            "Discharge :: Input" => ".input",
            "Discharge :: External" => ".external",
            "Discharge :: Scope" => ".scope",
            _ => return Err("unsupported discharge".into()),
        }
        .into()),
    }
}

fn premise(file: &File) -> Result<String> {
    let block = function(
        file,
        "Registry",
        "premise",
        &text(quote!(fn premise(&self, text: &str, structure: &Structure) -> Premise)),
    )?;
    let [lookup, Stmt::Local(binding), result] = block.stmts.as_slice() else {
        return Err("expected premise lookup, match and result".into());
    };
    check(
        text(lookup)
            == text(
                quote!(let kind = self.texts.get(text).copied().unwrap_or(PremiseKind::Unrecognized);),
            )
            && text(result)
                == text(quote!(Premise {
                    kind,
                    text: text.to_string(),
                    discharge,
                }))
            && binding.attrs.is_empty()
            && text(&binding.pat) == "discharge",
        "registry lookup",
    )?;
    let init = binding.init.as_ref().ok_or("missing discharge binding")?;
    let Expr::Match(m) = &*init.expr else {
        return Err("expected discharge match".into());
    };
    check(
        init.diverge.is_none() && m.attrs.is_empty() && text(&m.expr) == "kind",
        "discharge match",
    )?;
    let (fallback, arms) = m.arms.split_last().ok_or("no discharge arms")?;
    check(
        fallback.attrs.is_empty() && fallback.guard.is_none() && text(&fallback.pat) == "_",
        "discharge fallback",
    )?;
    let mut out = String::new();
    for arm in arms {
        check(arm.attrs.is_empty(), "discharge arm")?;
        let mut test = condition(&arm.pat)?;
        if let Some((_, guard)) = &arm.guard {
            test = if test == "true" {
                boolean(guard)?
            } else {
                format!("({test}) && {}", boolean(guard)?)
            };
        }
        out.push_str(&format!(
            "  if {test} then {} else\n",
            discharge(&arm.body)?
        ));
    }
    out.push_str(&format!("  {}", discharge(&fallback.body)?));
    Ok(out)
}

pub(super) fn translate(file: &File) -> Result<String> {
    let block = function(
        file,
        "Structure",
        "classify",
        &text(quote!(fn classify(&self, registry: &Registry, texts: &[String]) -> Vec<Premise>)),
    )?;
    let [empty, collect, consumed, Stmt::Expr(Expr::If(outer), None), result] =
        block.stmts.as_slice()
    else {
        return Err("expected classification sequence".into());
    };
    check(
        text(quote!(#empty #collect #consumed #result))
            == text(quote!(
                let mut out: Vec<Premise> = Vec::new();
                for text in texts {
                    let premise = registry.premise(text, self);
                    if !out.contains(&premise) {out.push(premise);}
                }
                let consumes_fact = out.iter().any(|p| p.kind == PremiseKind::DeclaredFact && p.text != DECLARED_FACTS_NOTE);
                out
            )),
        "premise deduplication and fact consumption",
    )?;
    let [Stmt::Expr(Expr::ForLoop(f), None)] = outer.then_branch.stmts.as_slice() else {
        return Err("expected note loop".into());
    };
    let [Stmt::Expr(Expr::If(inner), None)] = f.body.stmts.as_slice() else {
        return Err("expected note guard".into());
    };
    check(
        outer.attrs.is_empty()
            && outer.else_branch.is_none()
            && f.attrs.is_empty()
            && f.label.is_none()
            && text(&f.pat) == "p"
            && text(&f.expr)
                == text(quote!(out
                    .iter_mut()
                    .filter(|p| p.text == DECLARED_FACTS_NOTE)))
            && inner.attrs.is_empty()
            && inner.else_branch.is_none(),
        "note filter",
    )?;
    let [Stmt::Expr(Expr::Assign(update), Some(_))] = inner.then_branch.stmts.as_slice() else {
        return Err("expected note update".into());
    };
    check(
        update.attrs.is_empty() && text(&update.left) == "p . discharge",
        "note update target",
    )?;
    Ok(format!(
        "def discharge (s : Signals) (k : Kind) : Discharge :=
{}

def lookup (s : Signals) (registry : Registry) (label : String) : Entry :=
  let k := (registry label).getD .Unrecognized
  ⟨label, k, discharge s k⟩

def collectEntries (s : Signals) (registry : Registry) (labels : List String) :=
  (labels.map (lookup s registry)).foldl insertFresh []

def consumesFact (note : String) (e : Entry) : Bool :=
  e.claim.kind == .DeclaredFact && e.text != note

def finish (note : String) (consumes : Bool) (e : Entry) : Claim :=
  if {} && (e.text == note) && ({}) then
    {{e.claim with discharge := {}}}
  else e.claim

def classify (s : Signals) (registry : Registry) (note : String) (labels : List String) :=
  let entries := collectEntries s registry labels
  entries.map (finish note (entries.any (consumesFact note)))
",
        premise(file)?,
        boolean(&outer.cond)?,
        boolean(&inner.cond)?,
        discharge(&update.right)?
    ))
}
