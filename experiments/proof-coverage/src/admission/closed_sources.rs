//! Normalize source offsets and nested loops for comma products of derived tables.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run(layout: bool) -> Result<()> {
    let eval = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/eval.rs")?)?;
    let signature: syn::Signature =
        syn::parse_quote!(fn from(&self, from: &[TableWithJoins], env: &Env) -> R<FromRows>);
    let actual = function(&eval, "Evaluator < '_ >", "from", &text(signature))?;
    let (base_src, base) = slot(
        &actual,
        quote!(self.twj(t, env, width(&sources))),
        quote!(self.twj(t, env, 0)),
        "width slots",
        "0",
    );
    let (append_src, append) = slot(
        &actual,
        quote!(row.extend(b.iter().cloned());),
        quote!(row.extend(b.iter().skip(1).cloned());),
        "a ++ b",
        "a ++ b.drop 1",
    );
    let expected: Block = syn::parse_quote!({
        let mut sources: Vec<Src> = Vec::new();
        let mut rows: Vec<Vec<Value>> = vec![Vec::new()];
        let mut using: Vec<(String, usize)> = Vec::new();
        for (i, t) in from.iter().enumerate() {
            if i > 0 && matches!(t.relation, TableFactor::Unnest { .. }) {
                // A comma before UNNEST has the same left-to-right scope as CROSS JOIN.
                let cross = Join {
                    kind: JoinKind::Cross,
                    natural: false,
                    relation: t.relation.clone(),
                    constraint: JoinConstraint::None,
                };
                (sources, rows, using) = self.joins(
                    (sources, rows, using),
                    std::iter::once(&cross).chain(&t.joins),
                    env,
                    0,
                )?;
                continue;
            }
            let (s, r, u) = #base_src?;
            if i == 0 {
                sources = s;
                rows = r;
                using = u;
            } else {
                let mut out = Vec::new();
                for a in &rows {
                    for b in &r {
                        self.spend(1)?;
                        let mut row = a.clone();
                        #append_src
                        out.push(row);
                    }
                }
                rows = out;
                sources.extend(s);
                using.extend(u);
            }
        }
        Ok((sources, rows, using))
    });
    check(text(&actual) == text(expected), "closed from")?;

    let signature: syn::Signature = syn::parse_quote!(fn twj(&self, t: &TableWithJoins, env: &Env, offset: usize) -> R<FromRows>);
    let actual = function(&eval, "Evaluator < '_ >", "twj", &text(signature))?;
    let (forward_src, forward) = slot(
        &actual,
        quote!(self.factor(&t.relation, env, offset)),
        quote!(self.factor(&t.relation, env, offset + 1)),
        "offset",
        "offset + 1",
    );
    let expected: Block = syn::parse_quote!({
        self.joins(
            #forward_src?,
            &t.joins,
            env,
            offset,
        )
    });
    check(text(&actual) == text(expected), "closed twj")?;

    let signature: syn::Signature = syn::parse_quote!(fn factor(&self, f: &TableFactor, env: &Env, offset: usize) -> R<FromRows>);
    let actual = function(&eval, "Evaluator < '_ >", "factor", &text(signature))?;
    let (copy_src, copy) = slot(
        &actual,
        quote!(columns: rel.columns.clone(),
                    offset,),
        quote!(columns: rel.columns.clone().into_iter().skip(1).collect(),
                    offset,),
        "ns",
        "(ns.drop 1)",
    );
    let expected: Block = syn::parse_quote!({
        match f {
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let parts = name.parts();
                let alias = alias
                    .as_ref()
                    .map(|a| lower(&a.value))
                    .unwrap_or_else(|| lower(&name.base_name()));
                if parts.len() == 1 {
                    let key = lower(&parts[0]);
                    let cte = self
                        .ctes
                        .borrow()
                        .iter()
                        .rev()
                        .find(|(n, _)| *n == key)
                        .map(|(_, r)| r.clone());
                    if let Some(rel) = cte {
                        return Ok((
                            vec![Src {
                                alias: Some(alias),
                                columns: rel.columns.clone(),
                                offset,
                            }],
                            rel.rows.clone(),
                            Vec::new(),
                        ));
                    }
                }
                let Some(table) = self.db.lookup(&name.table_name()) else {
                    return unsupported(format!("unknown table {}", name.dotted()));
                };
                self.spend(table.rows.len())?;
                Ok((
                    vec![Src {
                        alias: Some(alias),
                        columns: table.columns.iter().map(|c| lower(c)).collect(),
                        offset,
                    }],
                    table.rows.clone(),
                    Vec::new(),
                ))
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } => {
                let rel = self.query(subquery, env)?;
                Ok((
                    vec![Src {
                        alias: alias.as_ref().map(|a| lower(&a.value)),
                        #copy_src
                    }],
                    rel.rows,
                    Vec::new(),
                ))
            }
            TableFactor::NestedJoin { table, alias: None } => self.twj(table, env, offset),
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                let rows = self.unnest_rows(array, with_offset.is_some(), env)?;
                Ok((
                    vec![unnest_source(alias, with_offset, offset)],
                    rows,
                    Vec::new(),
                ))
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let input = self.factor(table, env, 0)?;
                let rel = self.pivot(input, aggregates, value_column, values)?;
                reshape::output(rel, alias, offset)
            }
            TableFactor::Unpivot {
                table,
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => {
                let input = self.factor(table, env, 0)?;
                let rel = self.unpivot(
                    input,
                    include_nulls.unwrap_or(false),
                    value_columns,
                    name_column,
                    columns,
                )?;
                reshape::output(rel, alias, offset)
            }
            _ => unsupported("this FROM item"),
        }
    });
    check(text(&actual) == text(expected), "closed factor")?;

    let signature: syn::Signature = syn::parse_quote!(fn width(sources: &[Src]) -> usize);
    let actual = function(&eval, "", "width", &text(signature))?;
    let (endpoint_src, endpoint) = slot(
        &actual,
        quote!(|s| s.offset + s.columns.len()),
        quote!(|s| s.columns.len()),
        "s.offset + s.names.length",
        "s.names.length",
    );
    let expected: Block = syn::parse_quote!({
        sources
            .iter()
            .map(#endpoint_src)
            .max()
            .unwrap_or(0)
    });
    check(text(&actual) == text(expected), "closed width")?;

    let signature: syn::Signature = syn::parse_quote!(fn star_indices(
    sources: &[Src],
    using: &[(String, usize)],
    qualifier: Option<&str>,
    options: &WildcardOptions,
) -> R<Vec<usize>>);
    let actual = function(&eval, "", "star_indices", &text(signature))?;
    let (star_src, star) = slot(
        &actual,
        quote!(out.push(s.offset + i);),
        quote!(out.push(i);),
        "s.offset",
        "0",
    );
    let expected: Block = syn::parse_quote!({
        if !options.replace.is_empty() {
            return unsupported("SELECT * REPLACE");
        }
        let except: Vec<String> = options.except.iter().map(|i| lower(&i.value)).collect();
        let mut out = Vec::new();
        match qualifier {
            Some(q) => {
                let q = lower(q);
                let Some(src) = sources
                    .iter()
                    .find(|s| s.alias.as_deref() == Some(q.as_str()))
                else {
                    return unsupported("a qualified * that names no FROM item");
                };
                for (i, c) in src.columns.iter().enumerate() {
                    if !except.contains(c) {
                        out.push(src.offset + i);
                    }
                }
            }
            None => {
                // USING columns once, first; then every other column
                let merged: Vec<&String> = using.iter().map(|(n, _)| n).collect();
                for (n, i) in using {
                    if !except.contains(n) {
                        out.push(*i);
                    }
                }
                for s in sources {
                    for (i, c) in s.columns.iter().enumerate() {
                        if merged.contains(&c) || except.contains(c) {
                            continue;
                        }
                        #star_src
                    }
                }
            }
        }
        Ok(out)
    });
    check(text(&actual) == text(expected), "closed star_indices")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn column_name(sources: &[Src], idx: usize) -> String);
    let actual = function(&eval, "", "column_name", &text(signature))?;
    let (local_src, local) = slot(
        &actual,
        quote!(s.columns[idx - s.offset]),
        quote!(s.columns[idx]),
        "i - s.offset",
        "i",
    );
    let expected: Block = syn::parse_quote!({
        for s in sources {
            if idx >= s.offset && idx < s.offset + s.columns.len() {
                return #local_src.clone();
            }
        }
        String::new()
    });
    check(text(&actual) == text(expected), "closed column_name")?;

    let signature: syn::Signature = syn::parse_quote!(fn output_names(
        &self,
        s: &Select,
        sources: &[Src],
        using: &[(String, usize)],
    ) -> R<Vec<String>>);
    let actual = function(&eval, "Evaluator < '_ >", "output_names", &text(signature))?;
    let (labels_src, labels) = slot(
        &actual,
        quote!(for idx in star_indices(sources, using, None, o)? {
            names.push(column_name(sources, idx));
        }),
        quote!(for idx in star_indices(sources, using, None, o)? {
            names.push(column_name(sources, idx + 1));
        }),
        "nameAt slots",
        "fun i => nameAt slots (i + 1)",
    );
    let expected: Block = syn::parse_quote!({
        let mut names = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::Expr { .. } => {
                    names.push(item.output_name().map(|n| lower(&n)).unwrap_or_default())
                }
                SelectItem::Wildcard(o) => {
                    #labels_src
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let Some(parts) = crate::util::column_parts(qualifier) else {
                        return unsupported("(expr).*");
                    };
                    for idx in star_indices(sources, using, Some(&parts[0]), options)? {
                        names.push(column_name(sources, idx));
                    }
                }
            }
        }
        Ok(names)
    });
    check(text(&actual) == text(expected), "closed output_names")?;

    let signature: syn::Signature = syn::parse_quote!(fn column_index(
        &self,
        parts: &[String],
        sources: &[Src],
        using: &[(String, usize)],
    ) -> R<Option<usize>>);
    let actual = function(&eval, "Evaluator < '_ >", "column_index", &text(signature))?;
    let (relative_src, relative) = slot(
        &actual,
        quote!([i] => Ok(Some(src.offset + i)),),
        quote!([i] => Ok(Some(*i)),),
        "base + i",
        "i",
    );
    let expected: Block = syn::parse_quote!({
        let first = lower(&parts[0]);
        if parts.len() >= 2 {
            if let Some(src) = sources
                .iter()
                .find(|s| s.alias.as_deref() == Some(first.as_str()))
            {
                if parts.len() > 2 {
                    return unsupported("struct field paths");
                }
                let col = lower(&parts[1]);
                let hits: Vec<usize> = src
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| **c == col)
                    .map(|(i, _)| i)
                    .collect();
                return match hits.as_slice() {
                    #relative_src
                    [] => unsupported(format!("no column {col} in {first}")),
                    _ => unsupported(format!("column {col} repeats in {first}")),
                };
            }
        }
        if parts.len() == 1
            && sources
                .iter()
                .any(|s| s.alias.as_deref() == Some(first.as_str()))
        {
            let col_here = sources.iter().any(|s| s.columns.contains(&first));
            if !col_here {
                return unsupported("a table alias used as a value");
            }
        }
        if let Some((_, i)) = using.iter().find(|(n, _)| *n == first) {
            if parts.len() > 1 {
                return unsupported("struct field paths");
            }
            return Ok(Some(*i));
        }
        let mut hits = Vec::new();
        for s in sources {
            for (i, c) in s.columns.iter().enumerate() {
                if *c == first {
                    hits.push(s.offset + i);
                }
            }
        }
        match hits.as_slice() {
            [] => Ok(None),
            [i] => {
                if parts.len() > 1 {
                    return unsupported("struct field paths");
                }
                Ok(Some(*i))
            }
            _ => unsupported(format!("column {first} is ambiguous")),
        }
    });
    check(text(&actual) == text(expected), "closed column_index")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn column(&self, parts: &[String], env: &Env) -> R<Value>);
    let actual = function(&eval, "Evaluator < '_ >", "column", &text(signature))?;
    let (cell_src, cell) = slot(
        &actual,
        quote!(frame.row[idx]),
        quote!(frame.row[idx + 1]),
        "i",
        "i + 1",
    );
    let expected: Block = syn::parse_quote!({
        for (depth, frame) in env.iter().enumerate().rev() {
            if let Some(idx) = self.column_index(parts, &frame.sources, &frame.using)? {
                if let Some(group) = &frame.group {
                    // in an aggregate query only grouped columns can be read
                    if let Some(k) = group.key_columns.iter().position(|c| *c == Some(idx)) {
                        return Ok(group.key_values[k].clone());
                    }
                    let _ = depth;
                    return unsupported("a column that is neither grouped nor aggregated");
                }
                return Ok(#cell_src.clone());
            }
        }
        unsupported(format!("unknown column {}", parts.join(".")))
    });
    check(text(&actual) == text(expected), "closed column")?;

    if layout {
        let shift = relative.replace("base", "s.offset");
        println!(
            r#"import ClosedDerived

/- Generated by --closed-layout. Restrict to plain stars and independent
   unsampled derived tables with no joins, USING or outer environment.
   Names have been normalized. Natural indices assume representable sums. -/
namespace ClosedLayout
open ClosedKeys ClosedSources ClosedDerived

structure Slot where
  alias : Option String
  names : List String
  offset : Nat

def width : List Slot → Nat
  | [] => 0
  | s :: rest => max ({endpoint}) (width rest)

def attach (slots : List Slot) (a : Option String) (ns : List String) :=
  let offset := {base}
  slots ++ [Slot.mk a {copy} ({forward})]

def stars (slots : List Slot) :=
  slots.flatMap fun s => List.range' {star} s.names.length

def nameAt : List Slot → Nat → String
  | [], _ => ""
  | s :: slots, i =>
    if s.offset ≤ i ∧ i < s.offset + s.names.length
    then s.names[{local}]?.getD ""
    else nameAt slots i

def outputNames (slots : List Slot) (items : List Item) : List String :=
  items.flatMap fun item => match item with
    | .expr n _ => [n]
    | .star => (stars slots).map ({labels})

def matching (c : String) : Nat → List String → List Nat
  | _, [] => []
  | n, x :: xs =>
    let rest := matching c (n+1) xs
    if x == c then n :: rest else rest

def field (a c : String) : List Slot → Option Nat
  | [] => none
  | s :: slots =>
    if s.alias == some a then
      (unique (matching c 0 s.names)).map fun i => {shift}
    else field a c slots

def slotIndex (slots : List Slot) : List String → Option Nat
  | [a,c] => field a c slots
  | [c] => unique (slots.flatMap fun s => matching c s.offset s.names)
  | _ => none

def readCell (slots : List Slot) (r : Row) (ps : List String) :=
  (slotIndex slots ps).bind fun i => r[{cell}]?

end ClosedLayout"#
        );
        return Ok(());
    }
    println!(
        r#"import ClosedUnionProof

/- Generated by --closed-sources. Single ungrouped frame with contiguous
   offsets, normalized names, no USING or outer lookup. Collapse missing
   and unsupported lookups to failure. Only comma products of derived
   tables are represented, ignoring resource rejection. -/
namespace ClosedSources
open ClosedKeys ClosedTypes ClosedUnion

abbrev Cols := List (String × Ty)

def positions (c : String) : Nat → Cols → List Nat
  | _, [] => []
  | n, p :: ps =>
    let rest := positions c (n+1) ps
    if p.1 == c then n :: rest else rest

def unique : List Nat → Option Nat
  | [i] => some i
  | _ => none

def qualified (a c : String) : Nat → List Source → Option Nat
  | _, [] => none
  | base, s :: ss =>
    if s.qualifier == some a then
      (unique (positions c 0 s.columns)).map fun i => {relative}
    else qualified a c (base + s.columns.length) ss

def index (ss : List Source) : List String → Option Nat
  | [a,c] => qualified a c 0 ss
  | [c] => unique (positions c 0 (ss.flatMap Source.columns))
  | _ => none

def lookup (ss : List Source) (row : Row) (ps : List String) :=
  (index ss ps).bind fun i => row[{cell}]?

def cross (xs ys : List Row) : List Row :=
  xs.flatMap fun a => ys.map fun b => {append}

end ClosedSources"#
    );
    Ok(())
}
