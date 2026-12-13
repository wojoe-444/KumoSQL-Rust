//! BigQuery token gate. Translate the forbidden list and loop decisions.
//! The lexer is upstream. Tokens include their original kind and spelling.
use super::{check, condition, function, limit, text, Result};
use crate::admission::domain;
use quote::quote;
use syn::{Expr, File, Item, Stmt};

fn words(file: &File) -> Result<String> {
    let mut lists = file.items.iter().filter_map(|item| match item {
        Item::Const(c) if c.ident == "FORBIDDEN" => Some(c),
        _ => None,
    });
    let c = lists.next().ok_or("missing forbidden list")?;
    let Expr::Reference(r) = &*c.expr else {
        return Err("expected forbidden slice".into());
    };
    let Expr::Array(a) = &*r.expr else {
        return Err("expected forbidden array".into());
    };
    let attrs = &c.attrs;
    check(
        attrs.iter().all(|a| a.path().is_ident("doc")),
        "forbidden attributes",
    )?;
    let expected: syn::ItemConst = syn::parse_quote!(#(#attrs)* const FORBIDDEN: &[&str] = &#a;);
    check(
        lists.next().is_none() && text(c) == text(expected),
        "forbidden constant",
    )?;
    let mut out = vec![];
    for e in &a.elems {
        let lit: syn::LitStr = syn::parse2(quote!(#e))?;
        let word = lit.value();
        check(
            word.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'),
            "keyword",
        )?;
        out.push(format!("\"{word}\""));
    }
    Ok(out.join(", "))
}

fn primitives(file: &File) -> Result<()> {
    domain(file, "Kind", "Word,Quoted,Str,Number,Symbol")?;
    let owner = "Token < '_ >";
    let word = function(
        file,
        owner,
        "is_word",
        &text(quote!(fn is_word(&self, word: &str) -> bool)),
    )?;
    let symbol = function(
        file,
        owner,
        "is_symbol",
        &text(quote!(fn is_symbol(&self, symbol: &str) -> bool)),
    )?;
    check(
        text(word)
            == text(quote!({
                self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
            }))
            && text(symbol) == text(quote!({ self.kind == Kind::Symbol && self.text == symbol })),
        "token tests",
    )
}

fn single(file: &File) -> Result<&'static str> {
    let body = function(
        file,
        "",
        "single_query",
        &text(quote!(
            fn single_query<'t,'a>(tokens: &'t [Token<'a>]) -> Option<&'t [Token<'a>]>
        )),
    )?;
    let [_, Stmt::Expr(Expr::If(i), None), _, _, _] = body.stmts.as_slice() else {
        return Err("missing single statement guard".into());
    };
    let extra = &i.cond;
    let expected: syn::Block = syn::parse_quote!({
        let end = tokens
            .iter()
            .position(|token| token.is_symbol(";"))
            .unwrap_or(tokens.len());
        if #extra {
            return None;
        }
        let statement = &tokens[..end];
        let first = statement.iter().find(|token| !token.is_symbol("("))?;
        (first.is_word("SELECT") || first.is_word("WITH")).then_some(statement)
    });
    check(text(&body) == text(expected), "one statement")?;
    if text(extra)
        == text(quote!(tokens[end..]
            .iter()
            .any(|token| !token.is_symbol(";"))))
    {
        Ok("tail.any (fun t => !symbol t \";\")")
    } else if text(extra) == "false" {
        Ok("tail.any (fun _ => false)")
    } else {
        Err("unknown extra statement check".into())
    }
}

pub(super) fn project(file: &File) -> Result<String> {
    primitives(file)?;
    let extra = single(file)?;
    let forbidden = words(file)?;
    let body = function(
        file,
        "",
        "validate_readonly_query_with_max",
        &text(quote!(
            fn validate_readonly_query_with_max(sql: &str, max_chars: usize) -> Result<(), BqError>
        )),
    )?;
    let [_, guard, _, _, Stmt::Expr(Expr::ForLoop(f), None), _] = body.stmts.as_slice() else {
        return Err("expected token validation loop".into());
    };
    let [_, path, _, _, _, lock] = f.body.stmts.as_slice() else {
        return Err("expected token guards".into());
    };
    let size = condition(guard)?;
    let path = condition(path)?;
    let lock = condition(lock)?;
    let expected: syn::Block = syn::parse_quote!({
        let refuse = || BqError::InvalidInput(READONLY_MESSAGE.to_string());
        if #size {
            return Err(refuse());
        }
        let tokens = lex(sql).ok_or_else(refuse)?;
        let statement = single_query(&tokens).ok_or_else(refuse)?;
        for (index, token) in statement.iter().enumerate() {
            if token.kind != Kind::Word {
                continue;
            }
            if #path {
                continue;
            }
            let upper = token.text.to_ascii_uppercase();
            if FORBIDDEN.contains(&upper.as_str()) {
                return Err(refuse());
            }
            let next = statement.get(index + 1);
            if #lock {
                return Err(refuse());
            }
        }
        Ok(())
    });
    check(text(&body) == text(expected), "token validation")?;
    let size = limit(size)?;
    let path = if text(path) == text(quote!(index > 0 && statement[index - 1].is_symbol("."))) {
        "prev.any (fun p => symbol p \".\")"
    } else if text(path) == "index > 0" {
        "prev.isSome"
    } else {
        return Err("unknown path guard".into());
    };
    let lock = if text(lock)
        == text(quote!(
            upper == "FOR" && next.is_some_and(|n| n.is_word("UPDATE") || n.is_word("SHARE"))
        )) {
        "upper == \"FOR\" && next.any (fun n => word n \"UPDATE\" || word n \"SHARE\")"
    } else if text(lock)
        == text(quote!(
            upper == "FOR" && next.is_some_and(|n| n.is_word("UPDATE"))
        ))
    {
        "upper == \"FOR\" && next.any (fun n => word n \"UPDATE\")"
    } else {
        return Err("unknown lock guard".into());
    };
    Ok(format!(
        r#"def symbol (t : Token) (s : String) := t.kind == .symbol && t.text == s
def word (t : Token) (s : String) := t.kind == .word && t.text.toUpper == s

def beforeEnd (t : Token) := !symbol t ";"

def singleQuery (ts : Tokens) : Option Tokens := do
  let tail := ts.dropWhile beforeEnd
  if {extra} then none else
    let stmt := ts.takeWhile beforeEnd
    let first ← stmt.find? (fun t => !symbol t "(")
    if word first "SELECT" || word first "WITH" then some stmt else none

def forbidden : List String := [{forbidden}]

def permitsToken (prev : Option Token) (t : Token) (next : Option Token) : Bool :=
  if t.kind != .word then true else
  if {path} then true else
  let upper := t.text.toUpper
  if forbidden.contains upper then false else
  if {lock} then false else true

def scan : Option Token → Tokens → Bool
  | _, [] => true
  | prev, t :: ts => permitsToken prev t ts.head? && scan (some t) ts

def warehouse (chars limit : Nat) (nonblank : Bool) (lexed : Option Tokens) : Bool :=
  if {size} then false else
  ((lexed.bind singleQuery).any (scan none))"#
    ))
}
