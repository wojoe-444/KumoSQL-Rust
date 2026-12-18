//! Closed query composition. Check complete method bodies, including the
//! unmodeled branches, before emitting the restricted projection.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let closed = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/closed.rs")?)?;
    let eval = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/eval.rs")?)?;
    let signature: syn::Signature = syn::parse_quote!(fn closed_select(s: &Select) -> bool);
    let actual = function(&closed, "", "closed_select", &text(signature))?;
    let (distinct_src, distinct) = slot(
        &actual,
        quote!(!s.distinct),
        quote!(s.distinct == true),
        "!m.distinct",
        "m.distinct",
    );
    let expected: Block = syn::parse_quote!({
        #distinct_src
            && s.select_as.is_none()
            && s.group_by.is_none()
            && s.having.is_none()
            && s.qualify.is_none()
            && s.window.is_empty()
            && s.projection.iter().all(|i| match i {
                SelectItem::Expr { expr, .. } => closed_expr(expr),
                SelectItem::Wildcard(o) => o.except.is_empty() && o.replace.is_empty(),
                SelectItem::QualifiedWildcard { .. } => false,
            })
            && s.from.iter().all(|t| {
                t.joins.is_empty()
                    && matches!(&t.relation, TableFactor::Derived { subquery, sample: None, .. } if is_closed(subquery))
            })
            && s.where_clause.as_ref().is_none_or(closed_expr)
    });
    check(text(&actual) == text(expected), "closed closed_select")?;

    let signature: syn::Signature = syn::parse_quote!(fn closed_set_expr(b: &SetExpr) -> bool);
    let actual = function(&closed, "", "closed_set_expr", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        match b {
            SetExpr::Select(s) => closed_select(s),
            SetExpr::Query(q) => is_closed(q),
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier: SetQuantifier::All,
                corresponding: None,
                left,
                right,
                ..
            } => closed_set_expr(left) && closed_set_expr(right),
            _ => false,
        }
    });
    check(text(&actual) == text(expected), "closed closed_set_expr")?;

    let signature: syn::Signature = syn::parse_quote!(fn is_closed(q: &Query) -> bool);
    let actual = function(&closed, "", "is_closed", &text(signature))?;
    let (order_src, order) = slot(
        &actual,
        quote!(q.order_by.is_empty()),
        quote!(!q.order_by.is_empty()),
        "!h.orderBy",
        "h.orderBy",
    );
    let expected: Block = syn::parse_quote!({
        q.with.is_none()
            && q.pipes.is_empty()
            && #order_src
            && q.limit.is_none()
            && closed_set_expr(&q.body)
    });
    check(text(&actual) == text(expected), "closed is_closed")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn infer_select(s: &Select) -> Option<Vec<(String, ClosedType)>>);
    let actual = function(&closed, "", "infer_select", &text(signature))?;
    let (nullable_src, nullable) = slot(
        &actual,
        quote!(ClosedType::Bool | ClosedType::Null),
        quote!(ClosedType::Bool | ClosedType::String),
        "|| t == .null",
        "|| t == .str",
    );
    let operand: proc_macro2::TokenStream = "infer_expr(where_clause, &sources)?,".parse()?;
    let expected: Block = syn::parse_quote!({
        let mut sources = Vec::with_capacity(s.from.len());
        for t in &s.from {
            if !t.joins.is_empty() {
                return None;
            }
            let TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } = &t.relation
            else {
                return None;
            };
            let columns = infer_query(subquery)?;
            sources.push(SourceScope {
                alias: alias.as_ref().map(|a| a.value.to_lowercase()),
                columns,
            });
        }
        if let Some(where_clause) = &s.where_clause {
            if !matches!(
                #operand
                #nullable_src
            ) {
                return None;
            }
        }
        let mut out = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. } => {
                    let ty = infer_expr(expr, &sources)?;
                    let name = item
                        .output_name()
                        .map(|n| n.to_lowercase())
                        .unwrap_or_default();
                    out.push((name, ty));
                }
                SelectItem::Wildcard(o) if o.except.is_empty() && o.replace.is_empty() => {
                    if sources.is_empty() {
                        return None;
                    }
                    for src in &sources {
                        out.extend(src.columns.iter().cloned());
                    }
                }
                _ => return None,
            }
        }
        Some(out)
    });
    check(text(&actual) == text(expected), "closed infer_select")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn infer_set_expr(b: &SetExpr) -> Option<Vec<(String, ClosedType)>>);
    let actual = function(&closed, "", "infer_set_expr", &text(signature))?;
    let (width_src, width) = slot(
        &actual,
        quote!(l.len() != r.len()),
        quote!(l.len() < r.len()),
        "!=",
        "<",
    );
    let expected: Block = syn::parse_quote!({
        match b {
            SetExpr::Select(s) => infer_select(s),
            SetExpr::Query(q) => infer_query(q),
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier: SetQuantifier::All,
                corresponding: None,
                left,
                right,
                ..
            } => {
                let l = infer_set_expr(left)?;
                let r = infer_set_expr(right)?;
                if #width_src {
                    return None;
                }
                l.into_iter()
                    .zip(r)
                    .map(|((name, lt), (_, rt))| Some((name, unify_type(lt, rt)?)))
                    .collect()
            }
            _ => None,
        }
    });
    check(text(&actual) == text(expected), "closed infer_set_expr")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn infer_query(q: &Query) -> Option<Vec<(String, ClosedType)>>);
    let actual = function(&closed, "", "infer_query", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        if !is_closed(q) {
            return None;
        }
        infer_set_expr(&q.body)
    });
    check(text(&actual) == text(expected), "closed infer_query")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn truth(&self, e: &Expr, env: &Env) -> R<Option<bool>>);
    let actual = function(&eval, "Evaluator < '_ >", "truth", &text(signature))?;
    let (null_keep_src, null_keep) = slot(
        &actual,
        quote!(Value::Null => Ok(None),),
        quote!(Value::Null => Ok(Some(true)),),
        "false",
        "true",
    );
    let expected: Block = syn::parse_quote!({
        match self.eval(e, env)? {
            #null_keep_src
            Value::Bool(b) => Ok(Some(b)),
            other => runtime(format!("{} used as a condition", other.type_name())),
        }
    });
    check(text(&actual) == text(expected), "closed truth")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn select(&self, s: &Select, env: &Env) -> R<Relation>);
    let actual = function(&eval, "Evaluator < '_ >", "select", &text(signature))?;
    let (bool_keep_src, bool_keep) = slot(
        &actual,
        quote!(self.truth(w, &e2)? != Some(true)),
        quote!(self.truth(w, &e2)? != Some(false)),
        "b",
        "!b",
    );
    let expected: Block = syn::parse_quote!({
        if s.select_as.is_some() || !s.window.is_empty() || s.qualify.is_some() {
            return unsupported("SELECT AS, named windows or QUALIFY");
        }
        let (sources, rows, using) = if s.from.is_empty() {
            (Vec::new(), vec![Vec::new()], Vec::new())
        } else {
            self.from(&s.from, env)?
        };
        let sources = Rc::new(sources);
        let using = Rc::new(using);
        let frame_for = |row: Rc<Vec<Value>>| Frame {
            sources: sources.clone(),
            using: using.clone(),
            row,
            group: None,
        };
        let mut kept: Vec<Rc<Vec<Value>>> = Vec::new();
        for row in rows {
            self.spend(1)?;
            let row = Rc::new(row);
            if let Some(w) = &s.where_clause {
                let mut e2 = env.clone();
                e2.push(frame_for(row.clone()));
                if #bool_keep_src {
                    continue;
                }
            }
            kept.push(row);
        }
        let aggregated = s.group_by.is_some()
            || s.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)))
            || s.having.as_ref().is_some_and(crate::util::contains_aggregate);
        let names = self.output_names(s, &sources, &using)?;
        let mut out_rows = Vec::new();
        if aggregated {
            let keys = self.group_keys(s, &sources)?;
            let key_columns: Vec<Option<usize>> = keys
                .iter()
                .map(|k| match crate::util::column_parts(k.unnested()) {
                    Some(parts) => self.column_index(&parts, &sources, &using).ok().flatten(),
                    None => None,
                })
                .collect();
            let mut groups: IndexMap<String, Group> = IndexMap::new();
            if keys.is_empty() {
                groups.insert(
                    String::new(),
                    Group {
                        keys: Vec::new(),
                        key_values: Vec::new(),
                        key_columns: Vec::new(),
                        rows: kept.clone(),
                    },
                );
            } else {
                for row in &kept {
                    let mut e2 = env.clone();
                    e2.push(frame_for(row.clone()));
                    let mut values = Vec::new();
                    for k in &keys {
                        values.push(self.eval(k, &e2)?);
                    }
                    let key = row_key(&values);
                    groups
                        .entry(key)
                        .or_insert_with(|| Group {
                            keys: keys.clone(),
                            key_values: values,
                            key_columns: key_columns.clone(),
                            rows: Vec::new(),
                        })
                        .rows
                        .push(row.clone());
                }
            }
            for (_, group) in groups {
                let group = Rc::new(group);
                let first = group
                    .rows
                    .first()
                    .cloned()
                    .unwrap_or_else(|| Rc::new(vec![Value::Null; width(&sources)]));
                let mut e2 = env.clone();
                e2.push(Frame {
                    sources: sources.clone(),
                    using: using.clone(),
                    row: first,
                    group: Some(group.clone()),
                });
                if let Some(h) = &s.having {
                    if names_shadowing_alias(s, h) {
                        return unsupported("a HAVING name that is also a select alias");
                    }
                    if self.truth(h, &e2)? != Some(true) {
                        continue;
                    }
                }
                let mut out = Vec::new();
                for item in &s.projection {
                    match item {
                        SelectItem::Expr { expr, .. } => out.push(self.eval(expr, &e2)?),
                        _ => return unsupported("* in an aggregate query"),
                    }
                }
                out_rows.push(out);
            }
        } else {
            if s.having.is_some() {
                return unsupported("HAVING without aggregation");
            }
            for row in kept {
                let mut e2 = env.clone();
                e2.push(frame_for(row.clone()));
                let mut out = Vec::new();
                for item in &s.projection {
                    match item {
                        SelectItem::Expr { expr, .. } => out.push(self.eval(expr, &e2)?),
                        SelectItem::Wildcard(o) => {
                            for idx in star_indices(&sources, &using, None, o)? {
                                out.push(row[idx].clone());
                            }
                        }
                        SelectItem::QualifiedWildcard { qualifier, options } => {
                            let Some(parts) = crate::util::column_parts(qualifier) else {
                                return unsupported("(expr).*");
                            };
                            if parts.len() != 1 {
                                return unsupported("path.*");
                            }
                            for idx in star_indices(&sources, &using, Some(&parts[0]), options)? {
                                out.push(row[idx].clone());
                            }
                        }
                    }
                }
                out_rows.push(out);
            }
        }
        if s.distinct {
            out_rows = dedup(out_rows);
        }
        Ok(Relation {
            columns: names,
            rows: out_rows,
        })
    });
    check(text(&actual) == text(expected), "closed select")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn set_expr(&self, body: &SetExpr, env: &Env) -> R<Relation>);
    let actual = function(&eval, "Evaluator < '_ >", "set_expr", &text(signature))?;
    let (mode_src, mode) = slot(
        &actual,
        quote!(mode.is_some() || corresponding.is_some()),
        quote!(mode.is_none() || corresponding.is_some()),
        "!mode",
        "mode",
    );
    let (names_src, names) = slot(
        &actual,
        quote!(columns: l.columns,),
        quote!(columns: r.columns,),
        "a.names",
        "b.names",
    );
    let (rows_src, rows) = slot(
        &actual,
        quote!(rows.extend(r.rows);),
        quote!(rows.extend(r.rows.into_iter().skip(1));),
        "a.rows ++ b.rows",
        "a.rows ++ b.rows.drop 1",
    );
    let expected: Block = syn::parse_quote!({
        match body {
            SetExpr::Select(s) => self.select(s, env),
            SetExpr::Query(q) => self.query(q, env),
            SetExpr::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                left,
                right,
            } => {
                if #mode_src {
                    return unsupported("set operation column matching modes");
                }
                if *quantifier == SetQuantifier::None {
                    return unsupported("a set operation without ALL or DISTINCT");
                }
                let mut l = self.set_expr(left, env)?;
                let mut r = self.set_expr(right, env)?;
                if l.columns.len() != r.columns.len() {
                    return unsupported("set operation branches with different column counts");
                }
                coerce_columns(&mut l.rows, &mut r.rows, l.columns.len());
                let all = *quantifier == SetQuantifier::All;
                let rows = match op {
                    SetOperator::Union => {
                        let mut rows = l.rows;
                        #rows_src
                        if all {
                            rows
                        } else {
                            dedup(rows)
                        }
                    }
                    SetOperator::Intersect => {
                        let mut counts = bag(&r.rows);
                        let mut out = Vec::new();
                        for row in if all { l.rows } else { dedup(l.rows) } {
                            let k = row_key(&row);
                            if let Some(n) = counts.get_mut(&k) {
                                if *n > 0 {
                                    if all {
                                        *n -= 1;
                                    }
                                    out.push(row);
                                }
                            }
                        }
                        out
                    }
                    SetOperator::Except => {
                        let mut counts = bag(&r.rows);
                        let mut out = Vec::new();
                        for row in if all { l.rows } else { dedup(l.rows) } {
                            let k = row_key(&row);
                            match counts.get_mut(&k) {
                                Some(n) if *n > 0 => {
                                    if all {
                                        *n -= 1;
                                    }
                                }
                                _ => out.push(row),
                            }
                        }
                        out
                    }
                };
                Ok(Relation {
                    #names_src
                    rows,
                })
            }
            SetExpr::From(_) => unsupported("pipe syntax"),
        }
    });
    check(text(&actual) == text(expected), "closed set_expr")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn coerce_columns(a: &mut [Vec<Value>], b: &mut [Vec<Value>], n: usize));
    let actual = function(&eval, "", "coerce_columns", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        for c in 0..n {
            let has_float = a
                .iter()
                .chain(b.iter())
                .any(|r| matches!(r[c], Value::Float(_)));
            if has_float {
                for r in a.iter_mut().chain(b.iter_mut()) {
                    if let Value::Int(i) = r[c] {
                        r[c] = Value::Float(i as f64);
                    }
                }
            }
        }
    });
    check(text(&actual) == text(expected), "closed coerce_columns")?;

    println!(
        r#"import ClosedUnionInput

/- Generated by --closed-union. Restrict the source to successful paths
   on named, nonempty FROM-free projections and positional UNION ALL.
   Recursive rejection is fused into the corresponding child call. -/
namespace ClosedUnion
open ClosedKeys ClosedTypes

def header (h : Header) : Bool :=
  !h.withClause && !h.pipes && {order} && !h.limit

def simple (m : Modifiers) : Bool :=
  {distinct} && !m.selectAs && !m.groupBy && !m.having && !m.qualify && !m.window

def whereType (t : Ty) := t == .bool {nullable}

def keep : Cell → Option Bool
  | .null => some {null_keep}
  | .bool b => some {bool_keep}
  | _ => none

def filterRow : Option Term → Option Bool
  | none => some true
  | some e => do
    let t ← infer [] e
    if closed e && whereType t then keep (← ClosedTypes.eval e) else none

def schema (es : Projection) := es.mapM fun p => infer [] p.2

def select (m : Modifiers) (es : Projection) (w : Option Term) : Option Observation := do
  if simple m && !es.isEmpty && es.all (fun p => closed p.2) then
    let take ← filterRow w
    if take then (project es).map observe
    else return ⟨← schema es, es.map Prod.fst, []⟩
  else none

def merge (l r : List Ty) : Option (List Ty) :=
  if l.length {width} r.length then none
  else (l.zip r).mapM fun p => unify p.1 p.2

/-- No Float constructor is present in Cell, so the column coercion
    loop cannot enter its update arm on the modeled domain. -/
def combine (a b : Observation) : Option Observation := do
  let ts ← merge a.inferred b.inferred
  if a.names.length != b.names.length then none
  else return ⟨ts,{names},{rows}⟩

def unionAllowed (all mode corresponding : Bool) :=
  all && !corresponding && {mode}

def run : Tree → Option Observation
  | .reject => none
  | .select m es w => select m es w
  | .query h body => if header h then run body else none
  | .union all mode corr l r => do
    if unionAllowed all mode corr then combine (← run l) (← run r)
    else none

end ClosedUnion"#
    );
    Ok(())
}
