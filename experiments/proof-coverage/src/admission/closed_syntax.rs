//! Project label selection and shallow function traversal. The closed
//! union translator separately matches the rest of Evaluator::select.
use super::{check, function, slot, text, Result};
use proc_macro2::TokenStream;
use quote::quote;
use std::fs;
use syn::{Block, Item};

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
    // collects visit_children_cf, which expands one macro body and four helpers. Every piece is
    // matched whole. The two slots drop a binary right operand or the window partition keys.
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
    let expected: Block =
        syn::parse_quote!({ visit_expr_children_body!(self, f, visit_function_exprs_cf,) });
    check(text(&actual) == text(expected), "syntax children entry")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn visit_order_by_cf<'a, B>(
            order: &'a OrderByExpr,
            f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
        ) -> ControlFlow<B>
    );
    let actual = function(&walk, "", "visit_order_by_cf", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        f(&order.expr)?;
        if let Some(collate) = &order.collate {
            f(collate)?;
        }
        ControlFlow::Continue(())
    });
    check(text(&actual) == text(expected), "syntax order by children")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn visit_frame_bound_cf<'a, B>(
            bound: &'a FrameBound,
            f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
        ) -> ControlFlow<B>
    );
    let actual = function(&walk, "", "visit_frame_bound_cf", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        match bound {
            FrameBound::Preceding(e) | FrameBound::Following(e) => f(e),
            FrameBound::UnboundedPreceding
            | FrameBound::CurrentRow
            | FrameBound::UnboundedFollowing => ControlFlow::Continue(()),
        }
    });
    check(text(&actual) == text(expected), "syntax frame children")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn visit_window_spec_exprs_cf<'a, B>(
            spec: &'a WindowSpec,
            f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
        ) -> ControlFlow<B>
    );
    let actual = function(&walk, "", "visit_window_spec_exprs_cf", &text(signature))?;
    let (partition_src, partition) = slot(
        &actual,
        quote!(for e in &spec.partition_by {
            f(e)?;
        }),
        quote!(for e in spec.partition_by.iter().take(0) {
            f(e)?;
        }),
        "parts.flatMap trace",
        "(parts.flatMap trace).take 0",
    );
    let expected: Block = syn::parse_quote!({
        #partition_src
        for o in &spec.order_by {
            visit_order_by_cf(o, f)?;
        }
        if let Some(frame) = &spec.frame {
            visit_frame_bound_cf(&frame.start, f)?;
            if let Some(end) = &frame.end {
                visit_frame_bound_cf(end, f)?;
            }
        }
        ControlFlow::Continue(())
    });
    check(text(&actual) == text(expected), "syntax window children")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn visit_function_exprs_cf<'a, B>(
            func: &'a Function,
            f: &mut impl FnMut(&'a Expr) -> ControlFlow<B>,
        ) -> ControlFlow<B>
    );
    let actual = function(&walk, "", "visit_function_exprs_cf", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        for arg in &func.args {
            if let FunctionArg::Expr(e) = arg {
                f(e)?;
            }
        }
        if let Some(h) = &func.having {
            f(&h.expr)?;
        }
        for o in &func.order_by {
            visit_order_by_cf(o, f)?;
        }
        if let Some(l) = &func.limit {
            f(l)?;
        }
        if let Some(WindowType::Spec(spec)) = &func.over {
            visit_window_spec_exprs_cf(spec, f)?;
        }
        ControlFlow::Continue(())
    });
    check(text(&actual) == text(expected), "syntax function children")?;

    // The macro body is not Rust until expanded: compare its token text.
    let macros: Vec<_> = walk
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Macro(m)
                if m.mac.path.is_ident("macro_rules")
                    && m.ident
                        .as_ref()
                        .is_some_and(|n| n == "visit_expr_children_body") =>
            {
                Some(m)
            }
            _ => None,
        })
        .collect();
    let [mac] = macros.as_slice() else {
        return Err("missing or ambiguous visit_expr_children_body".into());
    };
    let tokens = |s: &str| s.parse::<TokenStream>().map(|t| t.to_string());
    let actual = mac.mac.tokens.to_string();
    let mutated = "{ let _ = right; ControlFlow::Continue(()) }";
    let (right_text, right) = if actual.contains(&tokens(mutated)?) {
        (mutated, "(trace r).take 0")
    } else {
        ("$f(right)", "trace r")
    };
    check(
        mac.attrs.is_empty() && tokens(&CHILDREN_MACRO.replace("@RIGHT@", right_text))? == actual,
        "syntax children macro",
    )?;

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

const CHILDREN_MACRO: &str = r####"
    ($self:expr, $f:expr, $visit_fn:ident, $($mut_kw:tt)?) => {
        match $self {
            Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Parameter(_)
            | Expr::Default
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_) => ControlFlow::Continue(()),
            Expr::Literal(Literal::Interval(i)) => $f(& $($mut_kw)? i.value),
            Expr::Literal(_) => ControlFlow::Continue(()),
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Nested(expr)
            | Expr::FieldAccess { expr, .. }
            | Expr::InSubquery { expr, .. } => $f(expr),
            Expr::NamedArg { value, .. } => $f(value),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                $f(left)?;
                @RIGHT@
            }
            Expr::InList { expr, list, .. } => {
                $f(expr)?;
                for item in list {
                    $f(item)?;
                }
                ControlFlow::Continue(())
            }
            Expr::InUnnest { expr, array, .. } => {
                $f(expr)?;
                $f(array)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                $f(expr)?;
                $f(low)?;
                $f(high)
            }
            Expr::Like { expr, pattern, .. } => {
                $f(expr)?;
                $f(pattern)
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                $f(expr)?;
                match patterns {
                    LikePatterns::List(list) => {
                        for item in list {
                            $f(item)?;
                        }
                        ControlFlow::Continue(())
                    }
                    LikePatterns::Unnest(e) => $f(e),
                    LikePatterns::Subquery(_) => ControlFlow::Continue(()),
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(e) = operand {
                    $f(e)?;
                }
                for b in branches {
                    $f(& $($mut_kw)? b.condition)?;
                    $f(& $($mut_kw)? b.result)?;
                }
                if let Some(e) = else_result {
                    $f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Cast {
                expr,
                format,
                time_zone,
                ..
            } => {
                $f(expr)?;
                if let Some(e) = format {
                    $f(e)?;
                }
                if let Some(e) = time_zone {
                    $f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                $f(part)?;
                $f(expr)?;
                if let Some(e) = time_zone {
                    $f(e)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Struct { fields, .. } => {
                for field in fields {
                    $f(& $($mut_kw)? field.expr)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Tuple(items)
            | Expr::Array {
                elements: items, ..
            } => {
                for item in items {
                    $f(item)?;
                }
                ControlFlow::Continue(())
            }
            Expr::Subscript { expr, index, .. } => {
                $f(expr)?;
                $f(index)
            }
            Expr::Function(func) => $visit_fn(func, $f),
            Expr::ScalarWith { bindings, body } => {
                for (_, e) in bindings {
                    $f(e)?;
                }
                $f(body)
            }
            Expr::Lambda { body, .. } => $f(body),
        }
    };
"####;
