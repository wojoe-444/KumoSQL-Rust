//! Match complete Rust bodies before projecting the final comparison.
//! Numeric, Float, Date and Array remain outside the closed value domain.
//! Their match arms are checked for drift but get no translation credit.
use super::{check, domain, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let closed = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/closed.rs")?)?;
    let eval = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/eval.rs")?)?;
    let value = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/value.rs")?)?;
    domain(&closed, "ClosedType", "Int64,Bool,String,Null")?;
    domain(
        &value,
        "Value",
        concat!(
            "Null,Bool (bool),Int (i64),Float (f64),Numeric (Decimal),",
            "Str (String),Date (i32),Array (Vec < Value >)"
        ),
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn is_null(&self) -> bool);
    let actual = function(&value, "Value", "is_null", &text(signature))?;
    let expected: Block = syn::parse_quote!({ matches!(self, Value::Null) });
    check(text(&actual) == text(expected), "closed is_null")?;

    let signature: syn::Signature = syn::parse_quote!(fn type_name(&self) -> &'static str);
    let actual = function(&value, "Value", "type_name", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOL",
            Value::Int(_) => "INT64",
            Value::Float(_) => "FLOAT64",
            Value::Numeric(_) => "NUMERIC",
            Value::Str(_) => "STRING",
            Value::Date(_) => "DATE",
            Value::Array(_) => "ARRAY",
        }
    });
    check(text(&actual) == text(expected), "closed type_name")?;

    let signature: syn::Signature = syn::parse_quote!(fn group_key(&self) -> String);
    // Keep joint punctuation in the opaque format! argument token stream.
    let array_args: proc_macro2::TokenStream =
        r#""A{:?}", a.iter().map(Value::group_key).collect::<Vec<_>>()"#.parse()?;
    let actual = function(&value, "Value", "group_key", &text(signature))?;
    let (string_src, string) = slot(
        &actual,
        quote!(format!("S{s:?}")),
        quote!(format!("S{s}")),
        "c.debug s",
        "s.toList",
    );
    let expected: Block = syn::parse_quote!({
        match self {
            Value::Null => "N".to_string(),
            Value::Bool(b) => format!("B{b}"),
            Value::Int(i) => format!("#{i}"),
            Value::Numeric(d) => {
                let n = d.normalize();
                if n.fract().is_zero() {
                    format!("#{}", n.trunc())
                } else {
                    format!("#{n}")
                }
            }
            Value::Float(f) => {
                if f.is_nan() {
                    "#nan".to_string()
                } else if f.fract() == 0.0 && f.abs() < 9.0e15 {
                    format!("#{}", *f as i64)
                } else {
                    format!("#{:.11e}", f)
                }
            }
            Value::Str(s) => #string_src,
            Value::Date(d) => format!("D{d}"),
            Value::Array(a) => format!(#array_args),
        }
    });
    check(text(&actual) == text(expected), "closed group_key")?;

    let signature: syn::Signature = syn::parse_quote!(fn row_key(row: &[Value]) -> String);
    let actual = function(&eval, "", "row_key", &text(signature))?;
    let (sep_src, sep) = slot(&actual, quote!("\u{1f}"), quote!("|"), "31", "124");
    let expected: Block = syn::parse_quote!({
        row.iter()
            .map(Value::group_key)
            .collect::<Vec<_>>()
            .join(#sep_src)
    });
    check(text(&actual) == text(expected), "closed row_key")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn bag(rows: &[Vec<Value>]) -> HashMap<String, usize>);
    let actual = function(&eval, "", "bag", &text(signature))?;
    let (step_src, step) = slot(
        &actual,
        quote!(*out.entry(row_key(r)).or_insert(0) += 1;),
        quote!(*out.entry(row_key(r)).or_insert(0) = 1;),
        "n + 1",
        "1",
    );
    let expected: Block = syn::parse_quote!({
        let mut out = HashMap::new();
        for r in rows {
            #step_src
        }
        out
    });
    check(text(&actual) == text(expected), "closed bag")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn same_bag(a: &Relation, b: &Relation) -> bool);
    let actual = function(&eval, "", "same_bag", &text(signature))?;
    let (width_src, width) = slot(
        &actual,
        quote!(a.columns.len() != b.columns.len()),
        quote!(a.columns.len() < b.columns.len()),
        "a.names.length != b.names.length",
        "decide (a.names.length < b.names.length)",
    );
    let expected: Block = syn::parse_quote!({
        if #width_src {
            return false;
        }
        bag(&a.rows) == bag(&b.rows)
    });
    check(text(&actual) == text(expected), "closed same_bag")?;

    let signature: syn::Signature = syn::parse_quote!(fn finalized(self) -> Self);
    let actual = function(&closed, "ClosedType", "finalized", &text(signature))?;
    let (null_src, null) = slot(
        &actual,
        quote!(ClosedType::Int64),
        quote!(ClosedType::String),
        ".int",
        ".str",
    );
    let expected: Block = syn::parse_quote!({
        match self {
            ClosedType::Null => #null_src,
            other => other,
        }
    });
    check(text(&actual) == text(expected), "closed finalized")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn kinds(r: &Relation) -> Vec<Vec<&'static str>>);
    let actual = function(&closed, "", "kinds", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        (0..r.columns.len())
            .map(|c| {
                let mut k: Vec<&'static str> = r
                    .rows
                    .iter()
                    .filter(|row| !row[c].is_null())
                    .map(|row| row[c].type_name())
                    .collect();
                k.sort_unstable();
                k.dedup();
                k
            })
            .collect()
    });
    check(text(&actual) == text(expected), "closed kinds")?;

    let signature: syn::Signature = syn::parse_quote!(fn legacy_prove_closed(l: &Query, r: &Query, compare_names: bool) -> Option<String>);
    let actual = function(&closed, "", "legacy_prove_closed", &text(signature))?;
    let (types_src, types) = slot(
        &actual,
        quote!(l_types != r_types),
        quote!(l_types == r_types),
        "a.inferred.map finalized != b.inferred.map finalized",
        "a.inferred.map finalized == b.inferred.map finalized",
    );
    let (names_src, names) = slot(
        &actual,
        quote!(compare_names &&),
        quote!(!compare_names &&),
        "names",
        "!names",
    );
    let (bag_src, bag) = slot(
        &actual,
        quote!(!same_bag(&a, &b)),
        quote!(same_bag(&a, &b) == true),
        "!sameBag c a b",
        "sameBag c a b",
    );
    let expected: Block = syn::parse_quote!({
        let l_schema = infer_query(l)?;
        let r_schema = infer_query(r)?;
        let l_types: Vec<ClosedType> = l_schema.into_iter().map(|(_, t)| t.finalized()).collect();
        let r_types: Vec<ClosedType> = r_schema.into_iter().map(|(_, t)| t.finalized()).collect();
        if #types_src {
            return None;
        }
        let db = Database::new();
        let a = evaluate_query(l, &db).ok()?;
        let b = evaluate_query(r, &db).ok()?;
        if (#names_src a.columns != b.columns) || #bag_src {
            return None;
        }
        if !a.rows.is_empty() && kinds(&a) != kinds(&b) {
            return None;
        }
        Some(format!(
            "both queries read no data and return the same {} row(s)",
            a.rows.len()
        ))
    });
    check(
        text(&actual) == text(expected),
        "closed legacy_prove_closed",
    )?;
    println!(
        r#"import ClosedInput

/- Generated with --closed. The Cell domain includes exactly the four
   value constructors expected for closed queries. HashMap lookup uses
   zero for an absent key and equality checks the combined support. -/
namespace ClosedKeys

def group (c : Codec) : Cell → Text
  | .null => ['N']
  | .bool b => 'B' :: (if b then "true".toList else "false".toList)
  | .int i => '#' :: c.decimal i
  | .str s => 'S' :: {string}

def key (c : Codec) := join (Char.ofNat {sep}) (group c)

def lookup (keys : List Text) (k : Text) (start : Nat) : Nat :=
  keys.foldl (fun n x => if x == k then {step} else n) start

def mapEq (xs ys : List Text) : Bool :=
  (xs ++ ys).all fun k => lookup xs k 0 == lookup ys k 0

def sameBag (c : Codec) (a b : Observation) : Bool :=
  if {width} then false
  else mapEq (a.rows.map (key c)) (b.rows.map (key c))

def finalized : Ty → Ty
  | .null => {null}
  | t => t

def tag : Cell → Option Ty
  | .null => none
  | .bool _ => some .bool
  | .int _ => some .int
  | .str _ => some .str

/-- A sorted, deduplicated list of non-null type names is represented
    by its three membership bits, in BOOL, INT64, STRING order. -/
def kinds (a : Observation) :=
  (List.range a.names.length).map fun i =>
    [Ty.bool, Ty.int, Ty.str].map fun t =>
      a.rows.any fun r => (r[i]?.bind tag) == some t

def accepts (c : Codec) (names : Bool) (a b : Observation) : Bool :=
  if {types} then false
  else if ({names} && a.names != b.names) || {bag} then false
  else if !a.rows.isEmpty && kinds a != kinds b then false
  else true

def prove (c : Codec) (names : Bool) (left right : Option Observation) : Option Nat := do
  let a ← left
  let b ← right
  if accepts c names a b then some a.rows.length else none

end ClosedKeys"#
    );
    Ok(())
}
