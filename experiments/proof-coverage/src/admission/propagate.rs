//! Projection of `Canon::propagate_constants`, the second-pass rule that reads
//! a column fixed by a WHERE equality as its constant in the select list
//! (VP-03.O5). The rule and its helpers `Canon::exact_column`, `int_value`,
//! `int_expr`, `split_conjuncts`, `Expr::split_conjuncts` and `Expr::unnested`
//! are matched token for token. Translated
//! slots: the shape guard, the aggregate test of a select item, the operator
//! and the `negated` flag of the conjunct patterns, and the declared-type
//! test. Every other change fails closed. Expressions, the walk that replaces
//! them, the schema lookup and evaluation are parameters.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Block, Expr, File, Local, Pat, Stmt};

fn source(path: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(path)?)?)
}

fn unsupported(part: &str, x: impl quote::ToTokens) -> Box<dyn std::error::Error> {
    format!("unsupported Rust in {part} {}", text(x)).into()
}

fn lower_camel(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A Boolean over what the rule reads of the select, of a select item and of
/// a fact.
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
        Expr::MethodCall(m)
            if m.attrs.is_empty()
                && m.turbofish.is_none()
                && m.method == "ends_with"
                && text(&m.receiver) == "fact"
                && m.args.len() == 1 =>
        {
            // exact_column writes "{key}.{column} holds {t} values (declared type)" with t one
            // of three type names without spaces, so this suffix holds exactly when t is ty.
            let Expr::Lit(syn::ExprLit {
                attrs,
                lit: syn::Lit::Str(s),
            }) = &m.args[0]
            else {
                return Err(unsupported("propagate_constants fact test", e));
            };
            let value = s.value();
            let ty = value
                .strip_prefix(" holds ")
                .and_then(|t| t.strip_suffix(" values (declared type)"))
                .filter(|t| {
                    !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
                .ok_or_else(|| unsupported("propagate_constants fact test", e))?;
            check(attrs.is_empty(), "propagate_constants fact test")?;
            Ok(format!("(ty == \"{ty}\")"))
        }
        _ => Ok(match text(e).as_str() {
            "s . group_by . is_some ()" => "s.groupBySome",
            "s . having . is_some ()" => "s.havingSome",
            "s . qualify . is_some ()" => "s.qualifySome",
            "s . window . is_empty ()" => "s.windowEmpty",
            "s . select_as . is_some ()" => "s.selectAsSome",
            "contains_aggregate (expr)" => "agg e",
            "contains_window (expr)" => "win e",
            "true" => "true",
            "false" => "false",
            _ => return Err(unsupported("propagate_constants guard", e)),
        }
        .into()),
    }
}

/// `BinaryOperator::X` in a pattern, as the Lean constructor `.x`.
fn operator(p: &syn::Path) -> Result<String> {
    let segments: Vec<String> = p.segments.iter().map(|s| s.ident.to_string()).collect();
    match segments.as_slice() {
        [owner, v]
            if owner == "BinaryOperator" && p.segments.iter().all(|s| s.arguments.is_empty()) =>
        {
            Ok(format!(".{}", lower_camel(v)))
        }
        _ => Err(unsupported("propagate_constants operator", p)),
    }
}

#[rustfmt::skip]
fn propagate_template(
    shape: &Expr,
    item: &Expr,
    op: &syn::Path,
    negated: &syn::LitBool,
    typed: &Expr,
) -> Block {
    syn::parse_quote!({
        if #shape {
            return;
        }
        let Some(w) = s.where_clause.clone() else {
            return;
        };
        let aggregated = s.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, .. } => #item,
            _ => true,
        });
        if aggregated {
            return;
        }
        let mut fixed: Vec<(Expr, Expr, String)> = Vec::new();
        for c in split_conjuncts(&w) {
            let (col, value) = match c.unnested() {
                Expr::BinaryOp {
                    left,
                    op: #op,
                    right,
                } => match (int_value(left), int_value(right)) {
                    (None, Some(v)) => ((**left).clone(), int_expr(v)),
                    (Some(v), None) => ((**right).clone(), int_expr(v)),
                    _ => continue,
                },
                Expr::IsNull {
                    expr,
                    negated: #negated,
                } => ((**expr).clone(), Expr::null()),
                _ => continue,
            };
            let Some(fact) = self.exact_column(&col) else {
                continue;
            };
            if #typed {
                continue;
            }
            fixed.push((col.unnested().clone(), value, fact));
        }
        if fixed.is_empty() {
            return;
        }
        let mut used = Vec::new();
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr_mut(expr, false, &mut |x| {
                    if let Some((_, value, fact)) = fixed.iter().find(|(c, _, _)| c == x) {
                        *x = value.clone();
                        used.push(fact.clone());
                    }
                });
            }
        }
        if !used.is_empty() {
            for fact in used {
                self.assume(fact);
            }
            self.step("columns fixed by the WHERE clause read as constants");
        }
    })
}

