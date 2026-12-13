//! Generate the writes consumed by RustRegistry from a bound table catalog.
//! Order, fields, interpolation sites and helper calls are syntax-checked.
//! Type maps, the three write guards and suffix ambiguity are translated.
use super::{check, function, helpers, kinds, source, text, Result};
use quote::quote;
use std::fs;
use syn::{Block, Expr, File, LitStr, Pat, Stmt};

pub(super) struct Guards {
    columns: &'static str,
    eligible: &'static str,
    exact: &'static str,
}

pub(super) fn guards(columns: &Expr, eligible: &Expr, exact: &Expr) -> Result<Guards> {
    let columns = match text(columns).as_str() {
        "! table . columns . is_empty ()" => "!t.columns.isEmpty",
        "table . columns . is_empty ()" => "t.columns.isEmpty",
        _ => return Err("unsupported column guard".into()),
    };
    let tested = text(eligible);
    let eligible = if tested
        == text(quote!(!matches!(
            Domain::from_base_type(&t),
            Domain::Unknown | Domain::Float64
        ))) {
        "d != \"Unknown\" && d != \"Float64\""
    } else if tested
        == text(quote!(!matches!(
            Domain::from_base_type(&t),
            Domain::Unknown
        )))
    {
        "d != \"Unknown\""
    } else if tested
        == text(quote!(!matches!(
            Domain::from_base_type(&t),
            Domain::Float64
        )))
    {
        "d != \"Float64\""
    } else {
        return Err("unsupported type guard".into());
    };
    let tested = text(exact);
    let exact = if tested == text(quote!(matches!(t.as_str(), "NUMERIC" | "BIGNUMERIC"))) {
        "b == \"NUMERIC\" || b == \"BIGNUMERIC\""
    } else if tested == text(quote!(matches!(t.as_str(), "NUMERIC"))) {
        "b == \"NUMERIC\""
    } else {
        return Err("unsupported decimal guard".into());
    };
    Ok(Guards {
        columns,
        eligible,
        exact,
    })
}

fn word(lit: LitStr) -> Result<String> {
    let name = lit.value();
    check(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        "schema word",
    )?;
    Ok(name)
}

