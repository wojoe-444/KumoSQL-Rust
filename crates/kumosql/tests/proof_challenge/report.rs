//! The run summary: per proof path, with unsupported semantics, inconclusive databases and
//! coverage kept apart, and identity pairs counted separately. Nothing here turns agreement into
//! proof strength: the analyst outcome of each candidate is copied through unchanged.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{json, Value as Json};

use crate::challenge::Challenge;
use crate::classify::DbClass;
use crate::generate::Bounds;
use crate::premises::Check;

pub const FORMAT: &str = "kumosql-proof-challenge-report-1";

/// Database classes in report order.
pub const CLASSES: &[&str] = &[
    "agree",
    "names_case_only",
    "out_of_domain",
    "one_sided_error",
    "undecided_premise",
    "nondeterministic",
    "inexact",
    "both_errors",
    "analysis_error",
    "unsupported",
    "in_domain",
];

pub fn scope(c: &Challenge) -> &'static str {
    if c.premises.iter().any(|p| p.check == Check::Scope) {
        "successful_results"
    } else {
        "none"
    }
}

/// The proof lists the NaN premise although no generated table has a FLOAT64 column, so no
/// database can violate it. Such a premise follows from the types; a gate that refuses every
/// proof listing it would also refuse these changes.
pub fn nan_premise_vacuous(c: &Challenge) -> bool {
    c.premises.iter().any(|p| p.check == Check::NoNan)
        && c.candidate.shapes().is_ok_and(|shapes| {
            shapes.iter().all(|s| {
                s.columns
                    .iter()
                    .all(|(_, t)| *t != kumosql::eval::EvalType::Float64)
            })
        })
}

pub fn entry(c: &Challenge) -> Json {
    let k = &c.candidate;
    let examples: BTreeMap<&String, Json> = c
        .tally
        .first
        .iter()
        .map(|(sig, &i)| (sig, json!({"index": i, "recipe": c.databases[i].recipe})))
        .collect();
    json!({
        "id": k.id,
        "origin": k.origin,
        "family": k.family,
        "mode": k.mode,
        "proof_path": k.proof_path(),
        "identity": k.identity,
        "evidence_mode": k.evidence_mode,
        "analyst_outcome": k.analyst_outcome,
        "scope": scope(c),
        "nan_premise_vacuous": nan_premise_vacuous(c),
        "premises": c.premises.iter().map(|p| json!({"text": p.text, "source": p.source})).collect::<Vec<_>>(),
        "admission": {"admitted": c.admission.admitted, "status": c.admission.status},
        "examined": c.tally.examined,
        "compared": c.tally.compared(),
        "classes": c.tally.counts,
        "first": examples,
        "verdict": c.verdict.name(),
        "verdict_reason": match &c.verdict {
            crate::classify::Verdict::UnsafeAdmission(why) => Json::String(why.clone()),
            _ => Json::Null,
        },
        "generator_unsupported": c.unsupported,
        "evaluator_unsupported": c.evaluator_unsupported,
    })
}

#[derive(Default)]
struct Path {
    pairs: usize,
    identities: usize,
    admitted: usize,
    verdicts: BTreeMap<&'static str, usize>,
    classes: BTreeMap<&'static str, usize>,
}

fn by_path(challenges: &[Challenge]) -> BTreeMap<String, Path> {
    let mut out: BTreeMap<String, Path> = BTreeMap::new();
    for c in challenges {
        let p = out.entry(c.candidate.proof_path()).or_default();
        if c.candidate.identity {
            p.identities += 1;
        } else {
            p.pairs += 1;
        }
        if c.admission.admitted {
            p.admitted += 1;
        }
        *p.verdicts.entry(c.verdict.name()).or_insert(0) += 1;
        for (k, v) in &c.tally.counts {
            *p.classes.entry(k).or_insert(0) += v;
        }
    }
    out
}

pub fn json(challenges: &[Challenge], bounds: Bounds, extra: Json) -> Json {
    let paths: BTreeMap<String, Json> = by_path(challenges)
        .into_iter()
        .map(|(k, p)| {
            (
                k,
                json!({
                    "pairs": p.pairs,
                    "identity_pairs": p.identities,
                    "admitted": p.admitted,
                    "verdicts": p.verdicts,
                    "classes": p.classes,
                }),
            )
        })
        .collect();
    json!({
        "format": FORMAT,
        "seed": bounds.seed,
        "bounds": {"max_rows_per_table": bounds.max_rows_per_table, "max_databases": bounds.max_databases},
        "paths": paths,
        "pairs": challenges.iter().map(entry).collect::<Vec<_>>(),
        "feed": extra,
    })
}

pub fn text(challenges: &[Challenge], bounds: Bounds) -> String {
    let mut s = String::new();
    let substantive = challenges.iter().filter(|c| !c.candidate.identity).count();
    let _ = writeln!(
        s,
        "proof challenge: seed {} rows<={} databases<={}; {} successful proofs challenged ({} substantive, {} identity)",
        bounds.seed,
        bounds.max_rows_per_table,
        bounds.max_databases,
        challenges.len(),
        substantive,
        challenges.len() - substantive
    );
    let mut verdicts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in challenges {
        *verdicts.entry(c.verdict.name()).or_insert(0) += 1;
    }
    let _ = writeln!(s, "verdicts: {verdicts:?}");
    let nan: Vec<&Challenge> = challenges
        .iter()
        .filter(|c| c.premises.iter().any(|p| p.check == Check::NoNan))
        .collect();
    let _ = writeln!(
        s,
        "NaN premise listed by {} proofs, vacuous (no FLOAT64 column generated) for {}",
        nan.len(),
        nan.iter().filter(|c| nan_premise_vacuous(c)).count()
    );
    let _ = writeln!(
        s,
        "per proof path (pairs + identity, admitted, then database classes):"
    );
    for (path, p) in by_path(challenges) {
        let classes: Vec<String> = CLASSES
            .iter()
            .filter_map(|k| p.classes.get(k).map(|n| format!("{k}={n}")))
            .collect();
        let _ = writeln!(
            s,
            "  {path}: {}+{} pairs, {} admitted; {}; verdicts {:?}",
            p.pairs,
            p.identities,
            p.admitted,
            classes.join(" "),
            p.verdicts
        );
    }
    for c in challenges
        .iter()
        .filter(|c| !matches!(c.verdict, crate::classify::Verdict::FiniteAgreement))
    {
        let _ = writeln!(
            s,
            "  [{}] {}/{} {} ({}): {:?}{}",
            c.verdict.name(),
            c.candidate.origin,
            c.candidate.id,
            c.candidate.mode,
            c.candidate.proof_path(),
            c.tally.counts,
            match (&c.unsupported, &c.evaluator_unsupported) {
                (Some(w), _) => format!(" generator: {w}"),
                (_, Some(w)) => format!(" evaluator: {w}"),
                _ => String::new(),
            }
        );
    }
    s
}

/// Whether any database of a challenge has the class.
pub fn has(c: &Challenge, pred: impl Fn(&DbClass) -> bool) -> bool {
    c.classes.iter().any(pred)
}
