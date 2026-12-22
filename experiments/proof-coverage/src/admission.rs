//! Fail-closed projection to the permitted bit. Match the surrounding Rust
//! statements exactly, translating policy guards, ordered arms and push targets.
//! This is a trusted source translator, not a model of arbitrary Rust.
use proc_macro2::TokenStream;
use quote::{quote, ToTokens};
use std::{error::Error, fs};
use syn::{parse::Parser, Block, Expr, File, Item, Pat, Stmt};

pub mod canonical;
mod classifier;
pub mod closed;
pub mod closed_sources;
pub mod closed_syntax;
pub mod closed_types;
pub mod closed_union;
pub mod containment;
pub mod deadline;
pub mod external;
pub mod facts;
pub mod fd_rewrite;
pub mod float;
pub mod float_walk;
pub mod identity;
mod parts;
pub mod propagate;
pub mod read_tree;
pub mod readonly;
pub mod registry;
pub mod script;
pub mod sqlx;
pub mod substitution;
pub mod verdict;
pub mod volatility;
pub mod writes;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn text(x: impl ToTokens) -> String {
    x.into_token_stream().to_string()
}

fn check(ok: bool, part: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(format!("unsupported Rust in {part}").into())
    }
}

/// Choose syntax and its translation together. This lookup alone never
/// accepts a body. The caller rebuilds the entire pattern with the selected
/// syntax and requires exact token equality, including the slot's position.
fn slot(
    block: &Block,
    a: TokenStream,
    b: TokenStream,
    x: &'static str,
    y: &'static str,
) -> (TokenStream, &'static str) {
    // syn prints closure bars differently from quote!. Normalize
    // expressions through the same parser. JSON members are macro tokens.
    let needle = syn::parse2::<syn::Expr>(b.clone())
        .map(text)
        .unwrap_or_else(|_| text(&b));
    if text(block).contains(&needle) {
        (b, y)
    } else {
        (a, x)
    }
}

