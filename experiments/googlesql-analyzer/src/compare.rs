//! The offline step: re-read a recording, compute KumoSQL's facts, compare them stage by stage
//! and reconcile every disagreement with `triage.json`.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_types::signatures::{arithmetic, function_return_type, is_builtin, negate};
use kumosql_types::{can_coerce, ExprType, GType};
use serde::{Deserialize, Serialize};

use crate::corpus::{Case, Catalog, Pin};
use crate::facts::{Facts, RejectStage, Verdict};
use crate::gsql::{error_facts, facts_from_tree, parse_blocks, Block};
use crate::record::Recording;
use crate::rust_side::rust_facts;

pub const STAGES: &[&str] = &[
    "verdict",
    "reject_stage",
    "output_names",
    "output_types",
    "tables",
    "columns_read",
    "provenance",
    "signatures",
    "coercions",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum Outcome {
    Agree,
    Differ(String),
    /// KumoSQL declined to decide (an unknown type, opaque lineage, ...).
    RustUnknown(String),
    NotCompared(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriageEntry {
    pub case: String,
    pub stage: String,
    /// rust_defect, configuration, unsupported, definition, unresolved or planted_control.
    pub class: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Triage {
    pub entries: Vec<TriageEntry>,
}

pub const CLASSES: &[&str] = &[
    "rust_defect",
    "configuration",
    "unsupported",
    "definition",
    "unresolved",
    "planted_control",
];

#[derive(Debug, Clone, Serialize)]
pub struct CaseReport {
    pub id: String,
    pub group: String,
    pub sql: String,
    pub googlesql: Facts,
    pub kumosql: Facts,
    /// GoogleSQL's verdict under every profile (`accepted` or `rejected`).
    pub profile_verdicts: BTreeMap<String, String>,
    pub stages: BTreeMap<String, Outcome>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Disagreement {
    pub case: String,
    pub stage: String,
    pub detail: String,
    pub class: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub analyzer_release: String,
    pub analyzer_commit: String,
    pub analyzer_sha256: String,
    pub host: String,
    pub primary_profile: String,
    pub cases: Vec<CaseReport>,
    pub disagreements: Vec<Disagreement>,
    /// Triage entries that match no disagreement.
    pub stale_triage: Vec<String>,
    /// Problems that make the run fail: untriaged disagreements, stale triage, broken controls,
    /// a recording of another corpus or analyzer.
    pub problems: Vec<String>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// GoogleSQL's facts for one recorded case.
pub fn googlesql_facts(output: &str, first_line: u32) -> Facts {
    let blocks = parse_blocks(output);
    match blocks.as_slice() {
        [Block::Tree(t)] => facts_from_tree(t),
        [Block::Error { message, location }] => {
            let loc = location.map(|(l, c)| (l.saturating_sub(first_line) + 1, c));
            error_facts(message, loc)
        }
        _ => Facts {
            verdict: Verdict::Rejected {
                stage: RejectStage::Analysis,
                message: format!("unreadable analyzer output: {output}"),
                location: None,
            },
            ..Facts::default()
        },
    }
}

fn set_diff(g: &BTreeSet<String>, r: &BTreeSet<String>) -> Option<String> {
    if g == r {
        return None;
    }
    let only_g: Vec<_> = g.difference(r).cloned().collect();
    let only_r: Vec<_> = r.difference(g).cloned().collect();
    Some(format!(
        "GoogleSQL only {only_g:?}; KumoSQL only {only_r:?}"
    ))
}

/// KumoSQL's result type for GoogleSQL's chosen signature; `None` when not comparable.
fn replay(name: &str, args: &[String]) -> Option<Option<GType>> {
    let parsed: Option<Vec<GType>> = args.iter().map(|a| GType::parse(a)).collect();
    let parsed = parsed?;
    let et: Vec<ExprType> = parsed.iter().cloned().map(ExprType::of).collect();
    let op = match name {
        "$add" => Some("+"),
        "$subtract" => Some("-"),
        "$multiply" => Some("*"),
        "$divide" => Some("/"),
        _ => None,
    };
    if let Some(op) = op {
        if et.len() != 2 {
            return None;
        }
        return Some(arithmetic(op, &et[0], &et[1]).ty);
    }
    if name == "$unary_minus" && et.len() == 1 {
        return Some(negate(&et[0]).ty);
    }
    // Special forms KumoSQL types in the inference, not through `signatures` (see
    // `kumosql_types::signatures::call_type`).
    if name.starts_with('$') || ["if", "ifnull", "nullif", "coalesce"].contains(&name) {
        return None;
    }
    let upper = name.to_ascii_uppercase();
    if !is_builtin(&upper) {
        return None;
    }
    let args: Vec<Option<GType>> = parsed.into_iter().map(Some).collect();
    Some(function_return_type(&upper, &args))
}

fn compare_case(case: &Case, g: &Facts, r: &Facts) -> BTreeMap<String, Outcome> {
    let mut s = BTreeMap::new();
    let na = |why: &str| Outcome::NotCompared(why.into());
    match (&g.verdict, &r.verdict) {
        (Verdict::Accepted, Verdict::Accepted) => {
            s.insert("verdict".into(), Outcome::Agree);
            s.insert("reject_stage".into(), na("both accept"));
        }
        (
            Verdict::Rejected {
                stage: gs,
                message: gm,
                ..
            },
            Verdict::Rejected {
                stage: rs,
                message: rm,
                ..
            },
        ) => {
            s.insert("verdict".into(), Outcome::Agree);
            s.insert(
                "reject_stage".into(),
                if gs == rs {
                    Outcome::Agree
                } else {
                    Outcome::Differ(format!("GoogleSQL {gs:?} ({gm}); KumoSQL {rs:?} ({rm})"))
                },
            );
        }
        (Verdict::Accepted, Verdict::Rejected { stage, message, .. }) => {
            s.insert(
                "verdict".into(),
                Outcome::Differ(format!(
                    "GoogleSQL accepts; KumoSQL rejects at {stage:?}: {message}"
                )),
            );
        }
        (
            Verdict::Rejected {
                stage,
                message,
                location,
            },
            Verdict::Accepted,
        ) => {
            s.insert(
                "verdict".into(),
                Outcome::Differ(format!(
                    "GoogleSQL rejects at {stage:?} {location:?}: {message}; KumoSQL accepts"
                )),
            );
        }
    }
    let both = g.verdict.accepted() && r.verdict.accepted();
    for stage in STAGES.iter().skip(2) {
        if !both {
            s.insert((*stage).into(), na("not accepted by both"));
        }
    }
    if !both {
        return s;
    }

    // Output names and types.
    let gcols = g.columns.clone().unwrap_or_default();
    match &r.columns {
        None => {
            s.insert(
                "output_names".into(),
                Outcome::RustUnknown("no output columns".into()),
            );
            s.insert(
                "output_types".into(),
                Outcome::RustUnknown("no output columns".into()),
            );
        }
        Some(rcols) if rcols.len() != gcols.len() => {
            let detail = format!("GoogleSQL {} columns; KumoSQL {}", gcols.len(), rcols.len());
            s.insert("output_names".into(), Outcome::Differ(detail.clone()));
            s.insert("output_types".into(), Outcome::Differ(detail));
        }
        Some(rcols) => {
            let names: Vec<String> = gcols
                .iter()
                .zip(rcols)
                .enumerate()
                .filter(|(_, (a, b))| a.0 != b.0)
                .map(|(i, (a, b))| format!("#{}: GoogleSQL {:?}, KumoSQL {:?}", i + 1, a.0, b.0))
                .collect();
            s.insert(
                "output_names".into(),
                if names.is_empty() {
                    Outcome::Agree
                } else {
                    Outcome::Differ(names.join("; "))
                },
            );
            let mut differ = Vec::new();
            let mut unknown = Vec::new();
            for (i, (a, b)) in gcols.iter().zip(rcols).enumerate() {
                match (&a.1, &b.1) {
                    (Some(x), Some(y)) if x != y => {
                        differ.push(format!("#{}: GoogleSQL {x}, KumoSQL {y}", i + 1))
                    }
                    (Some(x), None) => unknown.push(format!("#{} (GoogleSQL {x})", i + 1)),
                    _ => {}
                }
            }
            s.insert(
                "output_types".into(),
                if !differ.is_empty() {
                    Outcome::Differ(differ.join("; "))
                } else if !unknown.is_empty() {
                    Outcome::RustUnknown(format!("unknown type for {}", unknown.join(", ")))
                } else {
                    Outcome::Agree
                },
            );
        }
    }

    // References.
    for (stage, gv, rv) in [
        ("tables", &g.tables, &r.tables),
        ("columns_read", &g.columns_read, &r.columns_read),
    ] {
        let out = match (gv, rv) {
            (Some(a), Some(b)) => match set_diff(a, b) {
                None => Outcome::Agree,
                Some(d) => Outcome::Differ(d),
            },
            (_, None) => Outcome::RustUnknown("lineage unavailable".into()),
            _ => na("no GoogleSQL facts"),
        };
        s.insert(stage.into(), out);
    }

    // Provenance, per output column.
    let out = match (&g.provenance, &r.provenance) {
        (Some(a), Some(b)) if a.len() == b.len() => {
            let d: Vec<String> = a
                .iter()
                .zip(b)
                .enumerate()
                .filter_map(|(i, (x, y))| set_diff(x, y).map(|d| format!("#{}: {d}", i + 1)))
                .collect();
            if d.is_empty() {
                Outcome::Agree
            } else {
                Outcome::Differ(d.join("; "))
            }
        }
        (Some(a), Some(b)) => Outcome::Differ(format!(
            "GoogleSQL {} columns; KumoSQL lineage {}",
            a.len(),
            b.len()
        )),
        (_, None) => Outcome::RustUnknown("lineage opaque or unavailable".into()),
        _ => na("no GoogleSQL facts"),
    };
    s.insert("provenance".into(), out);

    // Overload replay: KumoSQL's result type for GoogleSQL's chosen signature.
    let mut differ = Vec::new();
    let mut unknown = Vec::new();
    let mut compared = 0;
    for call in &g.calls {
        let Some(result) = replay(&call.name, &call.args) else {
            continue;
        };
        compared += 1;
        let sig = format!("{}({}) -> {}", call.name, call.args.join(", "), call.ret);
        match result {
            Some(t) => {
                let t = crate::types::normalize_type(&t.to_string());
                if t != call.ret {
                    differ.push(format!("{sig}: KumoSQL {t}"));
                }
            }
            None => unknown.push(sig),
        }
    }
    differ.dedup();
    unknown.dedup();
    s.insert(
        "signatures".into(),
        if !differ.is_empty() {
            Outcome::Differ(differ.join("; "))
        } else if !unknown.is_empty() {
            Outcome::RustUnknown(format!("no KumoSQL type for {}", unknown.join("; ")))
        } else if compared == 0 {
            na("no comparable call")
        } else {
            Outcome::Agree
        },
    );

    // Implicit coercions GoogleSQL inserted.
    let explicit = case.sql.to_ascii_uppercase().contains("CAST(");
    let mut bad = Vec::new();
    let mut checked = 0;
    for (from, to) in &g.casts {
        let (Some(f), Some(t)) = (GType::parse(from), GType::parse(to)) else {
            continue;
        };
        checked += 1;
        if !can_coerce(&f, &t) && !explicit {
            bad.push(format!("{from} -> {to}"));
        }
    }
    bad.dedup();
    s.insert(
        "coercions".into(),
        if !bad.is_empty() {
            Outcome::Differ(format!("KumoSQL does not coerce {}", bad.join(", ")))
        } else if checked == 0 {
            na("no cast")
        } else {
            Outcome::Agree
        },
    );
    s
}

pub fn compare(
    pin: &Pin,
    catalog: &Catalog,
    cases: &[Case],
    recording: &Recording,
    triage: &Triage,
    corpus_hashes: (String, String),
) -> Report {
    let mut problems = Vec::new();
    if recording.analyzer != pin.analyzer {
        problems.push("the recording is of another analyzer than pin.json".into());
    }
    if recording.common_flags != pin.common_flags || recording.profiles.len() != pin.profiles.len()
    {
        problems.push("analyzer flags or profiles differ from pin.json".into());
    }
    for profile in &pin.profiles {
        let Some(saved) = recording.profiles.get(&profile.name) else {
            problems.push(format!("missing profile {}", profile.name));
            continue;
        };
        if saved
            .flags
            .iter()
            .ne(pin.common_flags.iter().chain(&profile.flags))
        {
            problems.push(format!(
                "{}: analyzer flags differ from pin.json",
                profile.name
            ));
        }
        if saved.cases.len() != cases.len()
            || cases.iter().any(|case| !saved.cases.contains_key(&case.id))
        {
            problems.push(format!(
                "{}: recorded case IDs differ from corpus",
                profile.name
            ));
        }
    }
    if recording.catalog_sha256 != corpus_hashes.0 || recording.cases_sha256 != corpus_hashes.1 {
        problems.push("the corpus changed since the recording: run `record` again".into());
    }
    let primary = pin
        .profiles
        .iter()
        .find(|p| p.primary)
        .expect("a primary profile");
    let mut reports = Vec::new();
    for case in cases {
        let Some(rec) = recording
            .profiles
            .get(&primary.name)
            .and_then(|p| p.cases.get(&case.id))
        else {
            problems.push(format!("{}: not in the recording", case.id));
            continue;
        };
        let g = googlesql_facts(&rec.output, rec.first_line);
        let r = rust_facts(case, catalog);
        let mut profile_verdicts = BTreeMap::new();
        for (name, p) in &recording.profiles {
            if let Some(c) = p.cases.get(&case.id) {
                let v = googlesql_facts(&c.output, c.first_line).verdict;
                profile_verdicts.insert(
                    name.clone(),
                    if v.accepted() { "accepted" } else { "rejected" }.into(),
                );
            }
        }
        let stages = compare_case(case, &g, &r);
        reports.push(CaseReport {
            id: case.id.clone(),
            group: case.group.clone(),
            sql: case.sql.clone(),
            googlesql: g,
            kumosql: r,
            profile_verdicts,
            stages,
        });
    }

    // Reconcile with triage.
    let mut index: BTreeMap<(String, String), &TriageEntry> = BTreeMap::new();
    for e in &triage.entries {
        if !CLASSES.contains(&e.class.as_str()) {
            problems.push(format!(
                "triage {} {}: unknown class {}",
                e.case, e.stage, e.class
            ));
        }
        if index.insert((e.case.clone(), e.stage.clone()), e).is_some() {
            problems.push(format!("triage {} {}: duplicate entry", e.case, e.stage));
        }
    }
    let mut used = BTreeSet::new();
    let mut disagreements = Vec::new();
    for c in &reports {
        for (stage, outcome) in &c.stages {
            if let Outcome::Differ(detail) = outcome {
                let key = (c.id.clone(), stage.clone());
                let entry = index.get(&key);
                if entry.is_none() {
                    problems.push(format!(
                        "untriaged disagreement {} {}: {detail}",
                        c.id, stage
                    ));
                }
                used.insert(key);
                disagreements.push(Disagreement {
                    case: c.id.clone(),
                    stage: stage.clone(),
                    detail: detail.clone(),
                    class: entry.map(|e| e.class.clone()),
                    note: entry.map(|e| e.note.clone()),
                });
            }
        }
    }
    let stale_triage: Vec<String> = index
        .keys()
        .filter(|k| !used.contains(*k))
        .map(|(c, s)| format!("{c} {s}"))
        .collect();
    for s in &stale_triage {
        problems.push(format!("stale triage entry {s}: no such disagreement"));
    }

    // Controls.
    for (case, report) in cases.iter().zip(&reports) {
        match case.control.as_deref() {
            Some("configuration") => {
                let verdicts: BTreeSet<&String> = report.profile_verdicts.values().collect();
                if verdicts.len() < 2 {
                    problems.push(format!(
                        "configuration control {}: GoogleSQL gives the same verdict under every profile",
                        case.id
                    ));
                }
            }
            Some("planted") => {
                let planted = report
                    .stages
                    .values()
                    .any(|o| matches!(o, Outcome::Differ(_)));
                if !planted {
                    problems.push(format!(
                        "planted control {}: no disagreement reported",
                        case.id
                    ));
                }
            }
            _ => {}
        }
    }

    Report {
        analyzer_release: recording.analyzer.release.clone(),
        analyzer_commit: recording.analyzer.commit.clone(),
        analyzer_sha256: recording.analyzer.sha256.clone(),
        host: recording.host.clone(),
        primary_profile: primary.name.clone(),
        cases: reports,
        disagreements,
        stale_triage,
        problems,
    }
}
