//! SQLX after Input::new. Preserve ordered names, targets and exact source text.
//! Project bindings to the effective table lookup (including fallback to the
//! input if no clone was needed). Map equality uses canonical iteration order.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, File, Stmt};

const OWNER: &str = "Input < 'a >";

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
        _ => Ok(match text(e).as_str() {
            "l . blocks != r . blocks" => "(l.blocks != r.blocks)",
            "l . names != r . names" => "(l.names != r.names)",
            "l . dynamic" => "l.dynamic",
            "r . dynamic" => "r.dynamic",
            "left != right" => "(l.source != r.source)",
            "self . names . is_empty ()" => "i.names.isEmpty",
            "self . interpolated ()" => "(interpolated i)",
            "self . dynamic" => "i.dynamic",
            "self . blocks . is_empty ()" => "i.blocks.isEmpty",
            "tables . contains_key (key)" => "(tables key).isSome",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported SQLX guard {}", text(e)).into()),
        }
        .into()),
    }
}

fn predicate(file: &File, name: &str) -> Result<String> {
    let id = quote::format_ident!("{name}");
    let block = function(file, OWNER, name, &text(quote!(fn #id(&self) -> bool)))?;
    let [Stmt::Expr(e, None)] = block.stmts.as_slice() else {
        return Err("unsupported SQLX predicate".into());
    };
    guard(e)
}

fn pair(file: &File) -> Result<String> {
    let block = function(
        file,
        OWNER,
        "pair",
        &text(quote!(
            fn pair(left: &'a str, right: &'a str) -> Result<(Self, Self), String>
        )),
    )?;
    let [_, _, a, b, c, _] = block.stmts.as_slice() else {
        return Err("unsupported pair body".into());
    };
    fn condition(stmt: &Stmt) -> Result<&Expr> {
        let Stmt::Expr(Expr::If(i), None) = stmt else {
            return Err("missing pair guard".into());
        };
        Ok(&i.cond)
    }
    let (blocks, dynamic, names) = (condition(a)?, condition(b)?, condition(c)?);
    let expected: syn::Block = syn::parse_quote!({
        let l = Self::new(left)?;
        let r = Self::new(right)?;
        if #blocks {
            return Err(
                "the SQLX files differ outside their SQL (config, js, pre/post operations)".into(),
            );
        }
        if #dynamic {
            return Err(DYNAMIC.into());
        }
        if #names {
            return Err(
                "SQLX references differ; their compiled table identities are unknown".into(),
            );
        }
        Ok((l, r))
    });
    check(text(&block) == text(expected), "SQLX pair")?;
    Ok(format!(
        "if {} then false else\n  if {} then false else\n  if {} then false else true",
        guard(blocks)?,
        guard(dynamic)?,
        guard(names)?
    ))
}

fn bindings(file: &File) -> Result<String> {
    let block = function(
        file,
        OWNER,
        "bindings",
        &text(quote!(
            fn bindings<T: Clone>(&self, tables: &indexmap::IndexMap<String, T>,)
                -> Option<indexmap::IndexMap<String, T> >
        )),
    )?;
    let [_, Stmt::Expr(Expr::ForLoop(f), None), _] = block.stmts.as_slice() else {
        return Err("missing bindings loop".into());
    };
    let [Stmt::Expr(Expr::If(lookup), None)] = f.body.stmts.as_slice() else {
        return Err("missing target lookup".into());
    };
    let [Stmt::Expr(Expr::If(insert), None)] = lookup.then_branch.stmts.as_slice() else {
        return Err("missing insertion guard".into());
    };
    let cond = &insert.cond;
    let expected: syn::Block = syn::parse_quote!({
        let mut out = None;
        for (key, target) in &self.targets {
            if let Some(columns) = tables.get(target) {
                if #cond {
                    out.get_or_insert_with(|| tables.clone())
                        .insert(key.clone(), columns.clone());
                }
            }
        }
        out
    });
    check(text(&block) == text(expected), "SQLX bindings")?;
    guard(cond)
}

fn restore(file: &File) -> Result<String> {
    let block = function(
        file,
        OWNER,
        "restore",
        &text(quote!(
            fn restore(&self, mut text: String) -> String
        )),
    )?;
    let [Stmt::Expr(Expr::ForLoop(f), None), _] = block.stmts.as_slice() else {
        return Err("missing restoration loop".into());
    };
    let [Stmt::Expr(Expr::Assign(a), Some(_))] = f.body.stmts.as_slice() else {
        return Err("missing restoration assignment".into());
    };
    let rhs = &a.right;
    let expected: syn::Block = syn::parse_quote!({
        for (key, original) in &self.names {
            text = #rhs;
        }
        text
    });
    check(text(&block) == text(expected), "SQLX restore")?;
    fn replace(e: &Expr) -> Result<String> {
        if text(e) == "text" {
            return Ok("text".into());
        }
        let Expr::MethodCall(m) = e else {
            return Err("expected replace".into());
        };
        let key = m.args.first().ok_or("missing pattern")?;
        let call = &m.receiver;
        check(
            text(e) == text(quote!(#call.replace(#key, original))),
            "SQLX replace",
        )?;
        let pattern = if text(key) == text(quote!(&format!("`{key}`"))) {
            "(quoted key)"
        } else {
            check(text(key) == "key", "SQLX pattern")?;
            "key"
        };
        Ok(format!("({}.replace {pattern} original)", replace(call)?))
    }
    replace(rhs)
}

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/sqlx.rs")?)?;
    println!(
        r#"import SqlxInput

/- Generated from kumosql-prover/src/sqlx.rs with --sqlx. -/
namespace RustSqlx

def interpolated (i : Prepared) := {}

def staticQuery (i : Prepared) := {}

def pair (l r : Prepared) : Bool :=
  {}

def bindings {{α : Type}} (tables : Catalog α) (targets : Entries) : Catalog α :=
  targets.foldl (fun out (key, target) =>
    match tables target with
    | none => out
    | some columns =>
        if {} then
          fun k => if k = key then some columns else out k
        else out) tables

def restore (names : Entries) (input : String) : String :=
  names.foldl (fun text (key, original) =>
    {}) input

end RustSqlx"#,
        predicate(&file, "interpolated")?,
        predicate(&file, "static_query")?,
        pair(&file)?,
        bindings(&file)?,
        restore(&file)?
    );
    Ok(())
}
