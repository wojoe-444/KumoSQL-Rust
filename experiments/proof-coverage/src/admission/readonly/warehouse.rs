//! Extract the ASCII boundaries of the warehouse lexer. Check the whole
//! scanning loop, escape increments and token slices before projecting
//! offsets onto Unicode scalar lists. No runtime dependency on the model.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{visit::Visit, Block, Expr, Item, Lit, LitByte, LitStr};

#[derive(Default)]
struct Marks<'a> {
    bytes: Vec<&'a LitByte>,
    strings: Vec<&'a LitStr>,
}

impl<'a> Visit<'a> for Marks<'a> {
    fn visit_lit_byte(&mut self, lit: &'a LitByte) {
        self.bytes.push(lit);
    }
    fn visit_lit_str(&mut self, lit: &'a LitStr) {
        self.strings.push(lit);
    }
}

fn marks(block: &Block) -> Marks<'_> {
    let mut out = Marks::default();
    out.visit_block(block);
    out
}

fn scalar(lit: &LitByte) -> Result<String> {
    check(lit.value().is_ascii(), "non-ASCII delimiter")?;
    Ok(format!("(Char.ofNat {})", lit.value()))
}

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-bq/src/sql_validation.rs",
    )?)?;
    let mut limits = file.items.iter().filter_map(|i| match i {
        Item::Const(c) if c.ident == "MAX_QUERY_CHARS" => Some(c),
        _ => None,
    });
    let limit = limits.next().ok_or("missing warehouse limit")?;
    let Expr::Lit(e) = &*limit.expr else {
        return Err("expected literal bound".into());
    };
    let Lit::Int(n) = &e.lit else {
        return Err("expected integer bound".into());
    };
    check(
        limits.next().is_none()
            && limit.attrs.iter().all(|a| a.path().is_ident("doc"))
            && text(&limit.ty) == "usize"
            && e.attrs.is_empty(),
        "warehouse limit",
    )?;
    let max = n.base10_parse::<usize>()?;
    let validate_readonly_query = function(
        &file,
        "",
        "validate_readonly_query",
        &text(quote!(fn validate_readonly_query(sql: &str) -> Result<(), BqError>)),
    )?;
    let expected: Block =
        syn::parse_quote!({ validate_readonly_query_with_max(sql, MAX_QUERY_CHARS) });
    check(
        text(&validate_readonly_query) == text(expected),
        "warehouse validate_readonly_query",
    )?;
    let scan_until = function(
        &file,
        "",
        "scan_until",
        &text(quote!(fn scan_until(bytes: &[u8], mut index: usize, close: u8) -> Option<usize>)),
    )?;
    let m = marks(&scan_until);
    let [escape] = m.bytes.as_slice() else {
        return Err("expected one escape".into());
    };
    let expected: Block = syn::parse_quote!({
        while index < bytes.len() {
            match bytes[index] {
                #escape => index += 2,
                byte if byte == close => return Some(index + 1),
                _ => index += 1,
            }
        }
        None
    });
    check(text(&scan_until) == text(expected), "warehouse scan_until")?;
    let scan_string = function(
        &file,
        "",
        "scan_string",
        &text(quote!(fn scan_string(bytes: &[u8], start: usize) -> Option<usize>)),
    )?;
    let m = marks(&scan_string);
    let [triple] = m.bytes.as_slice() else {
        return Err("expected one escape".into());
    };
    let expected: Block = syn::parse_quote!({
        let quote = bytes[start];
        let triple = bytes.len() >= start + 3 && bytes[start + 1] == quote && bytes[start + 2] == quote;
        if !triple {
            return scan_until(bytes, start + 1, quote);
        }
        let mut index = start + 3;
        while index < bytes.len() {
            if bytes[index] == #triple {
                index += 2;
            } else if bytes[index..].starts_with(&[quote, quote, quote]) {
                return Some(index + 3);
            } else {
                index += 1;
            }
        }
        None
    });
    check(
        text(&scan_string) == text(expected),
        "warehouse scan_string",
    )?;
    let signature: syn::Signature = syn::parse_quote!(fn lex(sql: &str) -> Option<Vec<Token<'_>>>);
    let lex = function(&file, "", "lex", &text(signature))?;
    let m = marks(&lex);
    let [hash, dash, dash2, newline, slash, star, _, _, tick, tick_end, _, _, _, dot] =
        m.bytes.as_slice()
    else {
        return Err(format!("unexpected lexer byte literals: {}", m.bytes.len()).into());
    };
    let [close] = m.strings.as_slice() else {
        return Err("expected one block end".into());
    };
    // Rust starts its line search on the opener. The projection
    // consumes that first character before searching the suffix.
    check(
        hash.value() != newline.value() && dash.value() != newline.value(),
        "line opener equals terminator",
    )?;
    let end = close.value();
    check(end.is_ascii() && end.len() == 2, "block comment terminator")?;
    let expected: Block = syn::parse_quote!({
        let bytes = sql.as_bytes();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            let next = bytes.get(index + 1).copied();
            if byte.is_ascii_whitespace() {
                index += 1;
            } else if byte == #hash || (byte == #dash && next == Some(#dash2)) {
                index = bytes[index..]
                    .iter()
                    .position(|&b| b == #newline)
                    .map_or(bytes.len(), |offset| index + offset + 1);
            } else if byte == #slash && next == Some(#star) {
                let close = sql[index + 2..].find(#close)?;
                index += 2 + close + 2;
            } else if byte == b'\'' || byte == b'"' {
                let end = scan_string(bytes, index)?;
                tokens.push(Token {
                    kind: Kind::Str,
                    text: &sql[index..end],
                });
                index = end;
            } else if byte == #tick {
                let end = scan_until(bytes, index + 1, #tick_end)?;
                tokens.push(Token {
                    kind: Kind::Quoted,
                    text: &sql[index..end],
                });
                index = end;
            } else if byte.is_ascii_alphabetic() || byte == b'_' {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
                {
                    index += 1;
                }
                let word = &sql[start..index];
                let quote_follows = matches!(bytes.get(index), Some(b'\'' | b'"'));
                if quote_follows
                    && matches!(word.to_ascii_lowercase().as_str(), "r" | "b" | "rb" | "br")
                {
                    let end = scan_string(bytes, index)?;
                    tokens.push(Token {
                        kind: Kind::Str,
                        text: &sql[start..end],
                    });
                    index = end;
                } else {
                    tokens.push(Token {
                        kind: Kind::Word,
                        text: word,
                    });
                }
            } else if byte.is_ascii_digit() {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric()
                        || bytes[index] == b'_'
                        || bytes[index] == #dot)
                {
                    index += 1;
                }
                tokens.push(Token {
                    kind: Kind::Number,
                    text: &sql[start..index],
                });
            } else {
                let width = sql[index..].chars().next().map_or(1, char::len_utf8);
                tokens.push(Token {
                    kind: Kind::Symbol,
                    text: &sql[index..index + width],
                });
                index += width;
            }
        }
        Some(tokens)
    });
    check(text(&lex) == text(expected), "warehouse lex")?;
    println!(
        r#"import WarehouseInput

/- Generated from kumosql-bq/src/sql_validation.rs with --warehouse.
   Scalar positions abstract UTF-8 byte positions. Delimiters are ASCII. -/
namespace WarehouseText
open RustReadonly

def literal (q : Char) (xs : Text) (offset : Nat) : Action :=
  if [q,q].isPrefixOf xs then .seek (some .str) (offset + 2) [q,q,q] (some {triple})
  else .seek (some .str) offset [q] (some {escape})

def wordAction (c : Char) (cs : Text) : Action :=
  let n := (cs.takeWhile ident).length
  let w := String.mk (c :: cs.take n)
  match cs.drop n with
  | q :: xs =>
      if quoted q && ["r","b","rb","br"].contains w.toLower then literal q xs (n + 1)
      else .take (some .word) n
  | [] => .take (some .word) n

def action (c : Char) (cs : Text) : Action :=
  if asciiSpace c then .take none 0
  else if c == {hash} || (c == {dash} && cs.head? == some {dash2}) then
    .take none (min cs.length ((cs.takeWhile (fun x => x != {newline})).length + 1))
  else if c == {slash} && cs.head? == some {star} then .seek none 1 {close} none
  else if quoted c then literal c cs 0
  else if c == {tick} then .seek (some .quoted) 0 [{tickEnd}] (some {escape})
  else if c.isAlpha || c == '_' then wordAction c cs
  else if c.isDigit then .take (some .number) (cs.takeWhile (fun x => ident x || x == {dot})).length
  else .take (some .symbol) 0

def seek (mark : Text) (esc : Option Char) : Text → Option Nat
  | [] => none
  | c :: cs =>
    if esc == some c then
      match cs with
      | [] => none
      | _ :: rest => (seek mark esc rest).map (2 + ·)
    else if mark.isPrefixOf (c :: cs) then some mark.length
    else (seek mark esc cs).map (1 + ·)

def width (cs : Text) : Action → Option (Option Kind × Nat)
  | .take k n => some (k,n)
  | .seek k n mark esc => (seek mark esc (cs.drop n)).map (fun m => (k,n + m))

def loop : Nat → Text → Option Tokens
  | _, [] => some []
  | 0, _ :: _ => none
  | fuel+1, c :: cs => do
    let (k,n) ← width cs (action c cs)
    let rest ← loop fuel (cs.drop n)
    return emit k (c :: cs.take n) rest

def lex (s : String) := loop s.length s.toList

def validateText (s : String) (limit : Nat) :=
  warehouse s.length limit (!(s.toList.all trimSpace)) (lex s)

def validateDefault (s : String) := validateText s {max}

end WarehouseText"#,
        hash = scalar(hash)?,
        dash = scalar(dash)?,
        dash2 = scalar(dash2)?,
        newline = scalar(newline)?,
        slash = scalar(slash)?,
        star = scalar(star)?,
        tick = scalar(tick)?,
        tickEnd = scalar(tick_end)?,
        dot = scalar(dot)?,
        close = format_args!(
            "[Char.ofNat {},Char.ofNat {}]",
            end.as_bytes()[0],
            end.as_bytes()[1]
        ),
        escape = scalar(escape)?,
        triple = scalar(triple)?
    );
    Ok(())
}
