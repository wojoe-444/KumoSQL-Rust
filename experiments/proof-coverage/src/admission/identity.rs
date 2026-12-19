//! Success projection for the dynamic branch of prove_equivalent.
//! Treat every non-Proven result as None. Validation, nondeterminism
//! evidence, inferred columns and parsed AST values are separate inputs.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{visit::Visit, Expr, File, ItemFn, LitStr};

fn pin(file: &File, owner: &str, expected: ItemFn) -> Result<()> {
    let name = expected.sig.ident.to_string();
    let body = function(file, owner, &name, &text(&expected.sig))?;
    check(text(body) == text(expected.block), &name)
}

fn source(name: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(format!(
        "crates/kumosql-prover/src/{name}.rs"
    ))?)?)
}

#[derive(Default)]
struct Parts<'a> {
    guards: Vec<&'a Expr>,
    strings: Vec<&'a LitStr>,
}

impl<'a> Visit<'a> for Parts<'a> {
    fn visit_expr_if(&mut self, node: &'a syn::ExprIf) {
        self.guards.push(&node.cond);
        syn::visit::visit_expr_if(self, node);
    }
    fn visit_lit_str(&mut self, node: &'a LitStr) {
        self.strings.push(node);
    }
}

fn parts<'a>(file: &'a File, name: &str) -> Result<Parts<'a>> {
    let mut out = Parts::default();
    let item = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(f) if f.sig.ident == name => Some(f),
            _ => None,
        })
        .ok_or("missing identity function")?;
    out.visit_block(&item.block);
    Ok(out)
}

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
            "blocking . is_empty ()" => "blocking.isEmpty",
            "structural_only" => "structural",
            "opts . exact_arithmetic" => "o.exact",
            "opts . compare_names" => "o.names",
            "ln . len () != rn . len ()" => "(a.length != b.length)",
            "ln . len () == rn . len ()" => "(a.length == b.length)",
            "ln . iter () . all (| n | ! n . is_empty ())" => r#"(a.all (fun n => n != ""))"#,
            "rn . iter () . all (| n | ! n . is_empty ())" => r#"(b.all (fun n => n != ""))"#,
            "ln != rn" => "(a != b)",
            "ln == rn" => "(a == b)",
            "l != r" => "q ≠ r",
            "l == r" => "q = r",
            "false" => "false",
            "true" => "true",
            _ => return Err(format!("unsupported identity guard {}", text(e)).into()),
        }
        .into()),
    }
}