#[rustfmt::skip]
fn exact_column_template() -> syn::ItemFn {
    syn::parse_quote!(
        fn exact_column(&self, e: &Expr) -> Option<String> {
            let Expr::CompoundIdentifier(parts) = e.unnested() else {
                return None;
            };
            if parts.len() != 2 {
                return None;
            }
            let (key, table) = self.table_of(&parts[0].value)?;
            let column = parts[1].value.to_lowercase();
            match table.base_type_of(&column).as_deref() {
                Some(t @ ("INT64" | "NUMERIC" | "BIGNUMERIC")) => {
                    Some(format!("{key}.{column} holds {t} values (declared type)"))
                }
                _ => None,
            }
        }
    )
}

#[rustfmt::skip]
fn int_value_template() -> syn::ItemFn {
    syn::parse_quote!(
        pub(crate) fn int_value(e: &Expr) -> Option<i64> {
            match e.unnested() {
                Expr::Literal(Literal::Int(t)) => parse_int(t),
                Expr::UnaryOp {
                    op: UnaryOperator::Minus,
                    expr,
                } => match expr.unnested() {
                    Expr::Literal(Literal::Int(t)) => parse_int(t)?.checked_neg(),
                    _ => None,
                },
                _ => None,
            }
        }
    )
}

#[rustfmt::skip]
fn int_expr_template() -> syn::ItemFn {
    syn::parse_quote!(
        fn int_expr(v: i64) -> Expr {
            if v < 0 {
                match v.checked_neg() {
                    Some(abs) => Expr::UnaryOp {
                        op: UnaryOperator::Minus,
                        expr: Box::new(Expr::Literal(Literal::Int(abs.to_string()))),
                    },
                    None => Expr::Literal(Literal::Int(v.to_string())),
                }
            } else {
                Expr::Literal(Literal::Int(v.to_string()))
            }
        }
    )
}

/// `util::split_conjuncts` owns the conjuncts `Expr::split_conjuncts` finds,
/// which looks through parentheses with `Expr::unnested`.
#[rustfmt::skip]
fn split_conjuncts_template() -> syn::ItemFn {
    syn::parse_quote!(
        pub fn split_conjuncts(expr: &Expr) -> Vec<Expr> {
            expr.split_conjuncts().into_iter().cloned().collect()
        }
    )
}

#[rustfmt::skip]
fn expr_split_conjuncts_template() -> syn::ItemFn {
    syn::parse_quote!(
        pub fn split_conjuncts(&self) -> Vec<&Expr> {
            let mut out = Vec::new();
            fn go<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
                match e.unnested() {
                    Expr::BinaryOp {
                        left,
                        op: BinaryOperator::And,
                        right,
                    } => {
                        go(left, out);
                        go(right, out);
                    }
                    other => out.push(other),
                }
            }
            go(self, &mut out);
            out
        }
    )
}

#[rustfmt::skip]
fn unnested_template() -> syn::ItemFn {
    syn::parse_quote!(
        pub fn unnested(&self) -> &Expr {
            let mut expr = self;
            while let Expr::Nested(inner) = expr {
                expr = inner;
            }
            expr
        }
    )
}

fn matched(file: &File, owner: &str, template: syn::ItemFn) -> Result<()> {
    let name = template.sig.ident.to_string();
    let body = function(file, owner, &name, &text(&template.sig))?;
    check(text(body) == text(&template.block), &name)
}

fn condition(stmt: Option<&Stmt>, part: &str) -> Result<Expr> {
    match stmt {
        Some(Stmt::Expr(Expr::If(i), None)) if i.attrs.is_empty() => Ok((*i.cond).clone()),
        _ => Err(format!("unsupported Rust in {part}").into()),
    }
}

