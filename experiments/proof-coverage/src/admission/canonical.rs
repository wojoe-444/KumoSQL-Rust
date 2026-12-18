//! Success projection of the canonical exit of `static_proof_with` and of the
//! successful exits of `prove_queries_within`. `prove_queries_within` is
//! matched token for token. In `static_proof_with` everything up to and
//! including the canonical exit is matched with the ordered-mode test and the
//! equality test as slots; only those two guards are translated. Every other
//! change fails closed. `canonicalize_query`, the closed, static, conditional
//! and counterexample results are parameters.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, ItemFn, Stmt};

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
            "opts . ignore_row_order" => "unordered",
            "l . order_by . is_empty ()" => "(!sorted l)",
            "r . order_by . is_empty ()" => "(!sorted r)",
            "lc . text == rc . text" => "(lt == rt)",
            "lc . query == rc . query" => "(lq == rq)",
            "lc . text != rc . text" => "(lt != rt)",
            "lc . query != rc . query" => "(lq != rq)",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported Rust in canonical guard {}", text(e)).into()),
        }
        .into()),
    }
}

pub fn run() -> Result<()> {
    let smt = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/smt.rs")?)?;
    let within: ItemFn = syn::parse_quote!(
        fn prove_queries_within(
            l: &Query,
            r: &Query,
            opts: &SmtOptions,
            forms: CheckedForms,
        ) -> SmtEquivalenceResult {
            let CheckedForms {
                mut assumptions,
                fd,
                structural_only,
            } = forms;
            let fd = fd.as_ref();
            if opts.ignore_row_order {
                if let Some(reason) = crate::closed::prove_closed(l, r, opts.compare_names) {
                    return SmtEquivalenceResult {
                        status: SmtStatus::Proven,
                        reason,
                        method: Some("closed query evaluation".into()),
                        counterexample: None,
                        assumptions: crate::util::dedup(assumptions.into_iter().chain([
                            crate::admission::CLOSED_EVALUATION_NOTE.to_string(),
                            ERRORS_ASSUMPTION.to_string(),
                        ])),
                        conditions: Vec::new(),
                        diagnostics: Vec::new(),
                        normalized_left: None,
                        normalized_right: None,
                        timed_out: false,
                        unsupported: false,
                    };
                }
            }
            let (pl, pr) = fd.map_or((l, r), |f| (&f.0, &f.1));
            let proof_opts = SmtOptions {
                exact_arithmetic: opts.exact_arithmetic && !structural_only,
                ..*opts
            };
            let proof = static_proof(pl, pr, opts.schema, &proof_opts);
            if proof.proven {
                assumptions.extend(proof.assumptions);
                if let Some((_, _, premises)) = fd {
                    assumptions.extend(premises.iter().cloned());
                }
                assumptions.push(ERRORS_ASSUMPTION.to_string());
                if let Some(schema) = opts.schema {
                    if assumptions.iter().any(|a| a.contains("(declared")) {
                        assumptions.extend(schema.notes());
                    }
                }
                let mut diagnostics = proof.diagnostics;
                if l.limit.is_some() {
                    diagnostics.push(
                        "both apply the same ORDER BY ... LIMIT: rows tied on the ordering may be picked differently, as on any two runs of either query"
                            .to_string(),
                    );
                }
                return SmtEquivalenceResult {
                    status: SmtStatus::Proven,
                    reason: proof.reason,
                    method: Some(proof.method),
                    counterexample: None,
                    assumptions: crate::util::dedup(assumptions),
                    conditions: Vec::new(),
                    diagnostics,
                    normalized_left: proof.normalized.as_ref().map(|n| n.0.clone()),
                    normalized_right: proof.normalized.as_ref().map(|n| n.1.clone()),
                    timed_out: false,
                    unsupported: false,
                };
            }
            let mut result = SmtEquivalenceResult::unknown(proof.reason.clone());
            result.unsupported = proof.unsupported;
            result.diagnostics = proof.diagnostics.clone();
            result.normalized_left = proof.normalized.as_ref().map(|n| n.0.clone());
            result.normalized_right = proof.normalized.as_ref().map(|n| n.1.clone());
            if structural_only {
                result.reason = AGGREGATION_ORDER.into();
                return result;
            }
            let found = if opts.counterexamples {
                find_counterexample(l, r, opts.schema, &opts.search, Comparison::Equal)
            } else {
                None
            };
            if let Some(f) = &found {
                result.status = SmtStatus::NotEquivalent;
                result.reason = "a database on which the queries return different rows was found and checked by evaluation".into();
                result.method = Some("bounded counterexample search".into());
                result.counterexample = Some(Counterexample::from_found(f));
            }
            if opts.conditional {
                if let Some((conditions, extra)) = conditional_proof(l, r, opts, found.as_ref()) {
                    if found.is_none() {
                        result.status = SmtStatus::ProvenConditionally;
                        result.reason = format!(
                            "equivalent on every database meeting {} condition(s)",
                            conditions.len()
                        );
                        result.method = Some("conditional canonical proof".into());
                        assumptions.extend(extra);
                        assumptions.push(ERRORS_ASSUMPTION.to_string());
                        result.assumptions = crate::util::dedup(assumptions);
                    }
                    result.conditions = conditions;
                }
            }
            result
        }
    );
    let body = function(&smt, "", "prove_queries_within", &text(&within.sig))?;
    check(text(body) == text(&within.block), "prove_queries_within")?;

    let both: ItemFn = syn::parse_quote!(
        fn static_proof(
            l: &Query,
            r: &Query,
            schema: Option<&ProverSchema>,
            opts: &SmtOptions,
        ) -> StaticProof {
            let plain = static_proof_with(l, r, schema, opts, false);
            if plain.proven {
                return plain;
            }
            // a second reading that also takes the columns a WHERE equality fixes as constants
            let fixed = static_proof_with(l, r, schema, opts, true);
            if fixed.proven {
                fixed
            } else {
                plain
            }
        }
    );
    let body = function(&smt, "", "static_proof", &text(&both.sig))?;
    check(text(body) == text(&both.block), "static_proof")?;

    let f = function(
        &smt,
        "",
        "static_proof_with",
        &text(quote!(
            fn static_proof_with(l: &Query, r: &Query, schema: Option<&ProverSchema>, opts: &SmtOptions, propagate_constants: bool,) -> StaticProof
        )),
    )?;
    let [prefix @ .., Stmt::Expr(Expr::If(ordered), None), Stmt::Expr(Expr::If(canonical), None)] =
        f.stmts.get(..9).ok_or("missing canonical exit")?
    else {
        return Err("missing canonical exit".into());
    };
    let (order, equal) = (&ordered.cond, &canonical.cond);
    let expected: syn::Block = syn::parse_quote!({
        let copts = CanonOptions {
            schema,
            ignore_row_order: opts.ignore_row_order,
            compare_names: opts.compare_names,
            propagate_constants,
            exact_arithmetic: opts.exact_arithmetic,
        };
        let lc = match canonicalize_query(l, &copts) {
            Ok(c) => c,
            Err(e) => {
                return StaticProof {
                    reason: format!("the left query could not be normalized conservatively: {e}"),
                    unsupported: true,
                    ..StaticProof::default()
                }
            }
        };
        let rc = match canonicalize_query(r, &copts) {
            Ok(c) => c,
            Err(e) => {
                return StaticProof {
                    reason: format!("the right query could not be normalized conservatively: {e}"),
                    unsupported: true,
                    ..StaticProof::default()
                }
            }
        };
        let normalized = Some((lc.text.clone(), rc.text.clone()));
        let mut assumptions: Vec<String> =
            crate::util::dedup(lc.assumptions.iter().chain(rc.assumptions.iter()).cloned());
        let mut diagnostics: Vec<String> = Vec::new();
        for s in lc.steps.iter().chain(rc.steps.iter()) {
            let d = format!("step: {s}");
            if !diagnostics.contains(&d) {
                diagnostics.push(d);
            }
        }
        if #order {
            return StaticProof {
                reason: "exact sequence comparison requires an explicit ORDER BY on both queries"
                    .into(),
                normalized,
                diagnostics,
                ..StaticProof::default()
            };
        }
        if #equal {
            if !opts.ignore_row_order {
                diagnostics
                    .push("rows tied on the ORDER BY keys may come back in a different order".into());
            }
            return StaticProof {
                proven: true,
                reason: "the canonical query structures match".into(),
                method: "canonical".into(),
                assumptions,
                diagnostics,
                normalized,
                unsupported: false,
            };
        }
    });
    let actual = quote!({ #(#prefix)* #ordered #canonical });
    check(text(actual) == text(expected), "canonical exit")?;
    let (order, equal) = (guard(order)?, guard(equal)?);
    println!(
        r#"import RustVerdict

/- Generated with --canonical from crates/kumosql-prover/src/smt.rs. Do not edit. -/
namespace RustCanonical
open PredicateVerdict

/-- What `prove_queries_within` reads besides the checked forms. -/
structure Exits where
  unordered : Bool
  closed : Bool
  proof : Option (List String)
  declared : List String → Bool
  notes : List String
  conditional : Option (List String)
  found : Bool

/-- The premises `fd_forms` records with the rewritten forms. -/
def premises {{Q : Type}} : Option (Q × Q × List String) → List String
  | some (_, _, ps) => ps
  | none => []

/-- `prove_queries_within`, successful verdicts only: the closed exit, a
    proven static proof, or a conditional proof with no counterexample.
    `forms` and `structural` are the assumptions and the structural-only flag
    of the checked forms, `fd` the result of `fd_forms`. -/
def within {{Q : Type}} (errors note : String) (forms : List String) (structural : Bool)
    (fd : Option (Q × Q × List String)) (e : Exits) : Option (List String) :=
  if e.unordered && e.closed then some (dedup (forms ++ [note, errors])) else
  match e.proof with
  | some xs =>
    let a := forms ++ xs ++ premises fd ++ [errors]
    some (dedup (if e.declared a then a ++ e.notes else a))
  | none =>
    if structural then none else
    match e.conditional with
    | some extra => if e.found then none else some (dedup (forms ++ extra ++ [errors]))
    | none => none

/-- The canonical exit of `static_proof_with`. `canon` is `canonicalize_query`
    under the pass's options: canonical text, canonical query and assumptions,
    or none on a refusal. `sorted q` holds when `q` has an ORDER BY. `==` on
    queries is Rust's `PartialEq`, which ignores identifier quoting. -/
def canonicalExit {{Q : Type}} [BEq Q] (canon : Q → Option (String × Q × List String))
    (sorted : Q → Bool) (unordered : Bool) (l r : Q) : Option (List String) :=
  match canon l with
  | none => none
  | some (lt, lq, la) =>
    match canon r with
    | none => none
    | some (rt, rq, ra) =>
      if {order} then none else
      if {equal} then some (dedup (la ++ ra)) else none

end RustCanonical"#
    );
    Ok(())
}