pub fn run() -> Result<()> {
    let smt = source("smt")?;
    let equivalence = source("equivalence")?;
    let sqlx = source("sqlx")?;
    // Share the static-pair filter and both registry branches with schema binding.
    let admission = source("admission")?;
    super::sqlx::fallback(&sqlx, &admission)?;
    pin(
        &admission,
        "Structure",
        syn::parse_quote!(
            fn premises(&self, schema: Option<&ProverSchema>, texts: &[String]) -> Vec<Premise> {
                self.classify(&Registry::new(schema), texts)
            }
        ),
    )?;
    let forms = parts(&smt, "checked_forms")?;
    let [_, blocking, _, structural, exact, _, arity, names, _] = forms.guards.as_slice() else {
        return Err("unsupported checked_forms control flow".into());
    };
    let identity = parts(&smt, "dynamic_identity_within")?;
    let [unequal] = identity.guards.as_slice() else {
        return Err("unsupported identity guard".into());
    };
    let [_, _, label, _] = identity.strings.as_slice() else {
        return Err("unsupported identity literals".into());
    };
    let premise = label.value();
    check(
        premise.bytes().all(|c| matches!(c, b' '..=b'~')),
        "dynamic premise",
    )?;
    pin(
        &smt,
        "SmtEquivalenceResult",
        syn::parse_quote!(
            fn unknown(reason: impl Into<String>) -> Self {
                SmtEquivalenceResult {
                    status: SmtStatus::Unknown,
                    reason: reason.into(),
                    method: None,
                    counterexample: None,
                    assumptions: Vec::new(),
                    conditions: Vec::new(),
                    diagnostics: Vec::new(),
                    normalized_left: None,
                    normalized_right: None,
                    timed_out: false,
                    unsupported: false,
                }
            }
        ),
    )?;
    pin(
        &smt,
        "",
        syn::parse_quote!(
            fn check_inputs(
                l: &Query,
                r: &Query,
                opts: &SmtOptions,
            ) -> Result<Vec<String>, Box<SmtEquivalenceResult>> {
                checked_forms(l, r, opts, false, &[]).map(|forms| forms.assumptions)
            }
        ),
    )?;
    pin(
        &smt,
        "",
        syn::parse_quote!(fn checked_forms(
            l: &Query,
            r: &Query,
            opts: &SmtOptions,
            simplify: bool,
            keys: &[crate::tie_determinism::SqlxKey],
        ) -> Result<CheckedForms, Box<SmtEquivalenceResult>> {
            let mut structural_only = false;
            for (query, side) in [(l, "left"), (r, "right")] {
                structural_only |=
                    crate::input_checks::check(query, opts.schema, side).map_err(|reason| {
                        let mut out = SmtEquivalenceResult::unknown(reason);
                        out.unsupported = true;
                        Box::new(out)
                    })?;
            }
            let fd = if simplify { fd_forms(l, r, opts) } else { None };
            let (pl, pr) = fd.as_ref().map_or((l, r), |f| (&f.0, &f.1));
            let (lb, la) = nondeterminism_with_keys(pl, opts.schema, opts.same_tie_breaking, keys);
            let (rb, ra) = nondeterminism_with_keys(pr, opts.schema, opts.same_tie_breaking, keys);
            let blocking: Vec<String> = crate::util::dedup(lb.into_iter().chain(rb));
            if #blocking {
                let mut out = SmtEquivalenceResult::unknown(
                    "nondeterministic value or row selection was not proven stable",
                );
                out.diagnostics = blocking;
                if out
                    .diagnostics
                    .iter()
                    .any(|d| TIE_HINT_FOR.iter().any(|p| d.starts_with(p)))
                {
                    out.diagnostics.push(TIE_HINT.to_string());
                }
                return Err(Box::new(out));
            }
            let mut assumptions: Vec<String> = crate::util::dedup(la.into_iter().chain(ra));
            if #structural {
                assumptions.push(crate::canonical::FLOAT_AGGREGATION_ASSUMPTION.to_string());
            }
            if #exact {
                assumptions.push(crate::exact::EXACT_ARITHMETIC_ASSUMPTION.to_string());
            }

            if let (Some(ln), Some(rn)) = (output_columns(l), output_columns(r)) {
                if #arity {
                    let mut out = SmtEquivalenceResult::unknown(format!(
                        "the queries return {} and {} columns",
                        ln.len(),
                        rn.len()
                    ));
                    out.status = SmtStatus::NotEquivalent;
                    return Err(Box::new(out));
                }
                if #names {
                    if ln.iter().zip(&rn).enumerate().any(|(i, (a, b))| {
                        a != b
                            && (crate::input_checks::unresolved_label(l, i, opts.schema)
                                || crate::input_checks::unresolved_label(r, i, opts.schema))
                    }) {
                        return Err(Box::new(SmtEquivalenceResult::unknown(
                            "cannot validate differing implicit output names without declared columns",
                        )));
                    }
                    let mut out = SmtEquivalenceResult::unknown(format!(
                        "the queries name their output columns differently ({} vs {})",
                        ln.join(", "),
                        rn.join(", ")
                    ));
                    out.status = SmtStatus::NotEquivalent;
                    return Err(Box::new(out));
                }
            }
            Ok(CheckedForms {
                assumptions,
                fd,
                structural_only,
            })
        }),
    )?;
    pin(
        &smt,
        "",
        syn::parse_quote!(fn dynamic_identity_within(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult {
            if #unequal {
                return SmtEquivalenceResult::unknown(crate::sqlx::DYNAMIC);
            }
            let mut out = match check_inputs(l, r, opts) {
                Ok(assumptions) => {
                    let mut out = SmtEquivalenceResult::unknown("the queries are identical");
                    out.status = SmtStatus::Proven;
                    out.method = Some("identical".into());
                    out.assumptions = assumptions;
                    out.assumptions.push(
                        #label
                            .into(),
                    );
                    out
                }
                Err(refusal) => *refusal,
            };
            out.diagnostics.push("masked SQLX expression".into());
            out
        }),
    )?;

    // An unsuccessful parse or input check cannot yield public success.
    pin(
        &equivalence,
        "EquivalenceResult",
        syn::parse_quote!(
            fn unknown(reason: impl Into<String>) -> Self {
                EquivalenceResult {
                    status: EquivalenceStatus::Unknown,
                    reason: reason.into(),
                    proof_method: None,
                    assumptions: Vec::new(),
                    diagnostics: Vec::new(),
                    verifier_sql: None,
                    normalized_left: None,
                    normalized_right: None,
                    left_fingerprint: None,
                    right_fingerprint: None,
                    counterexample: None,
                    conditions: Vec::new(),
                    timed_out: false,
                    conditional_assumptions: Vec::new(),
                    unsupported: false,
                    unknown_reason: None,
                }
            }
        ),
    )?;
    pin(
        &equivalence,
        "EquivalenceResult",
        syn::parse_quote!(
            fn unsupported(reason: impl Into<String>) -> Self {
                EquivalenceResult {
                    unsupported: true,
                    ..EquivalenceResult::unknown(reason)
                }
            }
        ),
    )?;
    let unknown = quote!(EquivalenceStatus::Unknown);
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn prove_parsed(
                l: &Query,
                r: &Query,
                opts: &ProveOptions,
                dynamic: bool,
                keys: &[crate::tie_determinism::SqlxKey],
            ) -> EquivalenceResult {
                let (smt, allow_fallback) = if dynamic {
                    (crate::smt::dynamic_identity(l, r, &opts.smt()), false)
                } else {
                    prove_queries_with_keys(l, r, &opts.smt(), keys)
                };
                let mut out = EquivalenceResult {
                    status: match smt.status {
                        SmtStatus::Proven => EquivalenceStatus::Proven,
                        SmtStatus::NotEquivalent => EquivalenceStatus::NotEquivalent,
                        SmtStatus::ProvenConditionally | SmtStatus::Unknown => #unknown,
                    },
                    reason: smt.reason.clone(),
                    proof_method: smt.method.clone(),
                    assumptions: smt.assumptions.clone(),
                    diagnostics: smt.diagnostics.clone(),
                    verifier_sql: None,
                    left_fingerprint: smt.normalized_left.as_deref().map(fingerprint),
                    right_fingerprint: smt.normalized_right.as_deref().map(fingerprint),
                    normalized_left: smt.normalized_left.clone(),
                    normalized_right: smt.normalized_right.clone(),
                    counterexample: smt.counterexample.clone(),
                    conditions: smt.conditions.clone(),
                    timed_out: smt.timed_out,
                    conditional_assumptions: Vec::new(),
                    unsupported: smt.unsupported,
                    unknown_reason: None,
                };
                if smt.status == SmtStatus::ProvenConditionally {
                    out.reason = format!(
                        "not proven unconditionally; {} (see conditions)",
                        smt.reason
                    );
                    out.conditional_assumptions = std::mem::take(&mut out.assumptions);
                }
                if allow_fallback {
                    if let Some(oracle) = &opts.oracle {
                        consult_oracle(l, r, opts, oracle.as_ref(), &mut out);
                    }
                }
                if out.status == EquivalenceStatus::Unknown {
                    out.unknown_reason = Some(reason_of(&out, Some((l, r)), "query"));
                }
                out
            }
        ),
    )?;
    // The public entry points only attach a typed reason to an unknown result: `settle` never
    // changes a status, so the verdict of `prove_equivalent_inner` is the public verdict.
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn prove_equivalent(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
                let result = prove_equivalent_inner(left, right, opts);
                settle(result, left, right, opts.extended_syntax)
            }
        ),
    )?;
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn settle(
                mut result: EquivalenceResult,
                left: &str,
                right: &str,
                extended: bool,
            ) -> EquivalenceResult {
                if result.status == EquivalenceStatus::Unknown && result.unknown_reason.is_none() {
                    let pair = parse_pair(left, right, extended);
                    result.unknown_reason = Some(reason_of(
                        &result,
                        pair.as_ref().map(|(l, r)| (l, r)),
                        "query",
                    ));
                }
                result
            }
        ),
    )?;
    pin(
        &equivalence,
        "",
        syn::parse_quote!(
            fn prove_equivalent_inner(
                left: &str,
                right: &str,
                opts: &ProveOptions,
            ) -> EquivalenceResult {
                let (left, right) = match Input::pair(left, right) {
                    Ok(pair) => pair,
                    Err(reason) => return EquivalenceResult::unsupported(reason),
                };
                let l = match single_query(&left.sql, "left", opts.extended_syntax) {
                    Ok(q) => q,
                    Err(e) => return EquivalenceResult::unsupported(e),
                };
                let r = match single_query(&right.sql, "right", opts.extended_syntax) {
                    Ok(q) => q,
                    Err(e) => return EquivalenceResult::unsupported(e),
                };
                let bound = bound_options(&left, opts);
                let mut result = prove_parsed(
                    &l,
                    &r,
                    bound.as_ref().unwrap_or(opts),
                    left.dynamic,
                    &left.output_keys(),
                );
                if !left.interpolated() {
                    result.verifier_sql = build_bag_verifier_sql(&left.sql, &right.sql);
                }
                left.restore_equivalence(&mut result);
                result
            }
        ),
    )?;
    pin(
        &sqlx,
        "Input < 'a >",
        syn::parse_quote!(
            fn restore_assumptions(&self, assumptions: &mut [String]) {
                for fact in assumptions {
                    *fact = self.restore(std::mem::take(fact));
                }
            }
        ),
    )?;
    pin(
        &sqlx,
        "Input < 'a >",
        syn::parse_quote!(
            fn restore_equivalence(&self, out: &mut crate::EquivalenceResult) {
                if self.interpolated() {
                    self.restore_assumptions(&mut out.assumptions);
                    self.restore_assumptions(&mut out.conditional_assumptions);
                    out.normalized_left = out.normalized_left.take().map(|s| self.restore(s));
                    out.normalized_right = out.normalized_right.take().map(|s| self.restore(s));
                    out.left_fingerprint =
                        out.normalized_left.as_deref().map(crate::util::fingerprint);
                    out.right_fingerprint = out
                        .normalized_right
                        .as_deref()
                        .map(crate::util::fingerprint);
                    out.counterexample = out.counterexample.take().map(|w| self.restore_witness(w));
                    self.restore_conditions(&mut out.conditions);
                }
            }
        ),
    )?;

    println!(
        r#"import IdentityInput

/- Projection of the dynamic candidate before deadline settlement. -/
namespace DynamicIdentity
open PremiseRegistry RustSqlx

def assumption := {premise:?}

open PredicateVerdict

def outputRefused (o : Options) (l r : Side) : Bool :=
  match l.columns, r.columns with
  | some a, some b =>
    {arity} ||
      {names}
  | _, _ => false

def checks (o : Options) (l r : Side) : Option (List String) := do
  let ls ← l.validation
  let rs ← r.validation
  let structural := ls || rs
  let blocking := dedup (l.blockers ++ r.blockers)
  if {blocking} then return ← none
  let assumptions := dedup (l.assumptions ++ r.assumptions)
  let assumptions := if {structural} then assumptions ++ [FLOAT_AGGREGATION_ASSUMPTION] else assumptions
  let assumptions := if {exact} then assumptions ++ [EXACT_ARITHMETIC_ASSUMPTION] else assumptions
  if outputRefused o l r then none else some assumptions

def dynamic {{α : Type}} [DecidableEq α] (q r : α) (o : Options) (a b : Side) :=
  if {unequal} then none else
    (checks o a b).map fun xs => xs ++ [assumption]

def route {{α : Type}} [DecidableEq α] (l r : Prepared) (x y : Option α)
    (o : Options) (a b : Side) : Option (List String) := do
  guard (pair l r && l.dynamic)
  let q ← x
  let t ← y
  let labels ← dynamic q t o a b
  return if interpolated l then labels.map (restore l.names) else labels

/-- The candidate flag permits the parser and opener tests to fail. The
    restored registry is arbitrary since the dynamic case must bypass it. -/
def selectRegistry (candidate : Bool) (l r : Prepared) (schema : Schema)
    (restored : RustAdmission.Registry) :=
  if candidate && staticQuery l && staticQuery r then restored else build schema

end DynamicIdentity"#,
        arity = guard(arity)?,
        names = guard(names)?,
        blocking = guard(blocking)?,
        structural = guard(structural)?,
        exact = guard(exact)?,
        unequal = guard(unequal)?
    );
    Ok(())
}
