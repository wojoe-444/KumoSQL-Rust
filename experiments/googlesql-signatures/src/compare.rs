//! Scores the generated table and KumoSQL's current rules on the same calls, and compares their
//! coercion, literal-coercion and supertype rules pair by pair.
//!
//! The generated side is never taken as the truth. A call's truth is the recorded analyzer output
//! (#310) or the compliance-fixture label (#305). Where neither exists (spec probes, rule matrices),
//! a disagreement is reported as unresolved.

use std::collections::BTreeMap;

use kumosql_types::gtype::{supertype as rust_supertype, ExprType, LiteralKind};
use kumosql_types::{can_coerce, common_supertype, literal_can_coerce, GType};
use serde::{Deserialize, Serialize};

use crate::cases::{self, Call, Truth};
use crate::resolve::{Input, Outcome, Profile, Resolver, Ty};
use crate::rust_side::{self, RustOutcome};

/// The profile that adds the BigQuery override to #310's `bigquery` profile.
pub const OVERRIDE_PROFILE: &str = "bigquery+no_float32";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Correct,
    /// A different result type (or, for analyzer calls, different argument types).
    Wrong,
    /// Rejected a call the truth accepts.
    FalseRejection,
    /// Accepted (with a type) a call the truth rejects.
    MissedRejection,
    /// No answer: unknown type, or outside the modelled subset.
    Unknown,
    Failed,
    /// No truth to score against.
    Unscored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scored {
    pub id: String,
    pub set: String,
    pub function: String,
    pub inputs: Vec<String>,
    pub truth: Truth,
    pub generated: Outcome,
    pub generated_verdict: Verdict,
    /// The generated outcome under the BigQuery override profile, when it differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_override: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_verdict: Option<Verdict>,
    pub rust: RustOutcome,
    pub rust_verdict: Verdict,
    pub change: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDiff {
    pub rule: String,
    pub case: String,
    pub generated: String,
    pub rust: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSummary {
    pub rule: String,
    pub compared: usize,
    pub agree: usize,
    pub differ: Vec<RuleDiff>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub table: String,
    pub calls: Vec<Scored>,
    pub analyzer_skipped: BTreeMap<String, usize>,
    pub fixture_skipped: BTreeMap<String, usize>,
    pub fixture_files: usize,
    pub rules: Vec<RuleSummary>,
    pub explicit_casts: BTreeMap<String, usize>,
    pub not_represented: Vec<String>,
}

pub fn profiles() -> Result<BTreeMap<String, Profile>, String> {
    let mut out = BTreeMap::new();
    for (name, flags) in cases::analyzer_profiles()? {
        out.insert(name.clone(), Profile::from_flags(&name, &flags)?);
    }
    let bigquery = out
        .get("bigquery")
        .ok_or("no bigquery profile in the #310 recording")?
        .clone();
    out.insert(
        OVERRIDE_PROFILE.to_string(),
        bigquery.with_feature(OVERRIDE_PROFILE, "FEATURE_DISABLE_FLOAT32"),
    );
    Ok(out)
}

fn same_type(truth: &str, got: &Ty) -> bool {
    truth == got.bigquery()
}

pub fn generated_verdict(truth: &Truth, outcome: &Outcome) -> Verdict {
    match (truth, outcome) {
        (Truth::None, _) => Verdict::Unscored,
        (_, Outcome::Unsupported { .. }) => Verdict::Unknown,
        (Truth::Rejected, Outcome::NoMatch) => Verdict::Correct,
        (Truth::Rejected, Outcome::Resolved { .. }) => Verdict::MissedRejection,
        (Truth::Type { .. }, Outcome::NoMatch) => Verdict::FalseRejection,
        (
            Truth::Type { result, args },
            Outcome::Resolved {
                args: got,
                result: r,
                ..
            },
        ) => {
            let args_ok = args.as_ref().is_none_or(|a| {
                a.len() == got.len() && a.iter().zip(got).all(|(t, g)| same_type(t, g))
            });
            if same_type(result, r) && args_ok {
                Verdict::Correct
            } else {
                Verdict::Wrong
            }
        }
    }
}

pub fn rust_verdict(truth: &Truth, outcome: &RustOutcome) -> Verdict {
    match (truth, outcome) {
        (Truth::None, _) => Verdict::Unscored,
        (_, RustOutcome::Failed { .. }) => Verdict::Failed,
        (_, RustOutcome::Unknown) => Verdict::Unknown,
        (Truth::Rejected, RustOutcome::Rejected { .. }) => Verdict::Correct,
        (Truth::Rejected, RustOutcome::Type { .. }) => Verdict::MissedRejection,
        (Truth::Type { .. }, RustOutcome::Rejected { .. }) => Verdict::FalseRejection,
        (Truth::Type { result, .. }, RustOutcome::Type { result: r }) => {
            if result == r {
                Verdict::Correct
            } else {
                Verdict::Wrong
            }
        }
    }
}

fn change(generated: Verdict, rust: Verdict) -> &'static str {
    use Verdict::*;
    match (generated, rust) {
        (Unscored, _) => "unscored",
        (Correct, Correct) => "both_correct",
        (Correct, _) => "newly_correct",
        (Wrong | FalseRejection | MissedRejection, Correct) => "newly_wrong",
        (Wrong | FalseRejection | MissedRejection, Wrong | FalseRejection | MissedRejection) => {
            "both_wrong"
        }
        (Wrong | FalseRejection | MissedRejection, _) => "generated_wrong_rust_unknown",
        (Unknown | Failed, Correct) => "generated_unknown_rust_correct",
        (Unknown | Failed, _) => "both_unknown_or_wrong",
    }
}

fn outcome_text(o: &Outcome) -> String {
    match o {
        Outcome::Resolved {
            signature, result, ..
        } => format!("{} ({signature})", result.bigquery()),
        Outcome::NoMatch => "no matching signature".to_string(),
        Outcome::Unsupported { why } => format!("unsupported: {why}"),
    }
}

fn agreement(generated: &Outcome, rust: &RustOutcome) -> bool {
    match (generated, rust) {
        (Outcome::Resolved { result, .. }, RustOutcome::Type { result: r }) => {
            result.bigquery() == *r
        }
        (Outcome::NoMatch, RustOutcome::Rejected { .. }) => true,
        _ => false,
    }
}

pub fn score(
    resolver: &Resolver,
    profiles: &BTreeMap<String, Profile>,
    call: &Call,
) -> Result<Scored, String> {
    let profile = profiles
        .get(&call.profile)
        .ok_or_else(|| format!("{}: unknown profile {}", call.id, call.profile))?;
    let generated = resolver.resolve(&call.function, &call.inputs, profile);
    let generated_verdict = generated_verdict(&call.truth, &generated);
    let (with_override, override_verdict) = if call.profile == "bigquery" {
        let o = resolver.resolve(&call.function, &call.inputs, &profiles[OVERRIDE_PROFILE]);
        if o != generated {
            let v = self::generated_verdict(&call.truth, &o);
            (Some(o), Some(v))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let rust = rust_side::run(call);
    let rust_verdict = rust_verdict(&call.truth, &rust);
    let change = if call.truth == Truth::None {
        if agreement(&generated, &rust) {
            "agree"
        } else {
            "disagree"
        }
        .to_string()
    } else {
        change(generated_verdict, rust_verdict).to_string()
    };
    Ok(Scored {
        id: call.id.clone(),
        set: call.set.clone(),
        function: call.function.clone(),
        inputs: call.inputs.iter().map(Input::to_string).collect(),
        truth: call.truth.clone(),
        generated,
        generated_verdict,
        with_override,
        override_verdict,
        rust,
        rust_verdict,
        change,
        note: if call.set == "fixtures" || call.set == "spec" {
            call.detail.clone()
        } else {
            call.note.clone()
        },
    })
}

const BIGQUERY_KINDS: [&str; 14] = [
    "INT64",
    "DOUBLE",
    "NUMERIC",
    "BIGNUMERIC",
    "BOOL",
    "STRING",
    "BYTES",
    "DATE",
    "DATETIME",
    "TIME",
    "TIMESTAMP",
    "INTERVAL",
    "JSON",
    "GEOGRAPHY",
];
const GOOGLESQL_ONLY: [&str; 4] = ["INT32", "UINT32", "UINT64", "FLOAT"];

fn rust_type(kind: &str) -> GType {
    GType::from_kind_name(&Ty::simple(kind).bigquery()).expect("a kind KumoSQL knows")
}

fn rules(resolver: &Resolver, bigquery: &Profile) -> Vec<RuleSummary> {
    let all: Vec<&str> = BIGQUERY_KINDS
        .iter()
        .chain(GOOGLESQL_ONLY.iter())
        .copied()
        .collect();
    let mut implicit = RuleSummary {
        rule: "implicit coercion of a value".to_string(),
        compared: 0,
        agree: 0,
        differ: Vec::new(),
    };
    for from in &all {
        for to in &all {
            if from == to {
                continue;
            }
            let g = resolver.type_coerces(&Ty::simple(from), &Ty::simple(to), bigquery);
            let r = can_coerce(&rust_type(from), &rust_type(to));
            implicit.compared += 1;
            if g == r {
                implicit.agree += 1;
            } else {
                implicit.differ.push(RuleDiff {
                    rule: implicit.rule.clone(),
                    case: format!(
                        "{} -> {}",
                        Ty::simple(from).bigquery(),
                        Ty::simple(to).bigquery()
                    ),
                    generated: g.to_string(),
                    rust: r.to_string(),
                });
            }
        }
    }
    let mut literal = RuleSummary {
        rule: "coercion of an untyped literal".to_string(),
        compared: 0,
        agree: 0,
        differ: Vec::new(),
    };
    for (lex, kind) in [
        ("INT64", LiteralKind::Int),
        ("DOUBLE", LiteralKind::Float),
        ("STRING", LiteralKind::String),
        ("BYTES", LiteralKind::Bytes),
    ] {
        for to in &all {
            if *to == lex {
                continue;
            }
            let g = resolver.literal_coerces(&Ty::simple(lex), &Ty::simple(to), bigquery);
            let r = literal_can_coerce(kind, &rust_type(to));
            literal.compared += 1;
            if g == r {
                literal.agree += 1;
            } else {
                literal.differ.push(RuleDiff {
                    rule: literal.rule.clone(),
                    case: format!(
                        "{} literal -> {}",
                        Ty::simple(lex).bigquery(),
                        Ty::simple(to).bigquery()
                    ),
                    generated: g.to_string(),
                    rust: r.to_string(),
                });
            }
        }
    }
    let mut supers = RuleSummary {
        rule: "common supertype of two values".to_string(),
        compared: 0,
        agree: 0,
        differ: Vec::new(),
    };
    let mut literal_supers = RuleSummary {
        rule: "common supertype of a value and an untyped literal".to_string(),
        compared: 0,
        agree: 0,
        differ: Vec::new(),
    };
    let show = |t: Option<Ty>| {
        t.map(|t| t.bigquery())
            .unwrap_or_else(|| "none".to_string())
    };
    let show_rust = |t: Option<GType>| {
        t.map(|t| t.to_sql_string())
            .unwrap_or_else(|| "none".to_string())
    };
    for (i, a) in BIGQUERY_KINDS.iter().enumerate() {
        for b in &BIGQUERY_KINDS[i + 1..] {
            let g = resolver
                .supertype(
                    &[Input::Typed(Ty::simple(a)), Input::Typed(Ty::simple(b))],
                    bigquery,
                )
                .unwrap_or(None);
            let r = common_supertype(&[rust_type(a), rust_type(b)]);
            supers.compared += 1;
            let (gs, rs) = (show(g), show_rust(r));
            if gs == rs {
                supers.agree += 1;
            } else {
                supers.differ.push(RuleDiff {
                    rule: supers.rule.clone(),
                    case: format!("{}, {}", Ty::simple(a).bigquery(), Ty::simple(b).bigquery()),
                    generated: gs,
                    rust: rs,
                });
            }
        }
        for (lex, kind, own) in [
            ("INT64", LiteralKind::Int, GType::Int64),
            ("DOUBLE", LiteralKind::Float, GType::Float64),
            ("STRING", LiteralKind::String, GType::String),
        ] {
            if *a == lex {
                continue;
            }
            let g = resolver
                .supertype(
                    &[Input::Typed(Ty::simple(a)), Input::Literal(Ty::simple(lex))],
                    bigquery,
                )
                .unwrap_or(None);
            let r = rust_supertype(&[ExprType::of(rust_type(a)), ExprType::literal(own, kind)])
                .and_then(|e| e.ty);
            literal_supers.compared += 1;
            let (gs, rs) = (show(g), show_rust(r));
            if gs == rs {
                literal_supers.agree += 1;
            } else {
                literal_supers.differ.push(RuleDiff {
                    rule: literal_supers.rule.clone(),
                    case: format!(
                        "{}, {} literal",
                        Ty::simple(a).bigquery(),
                        Ty::simple(lex).bigquery()
                    ),
                    generated: gs,
                    rust: rs,
                });
            }
        }
    }
    vec![implicit, literal, supers, literal_supers]
}

pub fn run() -> Result<Report, String> {
    let table = crate::primary_table();
    let resolver = Resolver::new(table);
    let profiles = profiles()?;
    let sample: Vec<String> = table.functions.iter().map(|f| f.name.clone()).collect();
    let (analyzer, analyzer_skipped) = cases::analyzer_calls(&sample)?;
    let fixtures = cases::load_fixture_calls()?;
    let spec = cases::spec_probes()?;
    let mut calls = Vec::new();
    for call in analyzer.iter().chain(&fixtures.calls).chain(&spec) {
        calls.push(score(&resolver, &profiles, call)?);
    }
    let bigquery = &profiles["bigquery"];
    let mut explicit_casts = BTreeMap::new();
    let kinds: Vec<&str> = BIGQUERY_KINDS.to_vec();
    for from in &kinds {
        for to in &kinds {
            if from == to {
                continue;
            }
            let entry = resolver
                .cast(from, to, bigquery)
                .map(|c| format!("{:?}", c.cast));
            *explicit_casts
                .entry(entry.unwrap_or_else(|| "none".to_string()))
                .or_default() += 1;
        }
    }
    Ok(Report {
        table: format!(
            "{} {} ({})",
            table.source.repository,
            table.source.release.clone().unwrap_or_default(),
            table.source.commit
        ),
        calls,
        analyzer_skipped,
        fixture_skipped: fixtures.skipped,
        fixture_files: fixtures.files.len(),
        rules: rules(&resolver, bigquery),
        explicit_casts,
        not_represented: table.not_represented.clone(),
    })
}

pub fn json(report: &Report) -> Vec<u8> {
    let mut s = serde_json::to_string_pretty(report).expect("serializable");
    s.push('\n');
    s.into_bytes()
}

fn count<'a>(
    calls: impl Iterator<Item = &'a Scored>,
    key: impl Fn(&Scored) -> String,
) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for c in calls {
        *m.entry(key(c)).or_default() += 1;
    }
    m
}

fn verdict_name(v: Verdict) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

const VERDICTS: [Verdict; 6] = [
    Verdict::Correct,
    Verdict::Wrong,
    Verdict::FalseRejection,
    Verdict::MissedRejection,
    Verdict::Unknown,
    Verdict::Failed,
];

pub fn summary(report: &Report) -> String {
    let mut out = String::new();
    for set in ["analyzer", "fixtures", "spec"] {
        let calls: Vec<&Scored> = report.calls.iter().filter(|c| c.set == set).collect();
        let changes = count(calls.iter().copied(), |c| c.change.clone());
        out.push_str(&format!("{set}: {} calls, {changes:?}\n", calls.len()));
    }
    for r in &report.rules {
        out.push_str(&format!(
            "{}: {} of {} agree\n",
            r.rule, r.agree, r.compared
        ));
    }
    out
}

fn verdict_row(label: &str, calls: &[&Scored], pick: impl Fn(&Scored) -> Verdict) -> String {
    let counts = count(calls.iter().copied(), |c| verdict_name(pick(c)));
    let cells: Vec<String> = VERDICTS
        .iter()
        .map(|v| {
            counts
                .get(&verdict_name(*v))
                .copied()
                .unwrap_or(0)
                .to_string()
        })
        .collect();
    format!("| {label} | {} | {} |\n", calls.len(), cells.join(" | "))
}

fn rust_text(r: &RustOutcome) -> String {
    match r {
        RustOutcome::Type { result } => result.clone(),
        RustOutcome::Unknown => "unknown".to_string(),
        RustOutcome::Rejected { finding } => format!("rejected ({finding})"),
        RustOutcome::Failed { error } => format!("failed: {error}"),
    }
}

fn truth_text(t: &Truth) -> String {
    match t {
        Truth::Type {
            result,
            args: Some(a),
        } => format!("{result} from ({})", a.join(", ")),
        Truth::Type { result, args: None } => result.clone(),
        Truth::Rejected => "no matching signature".to_string(),
        Truth::None => "-".to_string(),
    }
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

pub fn markdown(report: &Report) -> String {
    let mut md = String::new();
    md.push_str("# Generated signatures versus KumoSQL's rules\n\n");
    md.push_str(&format!(
        "Written by `cargo run -- compare` from committed inputs only. Table: {}.\n\n",
        report.table
    ));
    md.push_str("Verdicts compare each system with the truth of its set. The generated table is never the truth.\n\n");
    md.push_str("## Calls with a truth\n\n");
    md.push_str("| System and set | Calls | Correct | Wrong | False rejection | Missed rejection | Unknown | Failed |\n");
    md.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for (set, label) in [
        ("analyzer", "#310 analyzer"),
        ("fixtures", "#305 fixtures, dev"),
    ] {
        let calls: Vec<&Scored> = report.calls.iter().filter(|c| c.set == set).collect();
        md.push_str(&verdict_row(&format!("Generated, {label}"), &calls, |c| {
            c.generated_verdict
        }));
        md.push_str(&verdict_row(&format!("KumoSQL, {label}"), &calls, |c| {
            c.rust_verdict
        }));
        let with_override: Vec<&Scored> = calls.to_vec();
        if set == "fixtures" {
            md.push_str(&verdict_row(
                &format!("Generated + override, {label}"),
                &with_override,
                |c| c.override_verdict.unwrap_or(c.generated_verdict),
            ));
        }
    }
    md.push('\n');
    md.push_str(
        "| Change from KumoSQL to generated | Analyzer | Fixtures |\n| --- | ---: | ---: |\n",
    );
    let a = count(report.calls.iter().filter(|c| c.set == "analyzer"), |c| {
        c.change.clone()
    });
    let f = count(report.calls.iter().filter(|c| c.set == "fixtures"), |c| {
        c.change.clone()
    });
    let mut keys: Vec<&String> = a.keys().chain(f.keys()).collect();
    keys.sort();
    keys.dedup();
    for k in keys {
        md.push_str(&format!(
            "| {k} | {} | {} |\n",
            a.get(k).copied().unwrap_or(0),
            f.get(k).copied().unwrap_or(0)
        ));
    }
    md.push('\n');

    let interesting: Vec<&Scored> = report
        .calls
        .iter()
        .filter(|c| c.set != "spec" && c.change != "both_correct")
        .collect();
    md.push_str(&format!(
        "### Every call where the two differ or either is not correct ({})\n\n",
        interesting.len()
    ));
    md.push_str("| Case | Inputs | Truth | Generated | KumoSQL | Change |\n| --- | --- | --- | --- | --- | --- |\n");
    for c in &interesting {
        md.push_str(&format!(
            "| `{}` | {}({}) | {} | {} | {} | {} |\n",
            cell(&c.id),
            c.function,
            cell(&c.inputs.join(", ")),
            cell(&truth_text(&c.truth)),
            cell(&outcome_text(&c.generated)),
            cell(&rust_text(&c.rust)),
            c.change
        ));
    }
    md.push('\n');

    let overrides: Vec<&Scored> = report
        .calls
        .iter()
        .filter(|c| c.with_override.is_some())
        .collect();
    md.push_str(&format!(
        "### Calls the BigQuery override changes ({})\n\n",
        overrides.len()
    ));
    md.push_str("Profile `bigquery` is #310's flag list. The override adds `FEATURE_DISABLE_FLOAT32`, because BigQuery has no FLOAT32 type.\n\n");
    md.push_str("| Case | Inputs | Truth | `bigquery` | With override | KumoSQL |\n| --- | --- | --- | --- | --- | --- |\n");
    for c in &overrides {
        md.push_str(&format!(
            "| `{}` | {}({}) | {} | {} | {} | {} |\n",
            cell(&c.id),
            c.function,
            cell(&c.inputs.join(", ")),
            cell(&truth_text(&c.truth)),
            cell(&outcome_text(&c.generated)),
            cell(&outcome_text(c.with_override.as_ref().expect("filtered"))),
            cell(&rust_text(&c.rust))
        ));
    }
    md.push('\n');

    let spec: Vec<&Scored> = report.calls.iter().filter(|c| c.set == "spec").collect();
    let agree = spec.iter().filter(|c| c.change == "agree").count();
    md.push_str(&format!(
        "## Spec probes without a truth\n\n{agree} of {} agree. Disagreements are unresolved until a fixture, the analyzer or BigQuery documentation settles them.\n\n",
        spec.len()
    ));
    md.push_str("| Probe | Tags | Inputs | Generated | With override | KumoSQL | |\n| --- | --- | --- | --- | --- | --- | --- |\n");
    for c in &spec {
        md.push_str(&format!(
            "| `{}` | {} | {}({}) | {} | {} | {} | {} |\n",
            cell(&c.id),
            cell(&c.note_tags()),
            c.function,
            cell(&c.inputs.join(", ")),
            cell(&outcome_text(&c.generated)),
            c.with_override
                .as_ref()
                .map(outcome_text)
                .unwrap_or_else(|| "same".to_string()),
            cell(&rust_text(&c.rust)),
            c.change
        ));
    }
    md.push('\n');

    md.push_str(
        "## Rule tables\n\n| Rule | Pairs | Agree | Differ |\n| --- | ---: | ---: | ---: |\n",
    );
    for r in &report.rules {
        md.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            r.rule,
            r.compared,
            r.agree,
            r.differ.len()
        ));
    }
    md.push_str("\nIn the profile `bigquery`. The generated rules come straight from `cast.cc` and `GetCommonSuperTypeImpl`; KumoSQL's from `kumosql_types::{can_coerce, literal_can_coerce, common_supertype, gtype::supertype}`.\n\n");
    for r in &report.rules {
        if r.differ.is_empty() {
            continue;
        }
        md.push_str(&format!(
            "**{}**\n\n| Case | Generated | KumoSQL |\n| --- | --- | --- |\n",
            r.rule
        ));
        for d in &r.differ {
            md.push_str(&format!("| {} | {} | {} |\n", d.case, d.generated, d.rust));
        }
        md.push('\n');
    }
    md.push_str(
        "Explicit casts between the 14 BigQuery kinds (182 ordered pairs), by cast-table entry: ",
    );
    let parts: Vec<String> = report
        .explicit_casts
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect();
    md.push_str(&parts.join(", "));
    md.push_str(". KumoSQL has no table of valid explicit casts to compare with.\n\n");

    md.push_str(&format!(
        "## Inputs left out\n\nAnalyzer calls to sample functions not reconstructed: {:?}.\n\nFixture candidates (one call to a sample function, {} development files) left out: {:?}.\n\n",
        report.analyzer_skipped, report.fixture_files, report.fixture_skipped
    ));
    md.push_str("## Not represented as data\n\n");
    for n in &report.not_represented {
        md.push_str(&format!("- {}\n", n));
    }
    md
}

impl Scored {
    fn note_tags(&self) -> String {
        self.note.clone()
    }
}
