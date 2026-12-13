//! Translate the complete closed expression checks on the normalized AST.
//! Reject unrecognized changes before emitting any Lean.
use super::{check, domain, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/closed.rs")?)?;
    domain(&file, "ClosedType", "Int64,Bool,String,Null")?;
    let signature: syn::Signature = syn::parse_quote!(fn closed_expr(e: &Expr) -> bool);
    let actual = function(&file, "", "closed_expr", &text(signature))?;
    let (both_src, both) = slot(
        &actual,
        quote!(closed_expr(left) && closed_expr(right)),
        quote!(closed_expr(left) && !closed_expr(right)),
        "closed r",
        "!closed r",
    );
    let expected: Block = syn::parse_quote!({
        match e {
            Expr::Nested(inner) => closed_expr(inner),
            Expr::Literal(Literal::Int(_) | Literal::Bool(_) | Literal::Null | Literal::String(_)) => {
                true
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
            Expr::UnaryOp {
                op: UnaryOperator::Minus | UnaryOperator::Not,
                expr,
            } => closed_expr(expr),
            Expr::IsNull { expr, .. } => closed_expr(expr),
            Expr::BinaryOp { left, op, right } => {
                matches!(
                    op,
                    BinaryOperator::Plus
                        | BinaryOperator::Minus
                        | BinaryOperator::Multiply
                        | BinaryOperator::Eq
                        | BinaryOperator::NotEq
                        | BinaryOperator::Lt
                        | BinaryOperator::LtEq
                        | BinaryOperator::Gt
                        | BinaryOperator::GtEq
                        | BinaryOperator::And
                        | BinaryOperator::Or
                ) && #both_src
            }
            _ => false,
        }
    });
    check(text(&actual) == text(expected), "closed closed_expr")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn unify_type(a: ClosedType, b: ClosedType) -> Option<ClosedType>);
    let actual = function(&file, "", "unify_type", &text(signature))?;
    let (eq_src, eq) = slot(&actual, quote!(x == y), quote!(x != y), "==", "!=");
    let expected: Block = syn::parse_quote!({
        match (a, b) {
            (ClosedType::Null, t) | (t, ClosedType::Null) => Some(t),
            (x, y) if #eq_src => Some(x),
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "closed unify_type")?;

    let signature: syn::Signature = syn::parse_quote!(fn resolve_column(parts: &[String], sources: &[SourceScope]) -> Option<ClosedType>);
    let actual = function(&file, "", "resolve_column", &text(signature))?;
    let (alias_src, alias) = slot(
        &actual,
        quote!(s.alias.as_deref() == Some(alias.as_str())),
        quote!(s.alias.as_deref() != Some(alias.as_str())),
        "==",
        "!=",
    );
    let (unique_src, unique) = slot(
        &actual,
        quote!([t] => Some(*t),),
        quote!([t, ..] => Some(*t),),
        "[t]",
        "(t :: _)",
    );
    let expected: Block = syn::parse_quote!({
        match parts {
            [alias, col] => {
                let alias = alias.to_lowercase();
                let col = col.to_lowercase();
                let matching_sources: Vec<&SourceScope> = sources
                    .iter()
                    .filter(|s| #alias_src)
                    .collect();
                let [src] = matching_sources.as_slice() else {
                    return None;
                };
                let hits: Vec<ClosedType> = src
                    .columns
                    .iter()
                    .filter(|(c, _)| *c == col)
                    .map(|(_, t)| *t)
                    .collect();
                match hits.as_slice() {
                    [t] => Some(*t),
                    _ => None,
                }
            }
            [col] => {
                let col = col.to_lowercase();
                let mut hits = Vec::new();
                for src in sources {
                    for (c, t) in &src.columns {
                        if *c == col {
                            hits.push(*t);
                        }
                    }
                }
                match hits.as_slice() {
                    #unique_src
                    _ => None,
                }
            }
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "closed resolve_column")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn infer_expr(e: &Expr, sources: &[SourceScope]) -> Option<ClosedType>);
    let actual = function(&file, "", "infer_expr", &text(signature))?;
    let (string_src, string) = slot(
        &actual,
        quote!(Expr::Literal(Literal::String(_)) => Some(ClosedType::String)),
        quote!(Expr::Literal(Literal::String(_)) => Some(ClosedType::Int64)),
        ".str",
        ".int",
    );
    let (math_src, math) = slot(
        &actual,
        quote!(
            matches!(lt, ClosedType::Int64 | ClosedType::Null)
                && matches!(rt, ClosedType::Int64 | ClosedType::Null)
        ),
        quote!(
            matches!(lt, ClosedType::Int64 | ClosedType::Null)
                || matches!(rt, ClosedType::Int64 | ClosedType::Null)
        ),
        "&&",
        "||",
    );
    let (logic_src, logic) = slot(
        &actual,
        quote!(
            matches!(lt, ClosedType::Bool | ClosedType::Null)
                && matches!(rt, ClosedType::Bool | ClosedType::Null)
        ),
        quote!(
            matches!(lt, ClosedType::Bool | ClosedType::Null)
                || matches!(rt, ClosedType::Bool | ClosedType::Null)
        ),
        "&&",
        "||",
    );
    let (comparison_src, comparison) = slot(
        &actual,
        quote!(unify_type(lt, rt).map(|_| ClosedType::Bool)),
        quote!(unify_type(lt, rt).map(|_| ClosedType::Int64)),
        ".bool",
        ".int",
    );
    let (null_test_src, null_test) = slot(
        &actual,
        quote!(Expr::IsNull { expr, .. } => {
            infer_expr(expr, sources)?;
            Some(ClosedType::Bool)
        }),
        quote!(Expr::IsNull { expr, .. } => {
            infer_expr(expr, sources)?;
            Some(ClosedType::String)
        }),
        ".bool",
        ".str",
    );
    let operand: proc_macro2::TokenStream = "infer_expr(expr, sources)?,".parse()?;
    let expected: Block = syn::parse_quote!({
        match e {
            Expr::Nested(inner) => infer_expr(inner, sources),
            Expr::Literal(Literal::Int(_)) => Some(ClosedType::Int64),
            Expr::Literal(Literal::Bool(_)) => Some(ClosedType::Bool),
            #string_src,
            Expr::Literal(Literal::Null) => Some(ClosedType::Null),
            Expr::Identifier(id) => resolve_column(std::slice::from_ref(&id.value), sources),
            Expr::CompoundIdentifier(parts) => {
                let names: Vec<String> = parts.iter().map(|i| i.value.clone()).collect();
                resolve_column(&names, sources)
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => matches!(
                #operand
                ClosedType::Int64 | ClosedType::Null
            )
            .then_some(ClosedType::Int64),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => matches!(
                #operand
                ClosedType::Bool | ClosedType::Null
            )
            .then_some(ClosedType::Bool),
            #null_test_src
            Expr::BinaryOp { left, op, right } => {
                let lt = infer_expr(left, sources)?;
                let rt = infer_expr(right, sources)?;
                match op {
                    BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply => {
                        (#math_src)
                        .then_some(ClosedType::Int64)
                    }
                    BinaryOperator::And | BinaryOperator::Or => {
                        (#logic_src)
                        .then_some(ClosedType::Bool)
                    }
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq => #comparison_src,
                    _ => None,
                }
            }
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "closed infer_expr")?;

    println!(
        r#"import ClosedTypeInput

/- Generated by --closed-types from closed.rs. Predicate and inference
   walk the same projected expression independently. -/
namespace ClosedTypes
open ClosedKeys

def closed : Term → Bool
  | .lit _ | .col _ => true
  | .nested e | .minus e | .neg e | .isNull e _ => closed e
  | .binary _ .other _ => false
  | .binary l _ r => closed l && {both}
  | .reject => false

def unify (a b : Ty) : Option Ty :=
  match a, b with
  | .null, t | t, .null => some t
  | x, y => if x {eq} y then some x else none

def hits (src : Source) (col : String) :=
  (src.columns.filter fun p => p.1 == col).map Prod.snd

def resolve (sources : List Source) : List String → Option Ty
  | [alias, col] => do
    let [src] ← some (sources.filter fun s => s.qualifier {alias} some alias) | none
    let [t] ← some (hits src col) | none
    some t
  | [col] => do
    let {unique} ← some (sources.flatMap fun s => hits s col) | none
    some t
  | _ => none

def unaryType (target t : Ty) : Option Ty :=
  if t == target || t == .null then some target else none

def binaryType (op : Binary) (l r : Ty) : Option Ty :=
  match op with
  | .math _ =>
    if (l == .int || l == .null) {math} (r == .int || r == .null) then some .int else none
  | .logic _ =>
    if (l == .bool || l == .null) {logic} (r == .bool || r == .null) then some .bool else none
  | .rel _ => (unify l r).map fun _ => {comparison}
  | .other => none

def infer (sources : List Source) : Term → Option Ty
  | .nested e => infer sources e
  | .lit (.int _) => some .int
  | .lit (.bool _) => some .bool
  | .lit (.str _) => some {string}
  | .lit .null => some .null
  | .col parts => resolve sources parts
  | .minus e => (infer sources e).bind (unaryType .int)
  | .neg e => (infer sources e).bind (unaryType .bool)
  | .isNull e _ => (infer sources e).map fun _ => {null_test}
  | .binary l op r => do
    let lt ← infer sources l
    let rt ← infer sources r
    binaryType op lt rt
  | .reject => none

end ClosedTypes"#
    );
    Ok(())
}