fn function(file: &File, owner: &str, name: &str, signature: &str) -> Result<Block> {
    let mut found = vec![];
    for item in &file.items {
        match item {
            Item::Fn(f) if owner.is_empty() && f.sig.ident == name => {
                found.push((&f.attrs, &f.sig, &*f.block));
            }
            Item::Impl(i) if i.trait_.is_none() && text(&i.self_ty) == owner => {
                for member in &i.items {
                    if let syn::ImplItem::Fn(m) = member {
                        if m.sig.ident == name {
                            check(i.attrs.is_empty(), owner)?;
                            found.push((&m.attrs, &m.sig, &m.block));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let [(attrs, sig, block)] = found.as_slice() else {
        return Err(format!("missing or ambiguous {name}").into());
    };
    check(
        attrs.iter().all(|a| a.path().is_ident("doc")) && text(sig) == signature,
        name,
    )?;
    Ok((*block).clone())
}

// Exhaustive finite domains. Proved's string is never inspected by the check.
fn domain(file: &File, name: &str, variants: &str) -> Result<()> {
    let mut enums = file.items.iter().filter_map(|item| match item {
        Item::Enum(e) if e.ident == name => Some(e),
        _ => None,
    });
    let e = enums.next().ok_or("missing enum")?;
    let mut shapes = vec![];
    for v in &e.variants {
        check(
            v.discriminant.is_none()
                && v.attrs.iter().all(|a| {
                    a.path().is_ident("doc")
                        || (matches!(name, "ContainmentSemantics" | "Representative")
                            && a.path().is_ident("default"))
                }),
            name,
        )?;
        let id = &v.ident;
        let fields = &v.fields;
        shapes.push(text(quote!(#id #fields)));
    }
    check(enums.next().is_none() && shapes.join(",") == variants, name)
}

fn boolean(expr: &Expr) -> Result<String> {
    match expr {
        Expr::Paren(p) if p.attrs.is_empty() => boolean(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", boolean(&u.expr)?))
        }
        Expr::Binary(b)
            if b.attrs.is_empty() && matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) =>
        {
            Ok(format!(
                "({} {} {})",
                boolean(&b.left)?,
                text(b.op),
                boolean(&b.right)?
            ))
        }
        Expr::Macro(m) if m.attrs.is_empty() && m.mac.path.is_ident("matches") => {
            let parser = |input: syn::parse::ParseStream<'_>| {
                let value: Expr = input.parse()?;
                input.parse::<syn::Token![,]>()?;
                Ok((value, Pat::parse_multi(input)?))
            };
            let (value, pat) = parser.parse2(m.mac.tokens.clone())?;
            check(text(value) == "self . status", "matches input")?;
            condition(&pat)
        }
        _ => Ok(match text(expr).as_str() {
            "assessment . deterministic" => "a.deterministic",
            "assessment . deterministic_given_facts" => "a.givenFacts",
            "assessment . observation . names" => "a.names",
            "assessment . observation . order_change_ignored" => "a.orderIgnored",
            "policy . authorized_facts" => "p.facts",
            "policy . accept_error_scope" => "p.errors",
            "self == needed" | "proved == needed" => "(decide (proved = needed))",
            "self == ContainmentSemantics :: Bag" | "proved == ContainmentSemantics :: Bag" => {
                "(decide (proved = .bag))"
            }
            "self == ContainmentSemantics :: Set" | "proved == ContainmentSemantics :: Set" => {
                "(decide (proved = .set))"
            }
            "proved . implies (needed)" => "(covers a.mode policy.mode)",
            "full_columns" => "fullColumns",
            "q . with . is_none ()" => "(!q.hasWith)",
            "q . order_by . is_empty ()" => "(!q.ordered)",
            "q . limit . is_none ()" => "(!q.limited)",
            "q . pipes . is_empty ()" => "(!q.piped)",
            "* quantifier == SetQuantifier :: All" => "allRows",
            "aggregated" => "aggregated",
            "windows" => "windowed",
            "left . grouped" => "(groups l)",
            "right . grouped" => "(groups r)",
            "left . windowed" => "(windows l)",
            "right . windowed" => "(windows r)",
            "distinct_ok" => "distinctOk",
            "semantics == ContainmentSemantics :: Set" => "(decide (s = .set))",
            "semantics == ContainmentSemantics :: Bag" => "(decide (s = .bag))",
            "assessment . observation . types" => "a.types",
            "policy . columns_by_position" => "policy.position",
            "policy . admission . authorized_facts" => "policy.admission.facts",
            "self . admission . permitted" => "permitted",
            "structure . same_query" => "s.sameQuery",
            "structure . cannot_fail" => "s.cannotFail",
            "structure . no_float" => "s.noFloat",
            "consumes_fact" => "consumes",
            "p . kind == PremiseKind :: DeclaredFact" => "(e.claim.kind == .DeclaredFact)",
            "p . discharge == Discharge :: External" => "(e.claim.discharge == .external)",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported Boolean {}", text(expr)).into()),
        }
        .into()),
    }
}

fn condition(pat: &Pat) -> Result<String> {
    if let Pat::Or(or) = pat {
        check(or.attrs.is_empty(), "or pattern")?;
        let cases = or.cases.iter().map(condition).collect::<Result<Vec<_>>>()?;
        return Ok(format!("({})", cases.join(" || ")));
    }
    Ok(match text(pat).as_str() {
        "(Discharge :: Input , _)" => "x.discharge == .input",
        "(Discharge :: Proved (_) , _)" => "x.discharge == .proved",
        "(Discharge :: Scope , _)" => "x.discharge == .scope",
        "(Discharge :: External , PremiseKind :: DeclaredFact)" => {
            "(x.discharge == .external && x.kind == .DeclaredFact)"
        }
        "(Discharge :: External , _)" => "x.discharge == .external",
        "VerificationStatus :: Unchanged" => "status == .unchanged",
        "VerificationStatus :: Proven" => "status == .proven",
        "VerificationStatus :: PlannerChecked" => "status == .plannerChecked",
        "VerificationStatus :: Failed" => "status == .failed",
        "VerificationStatus :: Unproven" => "status == .unproven",
        "ProofOutcome :: WitnessedDifference" => "a.outcome == .witness",
        "ProofOutcome :: Unresolved" => "a.outcome == .unresolved",
        "ProofOutcome :: Conditional" => "a.outcome == .conditional",
        "ProofOutcome :: Unconditional" => "a.outcome == .unconditional",
        "ProofOutcome :: Scoped" => "a.outcome == .scoped",
        "PremiseKind :: DeclaredType" => "k == .DeclaredType",
        "PremiseKind :: Unrecognized" => "k == .Unrecognized",
        "PremiseKind :: SuccessfulResultsScope" => "k == .SuccessfulResultsScope",
        "PremiseKind :: ClosedEvaluation" => "k == .ClosedEvaluation",
        "PremiseKind :: NoNan" => "k == .NoNan",
        "_" => "true",
        _ => return Err(format!("unsupported pattern {}", text(pat)).into()),
    }
    .into())
}

fn effect(expr: &Expr) -> Result<&'static str> {
    if text(expr) == "{ }" || text(expr) == "{}" {
        return Ok(".pass");
    }
    let Expr::MethodCall(call) = expr else {
        return Err("expected reason push".into());
    };
    check(
        call.attrs.is_empty()
            && call.method == "push"
            && call.turbofish.is_none()
            && call.args.len() == 1,
        "push",
    )?;
    let arg = text(&call.args[0]);
    check(
        [
            text(quote!(AdmissionReason::new(
                AdmissionCode::AuthorizedPremise,
                premise.text.clone(),
            ))),
            text(quote!(AdmissionReason::new(
                AdmissionCode::AuthorizedPremise,
                premise.text.clone()
            ))),
            text(quote!(AdmissionReason::new(
                AdmissionCode::ExternalPremise,
                premise.text.clone(),
            ))),
            text(quote!(AdmissionReason::new(
                AdmissionCode::OutOfScope,
                format!(
                    "only inputs on which both queries succeed: {}",
                    premise.text
                ),
            ))),
        ]
        .contains(&arg),
        &format!("reason construction: {arg}"),
    )?;
    match text(&call.receiver).as_str() {
        "refusals" => Ok(".reject"),
        "relied" => Ok(".record"),
        _ => Err("unexpected push destination".into()),
    }
}

fn premises(file: &File) -> Result<String> {
    let block = function(
        file,
        "",
        "check_premises",
        &text(quote!(fn check_premises(
        premises: &[Premise], policy: &AdmissionPolicy, refusals: &mut Vec<AdmissionReason>,
        relied: &mut Vec<AdmissionReason>,))),
    )?;
    let [Stmt::Expr(Expr::ForLoop(f), None)] = block.stmts.as_slice() else {
        return Err("expected premise loop".into());
    };
    check(
        f.attrs.is_empty()
            && f.label.is_none()
            && text(&f.pat) == "premise"
            && text(&f.expr) == "premises",
        "loop",
    )?;
    let [Stmt::Expr(Expr::Match(m), None)] = f.body.stmts.as_slice() else {
        return Err("expected premise match".into());
    };
    check(
        m.attrs.is_empty() && text(&m.expr) == text(quote!((&premise.discharge, premise.kind))),
        "scrutinee",
    )?;
    let mut out = String::new();
    for arm in &m.arms {
        check(arm.attrs.is_empty(), "arm attribute")?;
        let mut cond = condition(&arm.pat)?;
        if let Some((_, guard)) = &arm.guard {
            cond = format!("({cond}) && {}", boolean(guard)?);
        }
        out.push_str(&format!("  if {cond} then {} else\n", effect(&arm.body)?));
    }
    Ok(out)
}

// The two terminal branches must actually return a refusal. Inspect the
// otherwise fixed wrapper around the variable collection of refusal guards.
fn decide(file: &File) -> Result<String> {
    let refuse = function(
        file,
        "Admission",
        "refuse",
        &text(quote!(fn refuse(reason: AdmissionReason) -> Self)),
    )?;
    check(
        text(refuse)
            == text(quote!({
                Admission {
                    permitted: false,
                    reasons: vec![reason],
                }
            })),
        "Admission::refuse",
    )?;
    let block = function(
        file,
        "",
        "decide",
        &text(
            quote!(fn decide(assessment: &ProofAssessment, policy: &AdmissionPolicy) -> Admission),
        ),
    )?;
    let [first, second, Stmt::Expr(Expr::Match(outcome), None), missing, guards @ .., call, denied, reasons, extend, permit] =
        block.stmts.as_slice()
    else {
        return Err("expected decision sequence".into());
    };
    check(
        text(quote!(#first #second))
            == text(quote!(
                let mut refusals: Vec<AdmissionReason> = Vec::new();
                let mut relied: Vec<AdmissionReason> = Vec::new();
            )),
        "empty accumulators",
    )?;
    check(
        outcome.attrs.is_empty() && text(&outcome.expr) == "assessment . outcome",
        "outcome",
    )?;
    let [witness, unknown, other] = outcome.arms.as_slice() else {
        return Err("expected outcome arms".into());
    };
    check(
        outcome
            .arms
            .iter()
            .all(|a| a.guard.is_none() && a.attrs.is_empty())
            && text(&witness.body)
                == text(quote!({
                    return Admission::refuse(AdmissionReason::new(
                        AdmissionCode::Witness,
                        "a checked input separates the two queries",
                    ));
                }))
            && text(&unknown.body)
                == text(quote!({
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
                }))
            && text(other) == text(quote!(_ => {})),
        "terminal arms",
    )?;
    check(
        text(missing)
            == text(quote!(for condition in &assessment.missing {
                refusals.push(AdmissionReason::new(
                    AdmissionCode::UnmetCondition,
                    condition.text.clone(),
                ));
            })),
        "missing conditions",
    )?;
    let mut out = format!(
        "  if {} then false else\n  if {} then false else\n  if a.missing != 0 then false else\n",
        condition(&witness.pat)?,
        condition(&unknown.pat)?
    );
    for stmt in guards {
        out.push_str(&format!("  if {} then false else\n", refusal_guard(stmt)?));
    }
    check(
        text(quote!(#call #denied #reasons #extend #permit))
            == text(quote!(
                check_premises(&assessment.premises, policy, &mut refusals, &mut relied);
                if !refusals.is_empty() {
                    return Admission {permitted: false, reasons: refusals,};
                }
                let mut reasons = vec![AdmissionReason::new(
                    AdmissionCode::Proven,
                    match assessment.outcome {
                        ProofOutcome::Unconditional => "an unconditional proof".to_string(),
                        other => format!(
                            "a {} proof whose premises the policy authorizes",
                            other.as_str()
                        ),
                    },
                )];
                reasons.extend(relied);
                Admission {permitted: true, reasons,}
            )),
        "final admission",
    )?;
    Ok(out)
}

fn refusal_guard(stmt: &Stmt) -> Result<String> {
    let Stmt::Expr(Expr::If(g), None) = stmt else {
        return Err("expected refusal guard".into());
    };
    check(g.attrs.is_empty() && g.else_branch.is_none(), "guard")?;
    let [Stmt::Expr(Expr::MethodCall(push), Some(_))] = g.then_branch.stmts.as_slice() else {
        return Err("expected guard push".into());
    };
    let Some(Expr::Call(reason)) = push.args.first() else {
        return Err("expected reason".into());
    };
    let Some(Expr::Lit(msg)) = reason.args.last() else {
        return Err("expected literal reason".into());
    };
    check(
        matches!(msg.lit, syn::Lit::Str(_))
            && msg.attrs.is_empty()
            && text(&g.then_branch)
                == text(
                    quote!({refusals.push(AdmissionReason::new(AdmissionCode::OutOfScope,#msg,));}),
                ),
        "refusal",
    )?;
    boolean(&g.cond)
}

fn translate(src: &str, rewrite: &str) -> Result<String> {
    let file = syn::parse_file(src)?;
    let rw = syn::parse_file(rewrite)?;
    domain(
        &file,
        "ProofOutcome",
        "Unconditional,Scoped,Conditional,WitnessedDifference,Unresolved",
    )?;
    domain(&file, "Discharge", "Input,Proved (String),Scope,External")?;
    domain(&file,"PremiseKind","SuccessfulResultsScope,ClosedEvaluation,DeclaredType,DeclaredFact,NoNan,FloatAggregationOrder,SameTieBreaking,Routine,ExactArithmetic,NameResolution,Unrecognized")?;
    domain(
        &rw,
        "VerificationStatus",
        "Unchanged,Proven,PlannerChecked,Unproven,Failed",
    )?;
    let trusted = function(
        &rw,
        "Verification",
        "trusted",
        &text(quote!(fn trusted(&self) -> bool)),
    )?;
    let [Stmt::Expr(expr, None)] = trusted.stmts.as_slice() else {
        return Err("expected trusted expression".into());
    };
    Ok(format!(
        "import AdmissionInput

/- Generated by experiments/proof-coverage/src/admission.rs.
   Regenerate from the production Rust with --admission. -/
namespace RustAdmission
open ProofAdmission

{}
def action (p : Policy) (x : Claim) : Action :=
{}  .reject

def admitUse (p : Policy) (a : Input) : Bool :=
{}  (collect p action a.premises).refusals.isEmpty

def trusted (permitted : Bool) (status : RewriteEvidence.Status) : Bool :=
  {}

end RustAdmission
",
        classifier::translate(&file)?,
        premises(&file)?,
        decide(&file)?,
        boolean(expr)?
    ))
}

pub fn run() -> Result<()> {
    print!(
        "{}",
        translate(
            &fs::read_to_string("crates/kumosql-prover/src/admission.rs")?,
            &fs::read_to_string("crates/kumosql-rewrite/src/rewrite.rs")?
        )?
    );
    Ok(())
}
