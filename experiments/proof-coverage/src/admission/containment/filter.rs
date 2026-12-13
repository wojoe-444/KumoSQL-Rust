//! Project the stronger-filter slot loop, stage detection and DISTINCT
//! placement. The surrounding code is checked against statement templates.
//! Predicate solver answers and shallow expression visits remain inputs.
use super::{boolean, check, function, init, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, File, Item, Stmt};

fn aggregates(file: &File) -> Result<String> {
    let mut lists = file.items.iter().filter_map(|i| match i {
        Item::Const(c) if c.ident == "AGGREGATES" => Some(c),
        _ => None,
    });
    let list = lists.next().ok_or("missing aggregate list")?;
    let Expr::Reference(slice) = &*list.expr else {
        return Err("expected aggregate slice".into());
    };
    let Expr::Array(names) = &*slice.expr else {
        return Err("expected aggregate array".into());
    };
    check(
        lists.next().is_none() && list.attrs.iter().all(|a| a.path().is_ident("doc")),
        "aggregate names",
    )?;
    let name = function(
        file,
        "",
        "is_aggregate_name",
        &text(quote!(fn is_aggregate_name(upper: &str) -> bool)),
    )?;
    let call = function(
        file,
        "",
        "is_aggregate_call",
        &text(quote!(fn is_aggregate_call(f: &Function) -> bool)),
    )?;
    check(
        text(name) == text(quote!({ AGGREGATES.contains(&base_name(upper)) }))
            && text(call)
                == text(quote!({
                    f.over.is_none() && is_aggregate_name(&f.upper_name())
                })),
        "aggregate classification",
    )?;
    let mut words = Vec::new();
    for e in &names.elems {
        let lit: syn::LitStr = syn::parse2(quote!(#e))?;
        let s = lit.value();
        check(
            s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'),
            "aggregate spelling",
        )?;
        words.push(format!("\"{s}\""));
    }
    Ok(words.join(", "))
}

fn distinct(file: &File) -> Result<String> {
    let f = function(
        file,
        "",
        "distinct_root",
        &text(quote!(fn distinct_root(q: &Query) -> Query)),
    )?;
    let [_, _, Stmt::Expr(Expr::If(i), None), _] = f.stmts.as_slice() else {
        return Err("missing DISTINCT placement".into());
    };
    let cond = &i.cond;
    let expected: syn::Block = syn::parse_quote!({
        let mut q = q.clone();
        if !matches!(q.body, SetExpr::Select(_)) {
            return q;
        }
        if #cond {
            q.pipes.push(PipeOperator::Distinct);
        } else if let SetExpr::Select(s) = &mut q.body {
            s.distinct = true;
        }
        q
    });
    check(text(&f) == text(expected), "DISTINCT root")?;
    match text(cond).as_str() {
        "q . limit . is_some () || ! q . pipes . is_empty ()" => Ok("limited || piped".into()),
        "q . limit . is_some () && ! q . pipes . is_empty ()" => Ok("limited && piped".into()),
        _ => Err("unsupported DISTINCT guard".into()),
    }
}

fn stages(file: &File) -> Result<String> {
    let f = function(
        file,
        "",
        "filter_stages",
        &text(quote!(fn filter_stages(root: &Select) -> FilterStages)),
    )?;
    let [_, _, any, _] = f.stmts.as_slice() else {
        return Err("missing filter stages".into());
    };
    let Expr::Closure(c) = init(any)? else {
        return Err("missing projection classifier".into());
    };
    let Expr::Block(b) = &*c.body else {
        return Err("missing projection body".into());
    };
    let [Stmt::Expr(Expr::Binary(or), None)] = b.block.stmts.as_slice() else {
        return Err("missing QUALIFY check".into());
    };
    let Expr::Binary(inner) = &*or.left else {
        return Err("missing HAVING check".into());
    };
    let having = &inner.right;
    let qualify = &or.right;
    let Expr::MethodCall(items) = &*inner.left else {
        return Err("missing projection loop".into());
    };
    let Some(Expr::Closure(check_item)) = items.args.first() else {
        return Err("missing item guard".into());
    };
    let Expr::Match(m) = &*check_item.body else {
        return Err("missing item match".into());
    };
    let [_, star, _] = m.arms.as_slice() else {
        return Err("unexpected projection arms".into());
    };
    let replace = &star.body;
    let expected: syn::Block = syn::parse_quote!({
        use crate::util::{contains_aggregate, contains_window};
        let having_slot = root.group_by.is_some()
            || root
                .projection
                .iter()
                .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)));
        let any = |test: fn(&Expr) -> bool| {
            root.projection.iter().any(|item| match item {
                SelectItem::Expr { expr, .. } => test(expr),
                SelectItem::Wildcard(options) => #replace,
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    test(qualifier) || options.replace.iter().any(|r| test(&r.expr))
                }
            }) || #having
                || #qualify
        };
        FilterStages {
            having_slot,
            grouped: root.group_by.is_some() || any(contains_aggregate),
            windowed: any(contains_window),
        }
    });
    check(text(&f) == text(expected), "filter stages")?;
    let clause = |e: &Expr| -> Result<&'static str> {
        match text(e).as_str() {
            "root . having . as_ref () . is_some_and (test)" => {
                Ok("(q.having.any (fun xs => xs.any test))")
            }
            "root . qualify . as_ref () . is_some_and (test)" => {
                Ok("(q.qualify.any (fun xs => xs.any test))")
            }
            "false" => Ok("false"),
            _ => Err("unsupported clause test".into()),
        }
    };
    let replacement =
        if text(replace) == text(quote!(options.replace.iter().any(|r| test(&r.expr)))) {
            ".star rs => rs.any (fun xs => xs.any test)"
        } else if text(replace) == "false" {
            ".star _ => false"
        } else {
            return Err("unsupported replacement test".into());
        };
    Ok(format!(
        r#"def checksItem (test : Call → Bool) : Item → Bool
  | .expr xs => xs.any test
  | {replacement}
  | .qualified base rs => base.any test || rs.any (fun xs => xs.any test)

def checksRoot (q : Root) (test : Call → Bool) :=
  q.projection.any (checksItem test) || {} || {}

def havingSlot (q : Root) :=
  q.grouped || q.projection.any (fun i => match i with
    | .expr xs => xs.any aggregate
    | _ => false)

def groups (q : Root) := q.grouped || checksRoot q aggregate
def windows (q : Root) := checksRoot q Call.over"#,
        clause(having)?,
        clause(qualify)?
    ))
}

