//! Project label selection and shallow function traversal. The closed
//! union translator separately matches the rest of Evaluator::select.
use super::{check, function, parts, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let util = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/util.rs")?)?;
    let eval = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/eval.rs")?)?;
    let signature: syn::Signature = syn::parse_quote!(fn implicit_name(&self) -> Option<String>);
    let actual = function(&ast, "Expr", "implicit_name", &text(signature))?;
    let (last_src, last) = slot(
        &actual,
        quote!(parts.last()),
        quote!(parts.first()),
        "ns.getLast?",
        "ns.head?",
    );
    let (nested_src, nested) = slot(
        &actual,
        quote!(inner.implicit_name()),
        quote!(inner.implicit_name().and(None)),
        "implicitLabel e",
        "(implicitLabel e).filter (fun _ => false)",
    );
    let expected: Block = syn::parse_quote!({
        match self {
            Expr::Identifier(ident) => Some(ident.value.clone()),
            Expr::CompoundIdentifier(parts) => #last_src.map(|p| p.value.clone()),
            Expr::FieldAccess { field, .. } => Some(field.value.clone()),
            Expr::Nested(inner) => #nested_src,
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "syntax implicit_name")?;

    let signature: syn::Signature = syn::parse_quote!(fn output_name(&self) -> Option<String>);
    let actual = function(&ast, "SelectItem", "output_name", &text(signature))?;
    let (alias_src, alias) = slot(
        &actual,
        quote!(Some(alias.value.clone())),
        quote!(Some(alias.value.to_uppercase())),
        "some n",
        "some n.toUpper",
    );
    let expected: Block = syn::parse_quote!({
        match self {
            SelectItem::Expr {
                alias: Some(alias), ..
            } => #alias_src,
            SelectItem::Expr { expr, .. } => expr.implicit_name(),
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "syntax output_name")?;

    let signature: syn::Signature = syn::parse_quote!(fn lower(s: &str) -> String);
    let actual = function(&eval, "", "lower", &text(signature))?;
    let (fold_src, fold) = slot(
        &actual,
        quote!(s.to_lowercase()),
        quote!(s.to_uppercase()),
        "s.toLower",
        "s.toUpper",
    );
    let expected: Block = syn::parse_quote!({
        #fold_src
    });
    check(text(&actual) == text(expected), "syntax lower")?;

    // Expr::children is the single source of the traversal: util::children forwards to it, and it
    // collects visit_children_cf, which keeps the expressions among the children visit_parts
    // lists. Every piece is matched whole. The two slots drop a binary right operand or the window
    // partition keys.
    let walk = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/expr_walk.rs")?)?;
    let signature: syn::Signature = syn::parse_quote!(fn children(e: &Expr) -> Vec<&Expr>);
    let actual = function(&util, "", "children", &text(signature))?;
    let expected: Block = syn::parse_quote!({ e.children() });
    check(text(&actual) == text(expected), "syntax children")?;

    let signature: syn::Signature = syn::parse_quote!(fn children(&self) -> Vec<&Expr>);
    let actual = function(&walk, "Expr", "children", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out = Vec::new();
        let _ = self.visit_children_cf::<()>(&mut |child| {
            out.push(child);
            ControlFlow::Continue(())
        });
        out
    });
    check(text(&actual) == text(expected), "syntax children collector")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn visit_children_cf<'a, B>(
            &'a self,
            f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
        ) -> ControlFlow<B>
    );
    let actual = function(&walk, "Expr", "visit_children_cf", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        Part::Expr(self).visit_parts(&mut |p| match p {
            Part::Expr(e) => f(e),
            _ => ControlFlow::Continue(()),
        })
    });
    check(text(&actual) == text(expected), "syntax children entry")?;

    // A query among the children is another level: the filter above drops it.
    let mutated = parts::walkers(parts::SHARED, &["expr", "function", "order_by", "window"])?;
    parts::translated("syntax", &mutated, &["binary", "partition"])?;
    let right = parts::pick(&mutated, "binary", "trace r", "(trace r).take 0");
    let partition = parts::pick(
        &mutated,
        "partition",
        "parts.flatMap trace",
        "(parts.flatMap trace).take 0",
    );

    let signature: syn::Signature =
        syn::parse_quote!(fn visit_shallow(e: &Expr, f: &mut dyn FnMut(&Expr)));
    let actual = function(&util, "", "visit_shallow", &text(signature))?;
    let (self_call_src, self_call) = slot(
        &actual,
        quote!(f(e);),
        quote!(let _ = &f;),
        "c ::",
        "List.append ([c].take 0)",
    );
    let (in_query_src, in_query) = slot(
        &actual,
        quote!(go(expr, f),),
        quote!({
            let _ = expr;
        },),
        "trace e",
        "(trace e).take 0",
    );
    let expected: Block = syn::parse_quote!({
        fn go(e: &Expr, f: &mut dyn FnMut(&Expr)) {
            #self_call_src
            match e {
                Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => {}
                Expr::InSubquery { expr, .. } => #in_query_src
                Expr::LikeQuantified { expr, patterns, .. } => {
                    go(expr, f);
                    match patterns {
                        LikePatterns::List(list) => list.iter().for_each(|x| go(x, f)),
                        LikePatterns::Unnest(x) => go(x, f),
                        LikePatterns::Subquery(_) => {}
                    }
                }
                other => {
                    for child in other.children() {
                        go(child, f);
                    }
                }
            }
        }
        go(e, f);
    });
    check(text(&actual) == text(expected), "syntax visit_shallow")?;

    let signature: syn::Signature = syn::parse_quote!(fn contains_aggregate(e: &Expr) -> bool);
    let actual = function(&util, "", "contains_aggregate", &text(signature))?;
    let (agg_src, agg) = slot(
        &actual,
        quote!(is_aggregate_call(f)),
        quote!(!is_aggregate_call(f)),
        "FilterRule.aggregate c",
        "!FilterRule.aggregate c",
    );
    let expected: Block = syn::parse_quote!({
        let mut found = false;
        visit_shallow(e, &mut |x| {
            if let Expr::Function(f) = x {
                if #agg_src {
                    found = true;
                }
            }
        });
        found
    });
    check(text(&actual) == text(expected), "syntax contains_aggregate")?;

    let signature: syn::Signature = syn::parse_quote!(fn contains_window(e: &Expr) -> bool);
    let actual = function(&util, "", "contains_window", &text(signature))?;
    let (over_src, over) = slot(
        &actual,
        quote!(f.over.is_some()),
        quote!(f.over.is_none()),
        "c.over",
        "!c.over",
    );
    let expected: Block = syn::parse_quote!({
        let mut found = false;
        visit_shallow(e, &mut |x| {
            if let Expr::Function(f) = x {
                if #over_src {
                    found = true;
                }
            }
        });
        found
    });
    check(text(&actual) == text(expected), "syntax contains_window")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn select(&self, s: &Select, env: &Env) -> R<Relation>);
    let actual = function(&eval, "Evaluator < '_ >", "select", &text(signature))?;
    let (group_src, group) = slot(
        &actual,
        quote!(s.group_by.is_some()),
        quote!(s.group_by.is_none()),
        "m.groupBy",
        "!m.groupBy",
    );
    let aggregate: syn::Stmt = syn::parse_quote!(
        let aggregated = #group_src
            || s.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)))
            || s.having.as_ref().is_some_and(crate::util::contains_aggregate);
    );
    check(
        actual
            .stmts
            .iter()
            .filter(|stmt| text(stmt) == text(&aggregate))
            .count()
            == 1,
        "syntax aggregate switch",
    )?;
    println!(
        r#"import ClosedSyntaxInput

/- Generated by --closed-syntax. Use ASCII identifiers, plain stars
   and the Expr fragment. Model the aggregate branch after HAVING
   exclusion. Scalar and IN subquery bodies stay at their own level. -/
namespace ClosedSyntax
open ClosedTypes ClosedUnion

def implicitLabel : Expr → Option String
  | .ident n => some n
  | .path ns => {last}
  | .field _ n => some n
  | .nested e => {nested}
  | _ => none

def outputLabel : Output → Option String
  | .expr (some n) _ => {alias}
  | .expr none e => implicitLabel e
  | .star => none

def lower (s : String) := {fold}

def trace : Expr → FilterRule.Calls
  | .lit _ | .ident _ | .path _ | .sub _ => []
  | .nested e | .field e _ | .minus e | .neg e | .isNull e _ => trace e
  | .inQuery e _ => {in_query}
  | .binary l _ r => trace l ++ {right}
  | .call c args having order limit parts keys =>
    {self_call} (args.flatMap trace ++ having.flatMap trace ++ order.flatMap trace ++
      limit.flatMap trace ++ {partition} ++ keys.flatMap trace)

def hasAggregate (e : Expr) := (trace e).any fun c => {agg}
def hasWindow (e : Expr) := (trace e).any fun c => {over}

def grouped (m : Modifiers) (items : List Output) :=
  {group} || items.any (fun i => match i with
    | .expr _ e => hasAggregate e
    | .star => false)

end ClosedSyntax"#
    );
    Ok(())
}
