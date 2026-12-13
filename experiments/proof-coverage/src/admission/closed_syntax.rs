//! Project label selection and shallow function traversal. The closed
//! union translator separately matches the rest of Evaluator::select.
use super::{check, function, slot, text, Result};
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

    let signature: syn::Signature = syn::parse_quote!(fn children(e: &Expr) -> Vec<&Expr>);
    let actual = function(&util, "", "children", &text(signature))?;
    let (right_src, right) = slot(
        &actual,
        quote!(out.push(right);),
        quote!(out.extend([right].into_iter().take(0));),
        "trace r",
        "(trace r).take 0",
    );
    let (partition_src, partition) = slot(
        &actual,
        quote!(out.extend(spec.partition_by.iter());),
        quote!(out.extend(spec.partition_by.iter().take(0));),
        "parts.flatMap trace",
        "(parts.flatMap trace).take 0",
    );
    let expected: Block = syn::parse_quote!({
        let mut out: Vec<&Expr> = Vec::new();
        match e {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Parameter(_)
            | Expr::Default
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => {}
            Expr::Literal(Literal::Interval(i)) => out.push(&i.value),
            Expr::Literal(_) => {}
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. } => out.push(expr),
            Expr::NamedArg { value, .. } => out.push(value),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                out.push(left);
                #right_src
            }
            Expr::InList { expr, list, .. } => {
                out.push(expr);
                out.extend(list.iter());
            }
            Expr::InSubquery { expr, .. } => out.push(expr),
            Expr::InUnnest { expr, array, .. } => {
                out.push(expr);
                out.push(array);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                out.push(expr);
                out.push(low);
                out.push(high);
            }
            Expr::Like { expr, pattern, .. } => {
                out.push(expr);
                out.push(pattern);
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                out.push(expr);
                match patterns {
                    LikePatterns::List(list) => out.extend(list.iter()),
                    LikePatterns::Unnest(x) => out.push(x),
                    LikePatterns::Subquery(_) => {}
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(o) = operand {
                    out.push(o);
                }
                for b in branches {
                    out.push(&b.condition);
                    out.push(&b.result);
                }
                if let Some(x) = else_result {
                    out.push(x);
                }
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                out.push(expr);
                out.extend(format.iter().map(|b| b.as_ref()));
                out.extend(time_zone.iter().map(|b| b.as_ref()));
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                out.push(part);
                out.push(expr);
                out.extend(time_zone.iter().map(|b| b.as_ref()));
            }
            Expr::Struct { fields, .. } => out.extend(fields.iter().map(|f| &f.expr)),
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => out.extend(items.iter()),
            Expr::Subscript { expr, index, .. } => {
                out.push(expr);
                out.push(index);
            }
            Expr::Function(func) => {
                for a in &func.args {
                    if let FunctionArg::Expr(x) = a {
                        out.push(x);
                    }
                }
                if let Some(h) = &func.having {
                    out.push(&h.expr);
                }
                out.extend(func.order_by.iter().map(|o| &o.expr));
                if let Some(l) = &func.limit {
                    out.push(l);
                }
                if let Some(WindowType::Spec(spec)) = &func.over {
                    #partition_src
                    out.extend(spec.order_by.iter().map(|o| &o.expr));
                }
            }
            Expr::ScalarWith { bindings, body } => {
                out.extend(bindings.iter().map(|(_, x)| x));
                out.push(body);
            }
            Expr::Lambda { body, .. } => out.push(body),
        }
        out
    });
    check(text(&actual) == text(expected), "syntax children")?;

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
                    for child in children(other) {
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
