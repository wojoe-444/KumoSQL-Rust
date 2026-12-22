//! Project the table walker on parsed queries and the last concrete
//! SQLX binding guard. Require the complete walk, its entry and the shared
//! list of children before using the projection. Group ordinary recursion into sequences and retain
//! the ordered WITH definitions and table callbacks.
use super::{check, function, parts, slot, text, Result};
use quote::quote;
use std::fs;
use syn::{Block, File};

/// `Query::visit_tables_mut` starts the walk with no name in scope.
pub(super) fn query_entry(ast: &File) -> Result<()> {
    let signature: syn::Signature = syn::parse_quote!(
        fn visit_tables_mut(&mut self, f: &mut dyn FnMut(&mut TableFactor, bool))
    );
    let actual = function(ast, "Query", "visit_tables_mut", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let _ = tables_mut_in(PartMut::Query(self), &mut CteScopes::new(), f);
    });
    check(text(&actual) == text(expected), "read walker entry")
}

/// The table walk: a query drops the scopes its `WITH` added, each CTE reads
/// under `visible_ctes`, and a table or table function is reported after its
/// children.
pub(super) fn tables_walk(ast: &File) -> Result<()> {
    let signature: syn::Signature = syn::parse_quote!(fn tables_mut_in(
        part: PartMut<'_>,
        scopes: &mut CteScopes,
        f: &mut dyn FnMut(&mut TableFactor, bool),
    ) -> ControlFlow<()>);
    let actual = function(ast, "", "tables_mut_in", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        match part {
            PartMut::Query(q) => {
                let depth = scopes.len();
                PartMut::Query(q).visit_parts(&mut |p| tables_mut_in(p, scopes, f))?;
                scopes.truncate(depth);
            }
            PartMut::With(with) => {
                for index in 0..with.ctes.len() {
                    scopes.push(visible_ctes(with, index));
                    tables_mut_in(PartMut::Query(&mut with.ctes[index].query), scopes, f)?;
                    scopes.pop();
                }
                scopes.push(with.ctes.iter().map(|c| c.name.value.clone()).collect());
            }
            PartMut::Factor(factor) => {
                PartMut::Factor(&mut *factor).visit_parts(&mut |p| tables_mut_in(p, scopes, f))?;
                match factor {
                    TableFactor::Table { name, .. } => {
                        let is_cte = cte_bound(scopes, &name.table_name());
                        f(factor, is_cte);
                    }
                    TableFactor::TableFunction { .. } => f(factor, false),
                    _ => {}
                }
            }
            PartMut::TableArg(name) => {
                let mut factor = TableFactor::table(name.clone(), None);
                f(&mut factor, cte_bound(scopes, &name.table_name()));
                if let TableFactor::Table { name: renamed, .. } = factor {
                    *name = renamed;
                }
            }
            other => other.visit_parts(&mut |p| tables_mut_in(p, scopes, f))?,
        }
        ControlFlow::Continue(())
    });
    check(text(&actual) == text(expected), "read walker tables")
}

/// A CTE reads the ones before it, and every one when the `WITH` is recursive.
fn visible_ctes(walk: &File) -> Result<()> {
    let signature: syn::Signature = syn::parse_quote!(
        fn visible_ctes(with: &With, index: usize) -> Vec<String>
    );
    let actual = function(walk, "", "visible_ctes", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let end = if with.recursive {
            with.ctes.len()
        } else {
            index
        };
        with.ctes[..end]
            .iter()
            .map(|c| c.name.value.clone())
            .collect()
    });
    check(text(&actual) == text(expected), "read walker visibility")
}

