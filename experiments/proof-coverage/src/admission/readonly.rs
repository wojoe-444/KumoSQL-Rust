//! Read-only gates. Both inputs start after parsing or lexing. Extract
//! the query field graph independently of the two visitor checks.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, File, Item, Stmt};

pub mod bounded;
mod graph;
mod lex;
pub mod warehouse;

fn condition(stmt: &Stmt) -> Result<&Expr> {
    let Stmt::Expr(Expr::If(i), None) = stmt else {
        return Err("missing validation guard".into());
    };
    Ok(&i.cond)
}

fn limit(e: &Expr) -> Result<&'static str> {
    let strict: Expr = syn::parse_quote!(sql.trim().is_empty() || sql.chars().count() > max_chars);
    let inclusive: Expr =
        syn::parse_quote!(sql.trim().is_empty() || sql.chars().count() >= max_chars);
    if text(e) == text(strict) {
        Ok("(!nonblank || decide (chars > limit))")
    } else if text(e) == text(inclusive) {
        Ok("(!nonblank || decide (chars ≥ limit))")
    } else {
        Err("unsupported length guard".into())
    }
}

fn detector(file: &File, name: &str) -> Result<&'static str> {
    let id = quote::format_ident!("{name}");
    let state = quote!(#[derive(Default)] struct #id {found: bool,});
    check(
        file.items
            .iter()
            .any(|item| matches!(item,Item::Struct(s) if text(s)==text(&state))),
        "initial visitor state",
    )?;
    let mut visitors = file.items.iter().filter_map(|item| match item {
        Item::Impl(i)
            if text(&i.self_ty) == name
                && i.trait_
                    .as_ref()
                    .is_some_and(|(_, path, _)| path.is_ident("Visitor")) =>
        {
            Some(i)
        }
        _ => None,
    });
    let v = visitors.next().ok_or("missing visitor")?;
    let [syn::ImplItem::Fn(m)] = v.items.as_slice() else {
        return Err("unexpected visitor".into());
    };
    let [guard] = m.block.stmts.as_slice() else {
        return Err("unexpected visit body".into());
    };
    let test = condition(guard)?;
    let expected: syn::ItemImpl = syn::parse_quote! {
        impl Visitor for #id {
            fn visit_statement(&mut self, statement: &Statement) {
                if #test {self.found = true;}
            }
        }
    };
    check(
        visitors.next().is_none() && text(v) == text(expected),
        "visit_statement",
    )?;
    if text(test) == text(quote!(!matches!(statement, Statement::Query(_)))) {
        Ok("(fun e => e != .query)")
    } else if text(test) == "false" {
        Ok("(fun _ => false)")
    } else {
        Err("unsupported visitor test".into())
    }
}

fn shape(file: &File) -> Result<()> {
    let body = function(
        file,
        "",
        "is_query_shaped",
        &text(quote!(fn is_query_shaped(query: &Query) -> bool)),
    )?;
    let expected: syn::Block = syn::parse_quote!({
        fn body(set: &SetExpr) -> bool {
            match set {
                SetExpr::Select(_) | SetExpr::From(_) => true,
                SetExpr::Query(q) => is_query_shaped(q),
                SetExpr::SetOperation { left, right, .. } => body(left) && body(right),
            }
        }
        body(&query.body)
            && query
                .with
                .as_ref()
                .is_none_or(|w| w.ctes.iter().all(|c| is_query_shaped(&c.query)))
    });
    check(text(body) == text(expected), "query shape")
}

fn validate(file: &File, ast: &File) -> Result<String> {
    shape(file)?;
    let detector_body = function(
        ast,
        "Statement",
        "contains_dml_or_ddl",
        &text(quote!(fn contains_dml_or_ddl(&self) -> bool)),
    )?;
    let detector_expected: syn::Block = syn::parse_quote!({
        let mut detector = DmlDetector::default();
        walk_statement(self, &mut detector);
        detector.found
    });
    check(
        text(detector_body) == text(detector_expected),
        "DML detector",
    )?;
    let block = function(
        file,
        "",
        "validate_readonly_query_with_max",
        &text(quote!(
            fn validate_readonly_query_with_max(sql: &str, max_chars: usize) -> Result<()>
        )),
    )?;
    let [size, _, _, _, _, _, _, reject, _] = block.stmts.as_slice() else {
        return Err("unexpected AST validation".into());
    };
    let size = condition(size)?;
    let reject = condition(reject)?;
    let expected: syn::Block = syn::parse_quote!({
        if #size {
            return Err(refuse());
        }
        let statements = parse_statements_strict(sql).map_err(|_| refuse())?;
        let [statement] = statements.as_slice() else {
            return Err(refuse());
        };
        let Statement::Query(query) = statement else {
            return Err(refuse());
        };
        if !is_query_shaped(query) {
            return Err(refuse());
        }
        let mut writes = Writes::default();
        walk_statement(statement, &mut writes);
        if #reject {
            return Err(refuse());
        }
        Ok(())
    });
    check(text(&block) == text(expected), "AST validation")?;
    let rejection = match text(reject).as_str() {
        "writes . found || statement . contains_dml_or_ddl ()" => "writes events || dml events",
        "writes . found" => "writes events",
        "statement . contains_dml_or_ddl ()" => "dml events",
        "writes . found && ! statement . contains_dml_or_ddl ()" => "writes events && !dml events",
        _ => return Err("unknown AST rejection".into()),
    };
    let size = limit(size)?;
    let visitor = detector(file, "Writes")?;
    let dml = detector(ast, "DmlDetector")?;
    Ok(format!(
        r#"def shaped : Shape → Bool
  | .select | .fromTable => true
  | .subquery q => shaped q
  | .combine l r | .withCte l r => shaped l && shaped r

def writes (events : List Tag) := events.any {visitor}
def dml (events : List Tag) := events.any {dml}

def validate (chars limit : Nat) (nonblank : Bool) (parsed : Option (List Root)) : Bool :=
  if {size} then false else
  match parsed with
  | some [.query shape events] =>
    if !shaped shape then false else
    if {rejection} then false else true
  | _ => false"#
    ))
}

pub fn run() -> Result<()> {
    fn read(path: &str) -> Result<File> {
        Ok(syn::parse_file(&fs::read_to_string(format!(
            "crates/kumosql-{path}.rs"
        ))?)?)
    }
    let ast = read("sql/src/ast")?;
    let tokens = read("sql/src/token")?;
    let validation = read("sql/src/validation")?;
    println!(
        r#"import ReadonlyInput

/- Generated from the production AST and validation gates with --readonly. -/
namespace RustReadonly

{}
{}

{}

end RustReadonly"#,
        graph::project(&ast, &tokens)?,
        validate(&validation, &ast)?,
        lex::project(&read("bq/src/sql_validation")?)?
    );
    Ok(())
}
