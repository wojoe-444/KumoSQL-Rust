//! Project the immutable SQL visitor specialized to the FLOAT64 guard.
//! Match `walk_part` and the shared list of children before emitting the
//! traversal over grouped fields.
//! This trusts the grouping of Rust variants and the tags on expressions.
use super::{check, function, parts, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let guard = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/admission.rs",
    )?)?;
    let (block, keys) = super::float::visitor(&guard)?;
    let ast = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/ast.rs")?)?;
    let signature: syn::Signature =
        syn::parse_quote!(fn walk_query<V: Visitor>(query: &Query, v: &mut V));
    let actual = function(&ast, "", "walk_query", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let _ = walk_part(Part::Query(query), v);
    });
    check(text(&actual) == text(expected), "float walk walk_query")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn walk_expr<V: Visitor>(expr: &Expr, v: &mut V));
    let actual = function(&ast, "", "walk_expr", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let _ = walk_part(Part::Expr(expr), v);
    });
    check(text(&actual) == text(expected), "float walk walk_expr")?;

    // The visitor hears of each part, then its children are walked.
    let signature: syn::Signature = syn::parse_quote!(
        fn walk_part<V: Visitor>(part: Part<'_>, v: &mut V) -> ControlFlow<()>
    );
    let actual = function(&ast, "", "walk_part", &text(signature))?;
    let (ctes_src, ctes) = slot(
        &actual,
        quote!(walk_query(&cte.query, v);),
        quote!(let _ = &cte.query;),
        "ctes.flatMap walk",
        "(ctes.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        match part {
            Part::Statement(s) => v.visit_statement(s),
            Part::Query(q) => v.visit_query(q),
            Part::Factor(t) => v.visit_table_factor(t),
            Part::Expr(e) => v.visit_expr(e),
            Part::Select(s) => {
                v.visit_select(s);
                return parts::select(s, true, &mut |p| walk_part(p, v));
            }
            Part::With(with) => {
                for cte in &with.ctes {
                    #ctes_src
                    v.leave_cte(with, cte);
                }
                return ControlFlow::Continue(());
            }
            Part::TableArg(_) | Part::Label(_) => return ControlFlow::Continue(()),
        }
        part.visit_parts(&mut |p| walk_part(p, v))?;
        if let Part::Query(q) = part {
            v.leave_query(q);
        }
        ControlFlow::Continue(())
    });
    check(text(&actual) == text(expected), "float walk walk_part")?;

    let mutated = parts::walkers(parts::SHARED, parts::QUERY)?;
    parts::translated(
        "float walk",
        &mutated,
        &[
            "rhs_set",
            "qualify",
            "qualifier",
            "ends",
            "sample",
            "binary",
            "result",
            "zones",
        ],
    )?;
    let set_rhs = parts::pick(
        &mutated,
        "rhs_set",
        "rhs.flatMap walk",
        "(rhs.flatMap walk).take 0",
    );
    let qualify = parts::pick(
        &mutated,
        "qualify",
        "qualify.flatMap walk",
        "(qualify.flatMap walk).take 0",
    );
    let qualifier = parts::pick(
        &mutated,
        "qualifier",
        "qualifier.flatMap walk",
        "(qualifier.flatMap walk).take 0",
    );
    let ends = parts::pick(
        &mutated,
        "ends",
        "ends.flatMap walk",
        "(ends.flatMap walk).take 0",
    );
    let sample = parts::pick(
        &mutated,
        "sample",
        "sample.flatMap walk",
        "(sample.flatMap walk).take 0",
    );
    let rhs = parts::pick(
        &mutated,
        "binary",
        "rhs.flatMap walk",
        "(rhs.flatMap walk).take 0",
    );
    let result = parts::pick(
        &mutated,
        "result",
        "result.flatMap walk",
        "(result.flatMap walk).take 0",
    );
    let zones = parts::pick(
        &mutated,
        "zones",
        "zones.flatMap walk",
        "(zones.flatMap walk).take 0",
    );

    let signature: syn::Signature = syn::parse_quote!(fn exprs(&self) -> Vec<&Expr>);
    let actual = function(&ast, "MatchRecognize", "exprs", &text(signature))?;
    let (collate_src, collate) = slot(
        &actual,
        quote!(out.extend(order.collate.iter());),
        quote!(out.extend(order.collate.iter().take(0));),
        "collate.flatMap walk",
        "(collate.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        let mut out: Vec<&Expr> = self.partition_by.iter().collect();
        for order in &self.order_by {
            out.push(&order.expr);
            #collate_src
        }
        out.extend(self.measures.iter().map(|(e, _)| e));
        out.extend(self.define.iter().map(|(_, e)| e));
        out.extend(self.options.iter().map(|o| &o.value));
        out
    });
    check(text(&actual) == text(expected), "float walk MatchRecognize")?;

    let signature: syn::Signature = syn::parse_quote!(fn exprs(&self) -> Vec<&Expr>);
    let actual = function(&ast, "Align", "exprs", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let mut out = vec![&self.period];
        out.extend(self.origin.iter());
        out.extend(self.partition_by.iter().map(|p| &p.expr));
        out.extend(self.metrics.iter().map(|m| &m.expr));
        out
    });
    check(text(&actual) == text(expected), "float walk Align")?;

    println!(
        r#"import FloatWalkInput

/- Generated with --float-walk. Only the conjunction of callbacks matters.
   Group pipe-specific visit_query checks with the corresponding pipe. -/
namespace FloatWalk
open FloatGuard

def walk : Node → List Event
  | .query ctes body orders counts offsets pipes =>
    {ctes} ++ body.flatMap walk ++ orders.flatMap walk ++ counts.flatMap walk ++
      offsets.flatMap walk ++ pipes.flatMap walk
  | .setOp lhs rhs => lhs.flatMap walk ++ {set_rhs}
  | .select items sources filters groups having qualify windows =>
    items.flatMap walk ++ sources.flatMap walk ++ filters.flatMap walk ++ groups.flatMap walk ++
      having.flatMap walk ++ {qualify} ++ windows.flatMap walk
  | .star qualifier replacements => {qualifier} ++ replacements.flatMap walk
  | .order value collate => value.flatMap walk ++ collate.flatMap walk
  | .window parts orders starts ends =>
    parts.flatMap walk ++ orders.flatMap walk ++ starts.flatMap walk ++ {ends}
  | .fromItem relation joins => relation.flatMap walk ++ joins.flatMap walk
  | .join relation condition => relation.flatMap walk ++ condition.flatMap walk
  | .table times sample => .table :: (times.flatMap walk ++ sample.flatMap walk)
  | .derived sub sample => .derived :: (sub.flatMap walk ++ {sample})
  | .nestedJoin sources => .join :: sources.flatMap walk
  | .otherFactor contents => .otherFactor :: contents.flatMap walk
  | .pipeCall args => {block} ++ args.flatMap walk
  | .unpivot keys => {keys}
  | .patternSpec parts orders measures defs opts =>
    parts.flatMap walk ++ orders.flatMap walk ++ measures.flatMap walk ++
      defs.flatMap walk ++ opts.flatMap walk
  | .patternOrder value collate => value.flatMap walk ++ {collate}
  | .call name args having orders limits windows =>
    .call name :: (args.flatMap walk ++ having.flatMap walk ++ orders.flatMap walk ++
      limits.flatMap walk ++ windows.flatMap walk)
  | .binary divide lhs rhs =>
    (if divide then .division else .otherBinary) :: (lhs.flatMap walk ++ {rhs})
  | .caseArm condition result => condition.flatMap walk ++ {result}
  | .cast target operand formats zones =>
    .cast target :: (operand.flatMap walk ++ formats.flatMap walk ++ {zones})
  | .expr event args => event :: args.flatMap walk
  | .group contents => contents.flatMap walk

end FloatWalk"#
    );
    Ok(())
}