pub fn run() -> Result<()> {
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let sqlx = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/sqlx.rs")?)?;
    query_entry(&ast)?;
    tables_walk(&ast)?;
    visible_ctes(&syn::parse_file(&fs::read_to_string(
        "crates/kumosql-sql/src/expr_walk.rs",
    )?)?)?;

    let mutated = parts::walkers(parts::MUTABLE, parts::QUERY)?;
    parts::translated(
        "read walker",
        &mutated,
        &[
            "orders",
            "limit",
            "payload",
            "collation",
            "offset",
            "replace",
            "nested",
            "ends",
            "values",
            "keys",
            "windows",
            "times",
            "over",
            "zone",
        ],
    )?;
    let orders = parts::pick(&mutated, "orders", "orders", "orders.take 0");
    let lim = parts::pick(&mutated, "limit", "lim", "lim.take 0");
    let payload = parts::pick(&mutated, "payload", "payload", "payload.take 0");
    let collation = parts::pick(&mutated, "collation", "collation", "collation.take 0");
    let offset = parts::pick(&mutated, "offset", "offset", "offset.take 0");
    let replace = parts::pick(&mutated, "replace", "replace", "replace.take 0");
    let nested = parts::pick(&mutated, "nested", "nested", "nested.take 0");
    let ends = parts::pick(&mutated, "ends", "ends", "ends.take 0");
    let values = parts::pick(&mutated, "values", "values", "values.take 0");
    let keys = parts::pick(&mutated, "keys", "keys", "keys.take 0");
    let windows = parts::pick(&mutated, "windows", "windows", "windows.take 0");
    let times = parts::pick(&mutated, "times", "times", "times.take 0");
    let over = parts::pick(&mutated, "over", "over", "over.take 0");
    let zone = parts::pick(&mutated, "zone", "zone", "zone.take 0");

    let signature: syn::Signature = syn::parse_quote!(fn exprs_mut(&mut self) -> Vec<&mut Expr>);
    let actual = function(&ast, "MatchRecognize", "exprs_mut", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out: Vec<&mut Expr> = self.partition_by.iter_mut().collect();
        for order in &mut self.order_by {
            out.push(&mut order.expr);
            out.extend(order.collate.iter_mut());
        }
        out.extend(self.measures.iter_mut().map(|(e, _)| e));
        out.extend(self.define.iter_mut().map(|(_, e)| e));
        out.extend(self.options.iter_mut().map(|o| &mut o.value));
        out
    });
    check(
        text(&actual) == text(expected),
        "read walker MatchRecognize",
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn exprs_mut(&mut self) -> Vec<&mut Expr>);
    let actual = function(&ast, "Align", "exprs_mut", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out = vec![&mut self.period];
        out.extend(self.origin.iter_mut());
        out.extend(self.partition_by.iter_mut().map(|p| &mut p.expr));
        out.extend(self.metrics.iter_mut().map(|m| &mut m.expr));
        out
    });
    check(text(&actual) == text(expected), "read walker Align")?;

    let signature: syn::Signature = syn::parse_quote!(fn concrete(&self, known: impl Fn(&str) -> bool) -> Result<Cow<'_, str>, String>);
    let actual = function(&sqlx, "Input < 'a >", "concrete", &text(signature))?;
    let [.., guard, result] = actual.stmts.as_slice() else {
        return Err("missing final binding guard".into());
    };
    let actual: Block = syn::parse_quote!({ #guard #result });
    let (original_src, original) = slot(
        &actual,
        quote!(original.contains_key(target)),
        quote!(false),
        "(reads old target == 0)",
        "(reads old target == 0 || true)",
    );
    let (count_src, count) = slot(
        &actual,
        quote!(reads.get(target) != Some(&count)),
        quote!(reads.get(target) == Some(&count)),
        "(0 < n && n == expected)",
        "!(0 < n && n == expected)",
    );
    let expected: Block = syn::parse_quote!({
        if !bound.is_empty() {
            // A CTE can capture a short target, or an existing plain table can collapse
            // two unrelated inputs. Neither is an exact binding.
            // A preexisting read can mask a captured substitution in the final count.
            let original = physical_reads(&self.sql);
            let reads = physical_reads(&sql);
            if bound.into_iter().any(|(target, count)| {
                #original_src || #count_src
            }) {
                return Err("SQLX: ambiguous or shadowed table binding".into());
            }
        }
        Ok(sql)
    });
    check(text(&actual) == text(expected), "read walker concrete")?;

    println!(
        r#"import ReadTreeInput

/- Generated by --read-tree from the scope-aware SQL table walker. -/
namespace ReadTree
open PhysicalRead

def enter (recursive : Bool) (defs : List (String × List Visit)) (body : List Visit) :=
  let names := defs.map Prod.fst
  (defs.mapIdx fun i d =>
    d.2.map (under ⟨names, recursive, some i⟩)).flatten ++
    body.map (under ⟨names, recursive, none⟩)

def emit : Tree → List Visit
  | .leaf t => [⟨t, []⟩]
  | .seq xs => xs.flatMap emit
  | .scope recFlag defs body =>
    enter recFlag (defs.map fun d => (d.1, emit d.2)) (emit body)

decreasing_by
  all_goals simp_wf
  all_goals
    first
    | omega
    | have := List.sizeOf_lt_of_mem (by assumption : d ∈ defs)
      cases d
      simp_all
      omega
    | exact Nat.lt_trans (List.sizeOf_lt_of_mem (by assumption)) (by omega)

def lower : Fields → List Tree
  | .query body orders lim pipes => body ++ {orders} ++ {lim} ++ pipes
  | .assertion condition payload => condition ++ {payload}
  | .order key collation => key ++ {collation}
  | .limit count offset => count ++ {offset}
  | .star qualifier replace => qualifier ++ {replace}
  | .grouping nested => {nested}
  | .window parts order starts ends => parts ++ order ++ starts ++ {ends}
  | .pivot aggregates key values => aggregates ++ {values} ++ key
  | .unpivot keys => {keys}
  | .select items sources filters groups windows => items ++ sources ++ filters ++ groups ++ {windows}
  | .table times sample callback => {times} ++ sample ++ callback
  | .call having args order limit over => args ++ having ++ order ++ limit ++ {over}
  | .extract part value zone => part ++ value ++ {zone}

def bindOk (old new : Trace) (bindings : List (String × Nat)) :=
  bindings.all fun (target, expected) =>
    let n := reads new target
    {original} && {count}

end ReadTree"#
    );
    Ok(())
}
