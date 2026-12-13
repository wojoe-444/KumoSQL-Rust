//! Translate the containment policy separately from query proof search.
//! Holes in the checked statement templates are extracted from the AST.
//! The binding and parsing results enter Lean as an optional paired shape.
use super::{boolean, check, domain, function, refusal_guard, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, File, Stmt};

pub mod filter;
mod steps;

fn init(stmt: &Stmt) -> Result<&Expr> {
    let Stmt::Local(local) = stmt else {
        return Err("expected local binding".into());
    };
    Ok(&local.init.as_ref().ok_or("missing initializer")?.expr)
}

fn outcome(expr: &Expr) -> Result<&'static str> {
    match text(expr).as_str() {
        "ProofOutcome :: Conditional" => Ok(".conditional"),
        "ProofOutcome :: Unconditional" => Ok(".unconditional"),
        "ProofOutcome :: WitnessedDifference" => Ok(".witness"),
        "ProofOutcome :: Scoped" => Ok(".scoped"),
        "ProofOutcome :: Unresolved" => Ok(".unresolved"),
        _ => Err("unexpected containment outcome".into()),
    }
}

fn assessment(file: &File) -> Result<String> {
    let block = function(
        file,
        "",
        "assess_containment",
        &text(quote!(
            fn assess_containment(narrow: &str, broad: &str, result: &ContainmentResult, schema: Option<&ProverSchema>,) -> ContainmentAssessment
        )),
    )?;
    let [obs, _, _, _, _, shape, _, status, _] = block.stmts.as_slice() else {
        return Err("unsupported assessment statements".into());
    };
    let Expr::Struct(o) = init(obs)? else {
        return Err("missing observation".into());
    };
    let mut fields = o.fields.iter();
    let names = &fields.nth(1).ok_or("missing names flag")?.expr;
    let types = &fields.next().ok_or("missing types flag")?.expr;
    let Expr::Match(pair) = init(shape)? else {
        return Err("missing pair".into());
    };
    let Some(Expr::Call(call)) = pair.arms.first().map(|arm| &*arm.body) else {
        return Err("missing shape call".into());
    };
    let same = call.args.last().ok_or("missing identity flag")?;
    let Expr::Match(m) = init(status)? else {
        return Err("missing assessment match".into());
    };
    let [_, _, _, _, success] = m.arms.as_slice() else {
        return Err("unexpected assessment arms".into());
    };
    let Expr::Tuple(t) = &*success.body else {
        return Err("unexpected contained result".into());
    };
    let clean = t.elems.first().ok_or("missing contained outcome")?;
    let expected: syn::Block = syn::parse_quote!({
        let observation = ContainmentObservation {
            semantics: result.semantics,
            names: #names,
            types: #types,
        };
        let paired = crate::sqlx::Input::pair(narrow, broad).ok();
        let bound = match (&paired, schema) {
            (Some((n, _)), Some(s)) => n.schema(s),
            _ => None,
        };
        let schema = bound.as_ref().or(schema);
        let (narrow_sql, broad_sql) = match &paired {
            Some((n, b)) => (n.sql.to_string(), b.sql.to_string()),
            None => (narrow.to_string(), broad.to_string()),
        };
        let shape = match (
            kumosql_sql::parse_query(&narrow_sql),
            kumosql_sql::parse_query(&broad_sql),
        ) {
            (Ok(n), Ok(b)) if paired.is_some() => Structure::pair(&n, &b, schema, #same),
            _ => Structure::default(),
        };
        let premises = shape.premises(schema, &result.assumptions);
        let (outcome, unresolved) = match result.status {
            ContainmentStatus::NotContained => (ProofOutcome::WitnessedDifference, None),
            ContainmentStatus::Unknown if result.unsupported => {
                (ProofOutcome::Unresolved, Some(UnresolvedCause::Unsupported))
            }
            ContainmentStatus::Unknown => (
                ProofOutcome::Unresolved,
                Some(UnresolvedCause::Inconclusive),
            ),
            ContainmentStatus::Contained
                if premises.iter().any(|p| p.discharge == Discharge::External) =>
            {
                (ProofOutcome::Conditional, None)
            }
            ContainmentStatus::Contained => (#clean, None),
        };
        ContainmentAssessment {
            outcome,
            direction: ContainmentDirection::NarrowWithinBroad,
            observation,
            method: result.method.clone(),
            premises,
            unresolved,
            deterministic: shape.deterministic,
            deterministic_given_facts: shape.deterministic_given_facts,
        }
    });
    check(text(&block) == text(expected), "assess_containment")?;
    Ok(format!(
        "def signals (pair : Option Shape) : Signals :=
  match pair with
  | some s => ⟨{}, s.cannotFail, s.noFloat⟩
  | none => ⟨false, false, false⟩

def assess (registry : Registry) (note : String) (pair : Option Shape) (r : Report) :
    Directional.Assessment :=
  let ps := classify (signals pair) registry note r.assumptions
  let result : Outcome := match r.status with
    | .refuted => .witness
    | .unknown => .unresolved
    | .contained => if ps.any (fun x => x.discharge == .external) then .conditional else {}
  ⟨result, r.mode, {}, {}, pair.any Shape.deterministic, pair.any Shape.givenFacts, ps⟩
",
        boolean(same)?,
        outcome(clean)?,
        boolean(names)?,
        boolean(types)?
    ))
}

fn decision(file: &File) -> Result<String> {
    let block = function(
        file,
        "",
        "decide_containment",
        &text(quote!(
            fn decide_containment(assessment: &ContainmentAssessment, policy: &ContainmentPolicy,) -> Admission
        )),
    )?;
    let [_, _, Stmt::Expr(Expr::Match(m), None), _, _, mode, columns, scope, ties, _, _, _, _, _] =
        block.stmts.as_slice()
    else {
        return Err("unsupported containment decision sequence".into());
    };
    let Some(Expr::Block(arm)) = m.arms.first().map(|arm| &*arm.body) else {
        return Err("missing witness arm".into());
    };
    let [Stmt::Expr(Expr::Return(ret), _)] = arm.block.stmts.as_slice() else {
        return Err("missing witness return".into());
    };
    let Some(Expr::If(branch)) = ret.expr.as_deref() else {
        return Err("missing witness guard".into());
    };
    let witness = &branch.cond;
    let full = init(columns)?;
    let expected: syn::Block = syn::parse_quote!({
        let proved = assessment.observation.semantics;
        let needed = policy.semantics;
        match assessment.outcome {
            ProofOutcome::WitnessedDifference => {
                return if #witness {
                    Admission::refuse(AdmissionReason::new(
                        AdmissionCode::Witness,
                        match proved {
                            ContainmentSemantics::Bag => {
                                "a checked database on which narrow returns a row more often than broad"
                            }
                            ContainmentSemantics::Set => {
                                "a checked database on which narrow returns a row broad does not return"
                            }
                        },
                    ))
                } else {
                    Admission::refuse(AdmissionReason::new(
                        AdmissionCode::OutOfScope,
                        "the witness refutes bag containment only: set containment was not decided",
                    ))
                };
            }
            ProofOutcome::Unresolved => {
                let (code, detail) = match assessment.unresolved {
                    Some(UnresolvedCause::Unsupported) => (
                        AdmissionCode::Unsupported,
                        "the prover does not support the input",
                    ),
                    Some(UnresolvedCause::TimedOut) => {
                        (AdmissionCode::TimedOut, "the time budget ran out")
                    }
                    _ => (AdmissionCode::Inconclusive, "neither proved nor refuted"),
                };
                return Admission::refuse(AdmissionReason::new(code, detail));
            }
            _ => {}
        }
        let mut refusals: Vec<AdmissionReason> = Vec::new();
        let mut relied: Vec<AdmissionReason> = Vec::new();
        #mode
        let full_columns = #full;
        #scope
        #ties
        check_premises(
            &assessment.premises,
            &policy.admission,
            &mut refusals,
            &mut relied,
        );
        if !refusals.is_empty() {
            return Admission {
                permitted: false,
                reasons: refusals,
            };
        }
        let mut reasons = vec![AdmissionReason::new(
            AdmissionCode::Proven,
            format!(
                "a {} proof that narrow is within broad as {}s, by column position{}",
                assessment.outcome.as_str(),
                proved.as_str(),
                if relied.is_empty() {
                    String::new()
                } else {
                    ", whose premises the policy authorizes".to_string()
                }
            ),
        )];
        reasons.extend(relied);
        Admission {
            permitted: true,
            reasons,
        }
    });
    check(text(&block) == text(expected), "decide_containment")?;
    Ok(format!(
        "def witnessApplies (proved needed : Mode) : Bool :=
  {}

def authorize (a : Directional.Assessment) (policy : Request) : Bool :=
  if a.outcome == .witness then false else
  if a.outcome == .unresolved then false else
  if {} then false else
  let fullColumns := {}
  if {} then false else
  if {} then false else
  (collect policy.admission action a.premises).refusals.isEmpty
",
        boolean(witness)?,
        refusal_guard(mode)?,
        boolean(full)?,
        refusal_guard(scope)?,
        refusal_guard(ties)?
    ))
}

pub fn run() -> Result<()> {
    let shared = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/admission.rs",
    )?)?;
    let wrapper = function(
        &shared,
        "Structure",
        "premises",
        &text(
            quote!(fn premises(&self, schema: Option<&ProverSchema>, texts: &[String]) -> Vec<Premise>),
        ),
    )?;
    check(
        text(wrapper) == text(quote!({ self.classify(&Registry::new(schema), texts) })),
        "containment premise lookup",
    )?;
    let file = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/containment.rs",
    )?)?;
    domain(&file, "ContainmentSemantics", "Bag,Set")?;
    domain(&file, "ContainmentStatus", "Contained,NotContained,Unknown")?;
    let implies = function(
        &file,
        "ContainmentSemantics",
        "implies",
        &text(quote!(fn implies(self, needed: ContainmentSemantics) -> bool)),
    )?;
    let [Stmt::Expr(expr, None)] = implies.stmts.as_slice() else {
        return Err("expected mode implication".into());
    };
    print!(
        "import ContainmentInput
import ContainmentRules
import RustAdmission

/- Generated by the development scanner with --containment. -/
namespace Directional
open Containment RustAdmission ProofAdmission

def covers (proved needed : Mode) : Bool :=
  {}

{}
{}
{}
end Directional
",
        boolean(expr)?,
        assessment(&file)?,
        decision(&file)?,
        steps::translate(&file)?
    );
    Ok(())
}