fn slots(file: &File) -> Result<String> {
    let f = function(
        file,
        "",
        "stronger_filter",
        &text(quote!(
            fn stronger_filter(n: &Query, b: &Query, semantics: ContainmentSemantics, opts: &SmtOptions,) -> Option<ContainmentResult>
        )),
    )?;
    let [.., group, window, _, _, _, Stmt::Expr(Expr::ForLoop(pairs), None), _, _, _, _, _, _] =
        f.stmts.as_slice()
    else {
        return Err("missing alignment loop".into());
    };
    let (group, window) = (init(group)?, init(window)?);
    let [_, _, Stmt::Expr(Expr::If(same), None), guard, _, _, _] = pairs.body.stmts.as_slice()
    else {
        return Err("unexpected slot loop".into());
    };
    let same_block = &same.then_branch;
    let Expr::Binary(and) = init(guard)? else {
        return Err("missing monotonicity guard".into());
    };
    let Expr::Match(kinds) = &*and.right else {
        return Err("missing slot kinds".into());
    };
    let [w, h, _, _] = kinds.arms.as_slice() else {
        return Err("unexpected slot kinds".into());
    };
    let (where_ok, having_ok) = (&w.body, &h.body);
    let expected: syn::Block = syn::parse_quote!({
        let copts = CanonOptions {
            schema: opts.schema,
            ignore_row_order: true,
            compare_names: false,
            ..CanonOptions::default()
        };
        let nc = canonicalize_query(n, &copts).ok()?;
        let bc = canonicalize_query(b, &copts).ok()?;
        if [n, b, &nc.query, &bc.query]
            .into_iter()
            .any(selects_rows_by_position)
        {
            return None;
        }
        let mut assumptions = Vec::new();
        for q in [n, b] {
            let (blocking, judged) = crate::smt::nondeterminism(q, opts.schema, opts.same_tie_breaking);
            if !blocking.is_empty() {
                return None;
            }
            assumptions.extend(judged);
        }
        let alignment = align(&nc, &bc, opts.schema)?;
        let root = root_select(&nc.query)?;
        let broad = root_select(&bc.query)?;
        let left = filter_stages(root);
        let right = filter_stages(broad);
        if left.having_slot != right.having_slot || root.qualify.is_some() != broad.qualify.is_some() {
            return None;
        }
        let aggregated = #group;
        let windows = #window;
        let root_slots = 1 + usize::from(left.having_slot) + usize::from(root.qualify.is_some());
        let first_root = alignment.pairs.len().checked_sub(root_slots)?;
        let mut narrowed = false;
        for (i, (a, c)) in alignment.pairs.iter().enumerate() {
            if a.expr == c.expr {
                continue;
            }
            if filter_equivalent(&a.expr, &c.expr, &PredicateFacts::default()).holds() {
                continue;
            }
            if filter_equivalent(&a.expr, &c.expr, &a.facts).holds() #same_block
            let monotone = i >= first_root
                && match a.kind {
                    SlotKind::Where => #where_ok,
                    SlotKind::Having => #having_ok,
                    SlotKind::Qualify => true,
                    SlotKind::On | SlotKind::Projection => false,
                };
            if !monotone {
                return None;
            }
            match implies(&a.expr, &c.expr, &PredicateFacts::default()) {
                Decision::Holds => {}
                _ => match implies(&a.expr, &c.expr, &a.facts) {
                    Decision::Holds => assumptions.extend(a.fact_texts.iter().cloned()),
                    _ => return None,
                },
            }
            narrowed = true;
        }
        if !narrowed {
            return None;
        }
        assumptions.push(crate::canonical::NAN_ASSUMPTION.to_string());
        assumptions.extend(nc.assumptions.iter().cloned());
        assumptions.extend(bc.assumptions.iter().cloned());
        assumptions.push(crate::canonical::ERRORS_ASSUMPTION.to_string());
        Some(ContainmentResult::contained_by(
            semantics,
            "stronger filter over the same rows",
            crate::util::dedup(assumptions),
        ))
    });
    check(text(&f) == text(expected), "stronger filter")?;
    let used = if text(same_block)
        == text(quote!({
            assumptions.extend(a.fact_texts.iter().cloned());
            continue;
        })) {
        "e.labels"
    } else if text(same_block)
        == text(quote!({
            continue;
        }))
    {
        "[]"
    } else {
        return Err("unsupported slot disclosure".into());
    };
    Ok(format!(
        r#"def monotone (aggregated windowed : Bool) : Kind → Bool
  | .whereSlot => {}
  | .having => {}
  | .qualify => true
  | .on | .projection => false

def step (l r : Root) (atRoot : Bool) (s : Slot) : Option Result :=
  let e := s.evidence
  if e.identical || e.sameFree then some ⟨false, []⟩
  else if e.sameFacts then some ⟨false, {used}⟩
  else if !(atRoot && monotone {} {} s.kind) then none
  else if e.impliesFree then some ⟨true, []⟩
  else if e.impliesFacts then some ⟨true, e.labels⟩
  else none

def loop (l r : Root) : Nat → List Slot → Option Result
  | _, [] => some ⟨false, []⟩
  | prior, s :: ss => do
    let a ← step l r (prior == 0) s
    let b ← loop l r (prior - 1) ss
    return ⟨a.narrowed || b.narrowed, a.used ++ b.used⟩

def collect (l r : Root) (slots : List Slot) : Option (List String) := do
  if havingSlot l != havingSlot r || l.qualify.isSome != r.qualify.isSome then none else
    let n := 1 + (havingSlot l).toNat + l.qualify.isSome.toNat
    if slots.length < n then none else
      let result ← loop l r (slots.length - n) slots
      if result.narrowed then some result.used else none"#,
        boolean(where_ok)?,
        boolean(having_ok)?,
        boolean(group)?,
        boolean(window)?
    ))
}

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/containment.rs",
    )?)?;
    let names = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/volatile.rs",
    )?)?;
    println!(
        r#"import FilterInput

/- Generated from containment.rs and volatile.rs with --filters. -/
namespace FilterRule

def placement (selectRoot limited piped : Bool) : Placement :=
  if !selectRoot then .unchanged else if {} then .trailing else .early

def aggregate (c : Call) := !c.over && ([{}] : List String).contains c.baseName

{}

{}

end FilterRule"#,
        distinct(&file)?,
        aggregates(&names)?,
        stages(&file)?,
        slots(&file)?
    );
    Ok(())
}