/// The slots of `propagate_constants`: the shape guard, the aggregate test
/// of an expression item, the equality operator, the `negated` flag and the
/// declared-type test.
fn slots(body: &Block) -> Result<(Expr, Expr, syn::Path, syn::LitBool, Expr)> {
    let part = "propagate_constants";
    let shape = condition(body.stmts.first(), part)?;
    let item = match body.stmts.get(2) {
        Some(Stmt::Local(Local {
            init: Some(init), ..
        })) => match &*init.expr {
            Expr::MethodCall(m) if m.args.len() == 1 => match &m.args[0] {
                Expr::Closure(c) => match &*c.body {
                    Expr::Match(arms) if !arms.arms.is_empty() => (*arms.arms[0].body).clone(),
                    _ => return Err(format!("unsupported Rust in {part}").into()),
                },
                _ => return Err(format!("unsupported Rust in {part}").into()),
            },
            _ => return Err(format!("unsupported Rust in {part}").into()),
        },
        _ => return Err(format!("unsupported Rust in {part}").into()),
    };
    let Some(Stmt::Expr(Expr::ForLoop(each), None)) = body.stmts.get(5) else {
        return Err(format!("unsupported Rust in {part}").into());
    };
    let arms = match each.body.stmts.first() {
        Some(Stmt::Local(Local {
            init: Some(init), ..
        })) => match &*init.expr {
            Expr::Match(m) if m.arms.len() == 3 => &m.arms,
            _ => return Err(format!("unsupported Rust in {part}").into()),
        },
        _ => return Err(format!("unsupported Rust in {part}").into()),
    };
    let field = |pat: &Pat, name: &str| -> Result<Pat> {
        let Pat::Struct(s) = pat else {
            return Err(format!("unsupported Rust in {part}").into());
        };
        s.fields
            .iter()
            .find(|f| text(&f.member) == name)
            .map(|f| (*f.pat).clone())
            .ok_or_else(|| format!("unsupported Rust in {part}").into())
    };
    let op = match field(&arms[0].pat, "op")? {
        Pat::Path(p) if p.attrs.is_empty() && p.qself.is_none() => p.path,
        _ => return Err(format!("unsupported Rust in {part}").into()),
    };
    let negated = match field(&arms[1].pat, "negated")? {
        Pat::Lit(syn::ExprLit {
            attrs,
            lit: syn::Lit::Bool(b),
        }) if attrs.is_empty() => b,
        _ => return Err(format!("unsupported Rust in {part}").into()),
    };
    let typed = condition(each.body.stmts.get(2), part)?;
    Ok((shape, item, op, negated, typed))
}

