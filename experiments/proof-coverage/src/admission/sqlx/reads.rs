//! Project the last Input::new decision over the parser's table visits.
//! Visitor paths and ObjectName.parts() are inputs. Derive CTE visibility
//! from the enclosing WITH clauses instead of accepting the callback flag.
use super::{check, function, text, Result, OWNER};
use quote::quote;
use std::fs;
use syn::{Expr, File, Stmt};

fn visibility(ast: &File) -> Result<&'static str> {
    let query = function(
        ast,
        "",
        "visit_query_tables_mut",
        &text(quote!(
            fn visit_query_tables_mut(
                query: &mut Query, scopes: &mut Vec<Vec<String> >,
                f: &mut dyn FnMut(&mut TableFactor, bool),
            )
        )),
    )?;
    // Pin the push/pop boundaries. ORDER BY, LIMIT and pipe traversal are
    // deliberately outside the projection, as is the body traversal.
    let [push, body, _, _, _, pop] = query.stmts.as_slice() else {
        return Err("unsupported query traversal".into());
    };
    for (condition, lean) in [
        (quote!(with.recursive), "f.recursive"),
        (quote!(!with.recursive), "!f.recursive"),
    ] {
        let expected: syn::Block = syn::parse_quote!({
            let pushed = if let Some(with) = &mut query.with {
                let names: Vec<String> = with.ctes.iter().map(|c| c.name.value.clone()).collect();
                for index in 0..with.ctes.len() {
                    let visible = if #condition { names.clone() } else { names[..index].to_vec() };
                    scopes.push(visible);
                    visit_query_tables_mut(&mut with.ctes[index].query, scopes, f);
                    scopes.pop();
                }
                scopes.push(names);
                true
            } else { false };
            visit_set_expr_tables_mut(&mut query.body, scopes, f);
            if pushed { scopes.pop(); }
        });
        if text(quote!({#push #body #pop})) == text(expected) {
            return Ok(lean);
        }
    }
    Err("unsupported query scope".into())
}

fn binding(ast: &File) -> Result<(&'static str, &'static str)> {
    let factor = function(
        ast,
        "",
        "visit_factor_tables_mut",
        &text(quote!(
            fn visit_factor_tables_mut(
                factor: &mut TableFactor, scopes: &mut Vec<Vec<String> >,
                f: &mut dyn FnMut(&mut TableFactor, bool),
            )
        )),
    )?;
    let [Stmt::Expr(Expr::Match(m), None)] = factor.stmts.as_slice() else {
        return Err("unsupported table visitor".into());
    };
    check(
        m.attrs.is_empty()
            && text(&m.expr) == "factor"
            && m.arms.first().is_some_and(|arm| {
                text(arm)
                    == text(quote!(
                        TableFactor::Table { name, system_time, sample, .. } => {
                            if let Some(time) = system_time {
                                visit_expr_tables_mut(time, scopes, f);
                            }
                            if let Some(sample) = sample {
                                visit_expr_tables_mut(&mut sample.size, scopes, f);
                            }
                            let is_cte = bound(scopes, &name.table_name());
                            f(factor, is_cte);
                        }
                    ))
            }),
        "table callback",
    )?;
    let table = function(
        ast,
        "ObjectName",
        "table_name",
        &text(quote!(
            fn table_name(&self) -> TableName
        )),
    )?;
    let dotted = function(
        ast,
        "ObjectName",
        "dotted",
        &text(quote!(
            fn dotted(&self) -> String
        )),
    )?;
    check(
        text(table) == text(quote!({ TableName::from_parts(self.parts()) }))
            && text(dotted) == text(quote!({ self.parts().join(".") })),
        "object paths",
    )?;
    let bound = function(
        ast,
        "",
        "bound",
        &text(quote!(
            fn bound(scopes: &[Vec<String>], name: &TableName) -> bool
        )),
    )?;
    // TableName::from_parts is checked by --schema. The second pop
    // supplies the dataset and any remaining prefix supplies the project.
    for (qual, test) in [
        (
            quote!(name.project.is_none() && name.dataset.is_none()),
            "parts.length ≤ 1",
        ),
        (quote!(name.project.is_none()), "parts.length ≤ 2"),
    ] {
        for (same, eq) in [
            (
                quote!(n.eq_ignore_ascii_case(&name.name)),
                r#"n.toLower == (parts.getLast?.getD "").toLower"#,
            ),
            (quote!(n == &name.name), r#"n == (parts.getLast?.getD "")"#),
        ] {
            if text(&bound)
                == text(quote!({
                    #qual && scopes.iter().any(|scope| scope.iter().any(|n| #same))
                }))
            {
                return Ok((test, eq));
            }
        }
    }
    Err("unsupported CTE binding".into())
}

fn counter(sqlx: &File) -> Result<(&'static str, u64)> {
    let reads = function(
        sqlx,
        "",
        "physical_reads",
        &text(quote!(
            fn physical_reads(sql: &str) -> BTreeMap<String, usize>
        )),
    )?;
    // Read the actual increment, then require the complete statement
    // shape so no additional counter update or control flow is erased.
    #[derive(Default)]
    struct Literals(Vec<syn::LitInt>);
    impl syn::visit::Visit<'_> for Literals {
        fn visit_lit_int(&mut self, value: &syn::LitInt) {
            self.0.push(value.clone());
        }
    }
    let mut literals = Literals::default();
    syn::visit::Visit::visit_block(&mut literals, &reads);
    let [increment] = literals.0.as_slice() else {
        return Err("expected one physical read increment".into());
    };
    for (guard, condition) in [
        (quote!(!cte), "!localName parts v.frames"),
        (quote!(cte), "localName parts v.frames"),
    ] {
        let expected: syn::Block = syn::parse_quote!({
            let mut reads = BTreeMap::new();
            if let Ok(mut statements) = kumosql_sql::parse_statements_extended(sql) {
                for statement in &mut statements {
                    statement.visit_tables_mut(&mut |factor, cte| {
                        if let kumosql_sql::ast::TableFactor::Table { name, .. } = factor {
                            if #guard {
                                *reads.entry(name.dotted()).or_default() += #increment;
                            }
                        }
                    });
                }
            }
            reads
        });
        if text(&reads) == text(expected) {
            return Ok((condition, increment.base10_parse()?));
        }
    }
    Err("unsupported physical read loop".into())
}

