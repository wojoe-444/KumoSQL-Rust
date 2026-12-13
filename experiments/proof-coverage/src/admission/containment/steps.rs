//! Extract only the two set-operation steps. Earlier equality and filter
//! successes are outside this projection and require separate evidence.
use super::{boolean, check, function, init, text, Result};
use quote::quote;
use syn::{punctuated::Punctuated, Expr, File, Stmt, Token};

fn choices(body: &Expr) -> Result<String> {
    let body = match body {
        Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => {
            let [Stmt::Expr(inner, None)] = b.block.stmts.as_slice() else {
                return Err("expected one choice list".into());
            };
            inner
        }
        other => other,
    };
    let Expr::Macro(m) = body else {
        return Err("expected vec of alternatives".into());
    };
    check(
        m.attrs.is_empty() && m.mac.path.is_ident("vec"),
        "set candidates",
    )?;
    let mut items = vec![];
    if !m.mac.tokens.is_empty() {
        for pair in m
            .mac
            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)?
        {
            items.push(match text(pair).as_str() {
                "(left , semantics)" => "(.left, s)",
                "(right , semantics)" => "(.right, s)",
                "(left , set)" => "(.left, .set)",
                "(right , set)" => "(.right, .set)",
                _ => return Err("unsupported containment candidate".into()),
            });
        }
    }
    Ok(format!("[{}]", items.join(", ")))
}

fn table(expr: &Expr) -> Result<String> {
    let Expr::Match(m) = expr else {
        return Err("expected set choice table".into());
    };
    check(
        m.attrs.is_empty() && text(&m.expr) == text(quote!((op, quantifier))),
        "set operation pair",
    )?;
    let mut out = String::new();
    for arm in &m.arms {
        check(
            arm.attrs.is_empty() && arm.guard.is_none(),
            "set operation arm",
        )?;
        let pat = match text(&arm.pat).as_str() {
            "(SetOperator :: Except , SetQuantifier :: Distinct)" => ".except",
            "(SetOperator :: Except , SetQuantifier :: All)" => ".exceptAll",
            "(SetOperator :: Intersect , SetQuantifier :: Distinct)" => ".inter",
            "(SetOperator :: Intersect , SetQuantifier :: All)" => ".interAll",
            "_" => "_",
            _ => return Err("unsupported set operation pattern".into()),
        };
        out.push_str(&format!("  | {pat} => {}\n", choices(&arm.body)?));
    }
    Ok(out)
}

fn conditional(stmt: &Stmt) -> Result<&syn::ExprIf> {
    let Stmt::Expr(Expr::If(i), None) = stmt else {
        return Err("expected set guard".into());
    };
    Ok(i)
}

pub(super) fn translate(file: &File) -> Result<String> {
    let f = function(
        file,
        "",
        "prove_contained",
        &text(quote!(fn prove_contained(
        n: &Query, b: &Query, semantics: ContainmentSemantics, opts: &SmtOptions,
        depth: usize, unsupported: &mut bool,) -> Option<ContainmentResult>)),
    )?;
    let [.., plain, narrow, broad, none] = f.stmts.as_slice() else {
        return Err("missing set steps".into());
    };
    let Expr::Closure(c) = init(plain)? else {
        return Err("missing plain predicate".into());
    };
    let Expr::Block(b) = &*c.body else {
        return Err("missing plain body".into());
    };
    let [Stmt::Expr(predicate, None)] = b.block.stmts.as_slice() else {
        return Err("unexpected plain body".into());
    };
    let [inner] = conditional(narrow)?.then_branch.stmts.as_slice() else {
        return Err("missing narrow match".into());
    };
    let [_, list, _] = conditional(inner)?.then_branch.stmts.as_slice() else {
        return Err("missing candidates".into());
    };
    let cases = init(list)?;
    let [parts, _] = conditional(broad)?.then_branch.stmts.as_slice() else {
        return Err("missing union match".into());
    };
    let Expr::Call(call) = init(parts)? else {
        return Err("missing branch expansion".into());
    };
    let distinct = call.args.last().ok_or("missing union mode")?;
    let expected: syn::Block = syn::parse_quote!({
        let plain = |q: &Query| {
            #predicate
        };
        if plain(&n) {
            if let SetExpr::SetOperation {
                op,
                quantifier,
                mode: None,
                corresponding: None,
                left,
                right,
            } = &n.body
            {
                let set = ContainmentSemantics::Set;
                let candidates: Vec<(&SetExpr, ContainmentSemantics)> = #cases;
                for (side, sem) in candidates {
                    if let Some(r) = prove_contained(
                        &Query::from_body(side.clone()),
                        &b,
                        sem,
                        opts,
                        depth + 1,
                        unsupported,
                    ) {
                        return Some(ContainmentResult {
                            method: Some(format!("set operation+{}", r.method.unwrap_or_default())),
                            semantics,
                            ..r
                        });
                    }
                }
            }
        }
        if plain(&b) {
            let parts = branches(&b.body, #distinct);
            if parts.len() > 1 {
                for part in parts {
                    if let Some(r) = prove_contained(
                        &n,
                        &Query::from_body(part),
                        semantics,
                        opts,
                        depth + 1,
                        unsupported,
                    ) {
                        return Some(ContainmentResult {
                            method: Some(format!("union branch+{}", r.method.unwrap_or_default())),
                            ..r
                        });
                    }
                }
            }
        }
        None
    });
    check(
        text(expected) == text(quote!({#plain #narrow #broad #none})),
        "set operation steps",
    )?;

    let branches = function(
        file,
        "",
        "branches",
        &text(quote!(fn branches(body:&SetExpr,distinct_ok:bool)->Vec<SetExpr>)),
    )?;
    let [Stmt::Expr(Expr::Match(m), None)] = branches.stmts.as_slice() else {
        return Err("missing union recursion".into());
    };
    let (_, guard) = m
        .arms
        .first()
        .and_then(|a| a.guard.as_ref())
        .ok_or("missing union guard")?;
    let expected: syn::Block = syn::parse_quote!({
        match body {
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier,
                mode: None,
                corresponding: None,
                left,
                right,
            } if #guard => {
                let mut out = branches(left, distinct_ok);
                out.extend(branches(right, distinct_ok));
                out
            }
            other => vec![other.clone()],
        }
    });
    check(text(expected) == text(&branches), "union recursion")?;
    Ok(format!(
        "def plain (q : Wrappers) : Bool := {}

def choices (s : Mode) : Op → List (Side × Mode)
{}
def unionGuard (allRows distinctOk : Bool) : Bool := {}

def expand (s : Mode) (op : Op) : Bool :=
  let distinctOk := {}
  match op with
  | .unionAll => unionGuard true distinctOk
  | .union => unionGuard false distinctOk
  | _ => false

def branches (s : Mode) : Query → List Query
  | .select i d p => [.select i d p]
  | .combine op l r =>
    if expand s op then branches s l ++ branches s r else [.combine op l r]
",
        boolean(predicate)?,
        table(cases)?,
        boolean(guard)?,
        boolean(distinct)?
    ))
}