pub fn run() -> Result<()> {
    let canonical = source("crates/kumosql-prover/src/canonical.rs")?;
    let util = source("crates/kumosql-prover/src/util.rs")?;
    let ast = source("crates/kumosql-sql/src/ast.rs")?;
    super::domain(
        &ast,
        "BinaryOperator",
        "Or,And,Eq,NotEq,Lt,LtEq,Gt,GtEq,BitOr,BitXor,BitAnd,ShiftLeft,ShiftRight,Plus,Minus,Multiply,Divide,Concat",
    )?;
    let owner = "Canon < 'a >";
    matched(&canonical, owner, exact_column_template())?;
    matched(&canonical, "", int_value_template())?;
    matched(&canonical, "", int_expr_template())?;
    matched(&util, "", split_conjuncts_template())?;
    let walk = source("crates/kumosql-sql/src/expr_walk.rs")?;
    matched(&walk, "Expr", expr_split_conjuncts_template())?;
    matched(&ast, "Expr", unnested_template())?;
    let body = function(
        &canonical,
        owner,
        "propagate_constants",
        &text(quote!(fn propagate_constants(&mut self, s: &mut Select))),
    )?;
    let (shape, item, op, negated, typed) = slots(&body)?;
    check(
        text(&body) == text(propagate_template(&shape, &item, &op, &negated, &typed)),
        "propagate_constants",
    )?;
    let (shape, item, op, negated, typed) = (
        guard(&shape)?,
        guard(&item)?,
        operator(&op)?,
        negated.value,
        guard(&typed)?,
    );
    println!(
        r#"/- Generated with --propagate from crates/kumosql-prover/src/canonical.rs and
   crates/kumosql-prover/src/util.rs. Do not edit. -/
namespace RustPropagate

/-- `BinaryOperator`. -/
inductive Op where
  | or | and | eq | notEq | lt | ltEq | gt | gtEq | bitOr | bitXor | bitAnd
  | shiftLeft | shiftRight | plus | minus | multiply | divide | concat
  deriving DecidableEq

/-- What the conjunct match reads of `c.unnested()`: a binary operation with
    its operator and operands, `IS [NOT] NULL` with its operand and `negated`,
    or another expression. -/
inductive View (E : Type) where
  | binop (op : Op) (left right : E)
  | isNull (expr : E) (negated : Bool)
  | other

/-- What `propagate_constants` reads of a `Select`: its GROUP BY, HAVING,
    QUALIFY, WINDOW and SELECT AS clauses, its WHERE clause, and each item of
    its select list, the expression of a `SelectItem::Expr` or none for a
    wildcard. -/
structure Sel (E : Type) where
  groupBySome : Bool
  havingSome : Bool
  qualifySome : Bool
  windowEmpty : Bool
  selectAsSome : Bool
  where_ : Option E
  items : List (Option E)

set_option linter.unusedVariables false in
/-- The column a conjunct fixes, the value it reads and the fact of its
    declared type, as one pass of the loop over `split_conjuncts(&w)` pushes
    it to `fixed`. `view` reads `c.unnested()`, `unnested` is
    `Expr::unnested`, `intValue` is `int_value`, `intExpr` is `int_expr`,
    `nullE` is `Expr::null()`, and `exact col` is `exact_column(&col)`: the
    fact text and the declared type `t` it names. -/
def fixedOf {{E F : Type}} (view : E → View E) (unnested : E → E) (intValue : E → Option Int)
    (intExpr : Int → E) (nullE : E) (exact : E → Option (F × String)) (c : E) :
    Option (E × E × F) :=
  let found : Option (E × E) :=
    match view (unnested c) with
    | .binop {op} left right =>
      match intValue left, intValue right with
      | none, some v => some (left, intExpr v)
      | some v, none => some (right, intExpr v)
      | _, _ => none
    | .isNull expr {negated} => some (expr, nullE)
    | _ => none
  match found with
  | none => none
  | some (col, value) =>
    match exact col with
    | none => none
    | some (fact, ty) => if {typed} then none else some (unnested col, value, fact)

/-- The closure the walk applies to each expression `x`: the value and fact
    of the first fixed column equal to `x` under Rust's `==`. -/
def replace {{E F : Type}} [BEq E] (fixed : List (E × E × F)) (x : E) : Option (E × F) :=
  (fixed.find? fun p => p.1 == x).map fun p => (p.2.1, p.2.2)

set_option linter.unusedVariables false in
/-- `propagate_constants`: the new select list and the facts it assumes
    (`used`), or none when it leaves the select alone. `conjuncts` is
    `split_conjuncts`, `agg` and `win` are `contains_aggregate` and
    `contains_window`, and `walk f e` is `walk_expr_mut(e, false, ..)` with
    the closure that replaces `x` by `v` and pushes `fact` when
    `f x = some (v, fact)`: the new expression and the facts pushed. -/
def propagate {{E F : Type}} [BEq E] (view : E → View E) (unnested : E → E)
    (intValue : E → Option Int) (intExpr : Int → E) (nullE : E) (exact : E → Option (F × String))
    (conjuncts : E → List E) (agg win : E → Bool) (walk : (E → Option (E × F)) → E → E × List F)
    (s : Sel E) : Option (List (Option E) × List F) :=
  if {shape} then none else
  match s.where_ with
  | none => none
  | some w =>
    if s.items.any (fun i => match i with | some e => {item} | none => true) then none else
    let fixed := (conjuncts w).filterMap (fixedOf view unnested intValue intExpr nullE exact)
    if fixed.isEmpty then none else
    let walked := s.items.map fun i => i.map (walk (replace fixed))
    some (walked.map (·.map (·.1)), walked.flatMap fun x => (x.map (·.2)).getD [])

end RustPropagate"#
    );
    Ok(())
}