fn table(body: &Block, aliases: bool) -> Result<String> {
    let Some(Stmt::Expr(Expr::Match(m), None)) = body.stmts.last() else {
        return Err("missing schema match".into());
    };
    let arms = &m.arms;
    let expected: Block = if aliases {
        syn::parse_quote!({
            let upper = name.trim().to_ascii_uppercase();
            let head = upper.split('(').next().unwrap_or("").trim();
            match head { #(#arms)* }
        })
    } else {
        syn::parse_quote!({
            use Domain::*;
            match name { #(#arms)* }
        })
    };
    check(text(body) == text(expected), "schema classifier")?;
    let (last, cases) = arms.split_last().ok_or("empty classifier")?;
    check(
        text(last)
            == if aliases {
                text(quote!(_ => upper,))
            } else {
                text(quote!(_ => Unknown,))
            },
        "schema fallback",
    )?;
    let mut pairs = Vec::new();
    for arm in cases {
        check(
            arm.attrs.is_empty() && arm.guard.is_none(),
            "guarded type match",
        )?;
        let mut expr = &*arm.body;
        if let Expr::Block(b) = expr {
            let [Stmt::Expr(inner, None)] = b.block.stmts.as_slice() else {
                return Err("unexpected classifier block".into());
            };
            check(b.attrs.is_empty() && b.label.is_none(), "classifier block")?;
            expr = inner;
        }
        let value = if aliases {
            let Expr::MethodCall(call) = expr else {
                return Err("expected type spelling".into());
            };
            let lit = &call.receiver;
            check(
                text(expr) == text(quote!(#lit.to_string())),
                "base type spelling",
            )?;
            word(syn::parse2(quote!(#lit))?)?
        } else {
            syn::parse2::<syn::Ident>(quote!(#expr))?.to_string()
        };
        let pats: Vec<_> = match &arm.pat {
            Pat::Or(p) if p.attrs.is_empty() => p.cases.iter().collect(),
            p => vec![p],
        };
        for p in pats {
            let name = word(syn::parse2(quote!(#p))?)?;
            pairs.push(format!("({name:?}, {value:?})"));
        }
    }
    Ok(format!("[{}]", pairs.join(",\n   ")))
}

fn names(schema: &File, ast: &File) -> Result<(&'static str, &'static str)> {
    let parse = function(
        ast,
        "TableName",
        "parse",
        &text(quote!(fn parse(text: &str) -> Self)),
    )?;
    let parts = function(
        ast,
        "TableName",
        "from_parts",
        &text(quote!(fn from_parts(mut parts: Vec<String>) -> Self)),
    )?;
    let dotted = function(
        ast,
        "TableName",
        "dotted",
        &text(quote!(fn dotted(&self) -> String)),
    )?;
    let normalize = function(
        schema,
        "",
        "normalize_table_key",
        &text(quote!(fn normalize_table_key(name: &str) -> String)),
    )?;
    let resolve = function(
        schema,
        "ProverSchema",
        "resolve_key",
        &text(quote!(fn resolve_key(&self, name: &str) -> Option<String>)),
    )?;
    let Some(Stmt::Local(project)) = parts.stmts.get(2) else {
        return Err("missing project component".into());
    };
    let leading = if text(project)
        == text(quote!(
            let project = if parts.is_empty() { None } else { Some(parts.join(".")) };
        )) {
        "p :: ps => joinDots [joinDots (p :: ps).reverse, dataset, name]"
    } else if text(project) == text(quote!(let project = parts.pop();)) {
        "p :: _ => joinDots [p, dataset, name]"
    } else {
        return Err("unsupported project extraction".into());
    };
    check(
        text(parse)
            == text(quote!({
                let mut parts = Vec::new();
                let mut current = String::new();
                let mut quoted = false;
                for ch in text.trim().chars() {
                    match ch {
                        '`' => quoted = !quoted,
                        '.' => {
                            if !current.is_empty() {
                                parts.push(std::mem::take(&mut current));
                            }
                        }
                        c if c.is_whitespace() && !quoted => {}
                        c => current.push(c),
                    }
                }
                if !current.is_empty() {
                    parts.push(current);
                }
                TableName::from_parts(parts)
            }))
            && text(&parts)
                == text(quote!({
                    let name = parts.pop().unwrap_or_default();
                    let dataset = parts.pop();
                    #project
                    TableName {
                        project,
                        dataset,
                        name,
                    }
                }))
            && text(dotted)
                == text(quote!({
                    let mut out = Vec::new();
                    if let Some(p) = &self.project {
                        out.push(p.as_str());
                    }
                    if let Some(d) = &self.dataset {
                        out.push(d.as_str());
                    }
                    out.push(self.name.as_str());
                    out.join(".")
                }))
            && text(normalize) == text(quote!({ kumosql_sql::TableName::parse(name).dotted() }))
            && text(resolve)
                == text(quote!({
                    resolve_table(&self.tables, &normalize_table_key(name))
                        .map(|(key, _)| key.clone())
                })),
        "table key normalization",
    )?;
    let lookup = function(
        schema,
        "",
        "resolve_table",
        &text(
            quote!(fn resolve_table<'a,T>(tables: &'a IndexMap<String,T>,wanted:&str,) -> Option<(&'a String,&'a T)>),
        ),
    )?;
    let Some(Stmt::Expr(result, None)) = lookup.stmts.last() else {
        return Err("missing resolution".into());
    };
    let expected: Block = syn::parse_quote!({
        if let Some(entry) = tables.get_key_value(wanted) {
            return Some(entry);
        }
        let suffix = format!(".{wanted}");
        let mut matches = tables.iter().filter(|(key, _)| key.ends_with(&suffix));
        let first = matches.next()?;
        #result
    });
    check(text(&lookup) == text(expected), "table resolution")?;
    match text(result).as_str() {
        "matches . next () . is_none () . then_some (first)" => Ok((leading, "[first]")),
        "Some (first)" => Ok((leading, "first :: _")),
        _ => Err("unsupported suffix selection".into()),
    }
}

pub fn run() -> Result<()> {
    let schema = source("schema")?;
    helpers(&schema)?;
    let (
        _,
        Guards {
            columns,
            eligible,
            exact,
        },
    ) = kinds(&source("admission")?)?;
    let base = function(
        &schema,
        "",
        "base_type",
        &text(quote!(fn base_type(name: &str) -> String)),
    )?;
    let domain = function(
        &source("comparison")?,
        "Domain",
        "from_base_type",
        &text(quote!(fn from_base_type(name: &str) -> Self)),
    )?;
    let aliases = table(&base, true)?;
    let domains = table(&domain, false)?;
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let (leading, unique) = names(&schema, &ast)?;
    println!(
        r#"import SchemaInput

/- Generated from the schema, comparison, SQL AST and admission modules with --schema. -/
namespace BoundSchema
open PremiseRegistry

def aliases : List (String × String) :=
  {aliases}

def domains : List (String × String) :=
  {domains}

def baseType (s : String) :=
  let u := upper s
  (aliases.lookup (headName u)).getD u

def eligible (b : String) :=
  let d := (domains.lookup b).getD "Unknown"
  {eligible}

def decimal (b : String) := {exact}

def partStep (p : Parts) (c : Char) : Parts :=
  if c == '`' then {{ p with quoted := !p.quoted }}
  else if c == '.' then p.flush
  else if space c && !p.quoted then p
  else {{ p with part := p.part.push c }}

def joinDots : List String → String
  | [] => ""
  | x :: xs => xs.foldl (fun a b => a ++ "." ++ b) x

/-- Pop the name, then the dataset. Combine any remaining project parts. -/
def dotted (parts : List String) :=
  match parts.reverse with
  | [] => joinDots [""]
  | [name] => joinDots [name]
  | [name, dataset] => joinDots [dataset, name]
  | name :: dataset :: {leading}

def normalize (s : String) :=
  dotted (((trim s.toList).foldl partStep {{}}).flush.done)

def resolve (keys : List String) (wanted : String) :=
  if wanted ∈ keys then some wanted
  else match keys.filter (fun k => k.endsWith ("." ++ wanted)) with
    | {unique} => some first
    | _ => none

def parent (db : Catalog) (f : Foreign) :=
  (resolve (db.map Table.name) (normalize f.parent)).getD f.parent

def typeWrites (key : String) (ct : String × String) : List Event :=
  let b := baseType ct.2
  let col := key ++ "." ++ ct.1
  (if eligible b then [(.typed, col ++ " holds " ++ b)] else []) ++
  (if decimal b then [(.decimal, col)] else [])

def scopedWrite (key : String) (s : Scoped) : Event :=
  (if s.sqlEquality then .exempt else .scoped,
   "(" ++ String.intercalate ", " s.columns ++ ") is unique in " ++ key ++
     " among the rows where " ++ (if s.scope.length == 1 then String.intercalate "" s.scope
       else String.intercalate " AND " (s.scope.map (fun term => "(" ++ term ++ ")"))))

def foreignWrite (db : Catalog) (key : String) (f : Foreign) : Event :=
  (.foreignKey, key ++ "(" ++ String.intercalate ", " f.columns ++ ") references " ++
    parent db f ++ "(" ++ String.intercalate ", " f.parentColumns)

def columnWrites (t : Table) : List Event :=
  if {columns} then [(.columns, t.name)] else []

def tableWrites (db : Catalog) (t : Table) : List Event :=
  columnWrites t ++
  t.types.flatMap (typeWrites t.name) ++
  t.notNull.map (fun c => (.nonnull, t.name ++ "." ++ c)) ++
  t.notNan.map (fun c => (.nonnan, t.name ++ "." ++ c)) ++
  t.keys.map (fun k => (.key, "(" ++ String.intercalate ", " k ++ ") is unique in " ++ t.name)) ++
  t.scopedKeys.map (scopedWrite t.name) ++
  t.foreignKeys.map (foreignWrite db t.name)

def events (db : Catalog) := db.flatMap (tableWrites db)

def trace (db : Option Catalog) : Schema := db.map events

end BoundSchema"#
    );
    Ok(())
}