fn decision(e: &Expr) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => decision(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", decision(&u.expr)?))
        }
        Expr::Binary(b)
            if b.attrs.is_empty()
                && matches!(
                    b.op,
                    syn::BinOp::And(_) | syn::BinOp::Or(_) | syn::BinOp::Eq(_) | syn::BinOp::Ne(_)
                ) =>
        {
            Ok(format!(
                "({} {} {})",
                decision(&b.left)?,
                text(b.op),
                decision(&b.right)?
            ))
        }
        _ => Ok(match text(e).as_str() {
            "input . interpolated ()" => "(interpolated p)",
            "input . dynamic" => "p.dynamic",
            "input . targets . contains_key (key)" => "(p.targets.lookup k).isSome",
            "kumosql_sql :: sqlx :: is_table_reference (original)" => "(literalTable original)",
            "tables . get (key) . copied () . unwrap_or_default ()" => "(reads ts k)",
            "input . sql . matches (key) . count ()" => "(count k)",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported physical read expression {}", text(e)).into()),
        }
        .into()),
    }
}

fn dynamic(sqlx: &File) -> Result<(String, String)> {
    let new = function(
        sqlx,
        OWNER,
        "new",
        &text(quote!(
            fn new(original: &'a str) -> Result<Self, String>
        )),
    )?;
    let [.., Stmt::Expr(Expr::If(branch), None), last] = new.stmts.as_slice() else {
        return Err("missing dynamic guard".into());
    };
    let [_, Stmt::Expr(Expr::Assign(set), _)] = branch.then_branch.stmts.as_slice() else {
        return Err("missing dynamic assignment".into());
    };
    let Expr::MethodCall(any) = &*set.right else {
        return Err("missing any".into());
    };
    let Some(Expr::Closure(c)) = any.args.first() else {
        return Err("missing predicate".into());
    };
    let Expr::Block(b) = &*c.body else {
        return Err("missing predicate block".into());
    };
    let [Stmt::Expr(test, None)] = b.block.stmts.as_slice() else {
        return Err("missing predicate expression".into());
    };
    let guard = &branch.cond;
    let expected: syn::Block = syn::parse_quote!({
        if #guard {
            let tables = physical_reads(&input.sql);
            input.dynamic = input.names.iter().any(|(key, original)| { #test });
        }
        Ok(input)
    });
    check(
        text(quote!({#branch #last})) == text(expected),
        "final SQLX read test",
    )?;
    Ok((decision(guard)?, decision(test)?))
}

pub fn run() -> Result<()> {
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let sqlx = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/sqlx.rs")?)?;
    let recursive = visibility(&ast)?;
    let (qualifier, matches) = binding(&ast)?;
    let (physical, increment) = counter(&sqlx)?;
    let (guard, predicate) = dynamic(&sqlx)?;
    println!(
        r#"import ReadInput

/- Generated by --physical-reads from ast.rs and prover/sqlx.rs. -/
namespace PhysicalRead
open RustSqlx

def visible (f : Frame) :=
  match f.index with
  | none => f.names
  | some i => if {recursive} then f.names else f.names.take i

def localName (parts : List String) (frames : List Frame) : Bool :=
  {qualifier} && frames.any fun f =>
    (visible f).any fun n => {matches}

def bump (acc : String → Nat) (v : Visit) :=
  match v.table with
  | none => acc
  | some parts =>
    if {physical} then
      fun q => if q = BoundSchema.joinDots parts then acc q + {increment} else acc q
    else acc

def reads (trace : Trace) : String → Nat :=
  ((trace.getD []).flatten).foldl bump (fun _ => 0)

def assessDynamic (p : Prepared) (ts : Trace) (count : String → Nat)
    (literalTable : String → Bool) :=
  if {guard} then
    p.names.any fun (k,original) =>
      {predicate}
  else p.dynamic

end PhysicalRead"#
    );
    Ok(())
}
