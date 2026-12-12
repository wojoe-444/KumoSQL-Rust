//! Independent proof-path coverage of the harness's successful equivalence verdicts (#177).
//!
//! Research only. The denominator is every `proven` run of the fixed default corpus, in every
//! mode. For each, this module tries to record an exact Rust certificate
//! (`kumosql::prover::certificate::record`) on the very SQL, schema and options the prover saw,
//! and replays what it records. Recording and replay are separate Rust code paths from the prover
//! search, but they are still Rust: they are counted apart from independent Lean replay, which
//! this test never runs and never credits. The only Lean figure it states is the bound that Lean
//! cannot replay a certificate Rust never recorded.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path as FsPath;

use kumosql::prover::certificate::{record as record_certificate, replay, Certificate};
use kumosql::prover::{ProveOptions, ProverSchema};
use serde_json::{json, Value};

use crate::format::{json_files, Case, Expected, Mode};

/// Why `cases` are not the complete fixed benchmark, if they are not. The loaded case ids of each
/// origin must equal the committed `inventory` exactly, so a case file removed from disk, which
/// the directory listing alone cannot notice, fails the run whether or not a floor protects it.
/// Every directory must also exist and every case file in it must have loaded, under its file
/// name, with that origin; every case the raw floor protects must be present; and no override
/// may be set. A missing or partial corpus therefore fails the measurement instead of shrinking
/// its denominator.
pub fn benchmark_problems<'a>(
    dirs: &[(&FsPath, &'static str)],
    override_set: bool,
    inventory: &BTreeMap<String, BTreeSet<String>>,
    cases: &[Case],
    protected: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if inventory.values().all(BTreeSet::is_empty) {
        problems.push("the inventory lists no case".into());
    }
    for (origin, expected) in inventory {
        let loaded: BTreeSet<String> = cases
            .iter()
            .filter(|c| c.origin == origin)
            .map(|c| c.id.clone())
            .collect();
        for id in expected.difference(&loaded) {
            problems.push(format!("inventory {origin} case {id} is missing"));
        }
        for id in loaded.difference(expected) {
            problems.push(format!("{origin} case {id} is not in the inventory"));
        }
    }
    for c in cases.iter().filter(|c| !inventory.contains_key(c.origin)) {
        problems.push(format!(
            "case {} has origin {} outside the inventory",
            c.id, c.origin
        ));
    }
    if override_set {
        problems.push(
            "KUMOSQL_FOUR_MODE_CORPUS is set; the baseline measures the fixed corpus only".into(),
        );
    }
    for (dir, origin) in dirs {
        if !dir.is_dir() {
            problems.push(format!("{origin} directory {} is missing", dir.display()));
            continue;
        }
        let on_disk: BTreeSet<String> = match json_files(dir) {
            Ok(files) => files
                .iter()
                .filter_map(|p| p.file_stem()?.to_str().map(str::to_owned))
                .collect(),
            Err(e) => {
                problems.push(e);
                continue;
            }
        };
        let loaded: BTreeSet<String> = cases
            .iter()
            .filter(|c| c.origin == *origin)
            .map(|c| c.id.clone())
            .collect();
        if on_disk.is_empty() {
            problems.push(format!(
                "{origin} directory {} holds no case",
                dir.display()
            ));
        }
        for id in on_disk.difference(&loaded) {
            problems.push(format!("{origin} case file {id} was not loaded"));
        }
        for id in loaded.difference(&on_disk) {
            problems.push(format!("{origin} case {id} has no case file of that name"));
        }
    }
    let ids: BTreeSet<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    for id in protected {
        if !ids.contains(id) {
            problems.push(format!("protected case {id} is missing"));
        }
    }
    problems
}
use crate::modes::{input, ModeInput, RUN_TIMEOUT};
use crate::score::Record;

/// Which way round a certificate was recorded. `record` only rewrites the more complex query
/// into the simpler one, so a pair proved as (left, right) may certify as (right, left). Bag
/// equality is symmetric, and both directions bind the same two SQL texts and schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    LeftToRight,
    RightToLeft,
}

impl Direction {
    pub fn name(self) -> &'static str {
        match self {
            Direction::LeftToRight => "left_to_right",
            Direction::RightToLeft => "right_to_left",
        }
    }
}

/// What happened to one successful verdict on the certificate path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Path {
    /// Recorded and replayed by Rust on the same inputs.
    Replayed {
        direction: Direction,
        rules: Vec<String>,
    },
    /// Recorded, but Rust replay of that exact certificate on the same inputs failed.
    ReplayFailed { direction: Direction },
    /// No certificate: the mode supplies no schema, which `record` requires.
    NoSchema,
    /// No certificate in either direction: outside the v1 rule and SQL scope.
    OutsideScope,
}

impl Path {
    pub fn class(&self) -> &'static str {
        match self {
            Path::Replayed { .. } => "rust_replayed",
            Path::ReplayFailed { .. } => "rust_replay_failed",
            Path::NoSchema => "gap_no_schema",
            Path::OutsideScope => "gap_outside_certificate_scope",
        }
    }
}

/// One successful verdict and its certificate path.
pub struct Entry {
    pub id: String,
    pub family: String,
    pub origin: &'static str,
    pub mode: Mode,
    pub credit: &'static str,
    /// The same text on both sides up to whitespace: no rewrite to certify.
    pub identity: bool,
    pub path: Path,
    /// The certificate and the exact inputs it binds, when one was recorded.
    pub bound: Option<(Certificate, String, String, Value)>,
}

/// A certificate recorded for a run the prover did not prove. Reported, never credited.
pub struct Unproved {
    pub id: String,
    pub mode: Mode,
    pub expected: Expected,
    pub status: &'static str,
    pub direction: Direction,
    /// The certificate, its before and after SQL, and whether Rust replays it on them.
    pub certificate: Certificate,
    pub before: String,
    pub after: String,
    pub replays: bool,
}

pub struct Coverage {
    pub runs: usize,
    pub entries: Vec<Entry>,
    pub unproved: Vec<Unproved>,
}

/// The options the harness's prover ran with. `record` and `replay` ignore the time limit and
/// the search settings, and refuse anything but unordered bags with default syntax.
fn options(input: &ModeInput) -> ProveOptions {
    ProveOptions {
        schema: input.schema.clone(),
        timeout: Some(RUN_TIMEOUT),
        ..ProveOptions::default()
    }
}

/// Try both directions, left to right first.
fn record_either(
    left: &str,
    right: &str,
    options: &ProveOptions,
) -> Option<(Direction, Certificate, String, String)> {
    if let Ok(c) = record_certificate(left, right, options) {
        return Some((Direction::LeftToRight, c, left.into(), right.into()));
    }
    if let Ok(c) = record_certificate(right, left, options) {
        return Some((Direction::RightToLeft, c, right.into(), left.into()));
    }
    None
}

/// The ordered column layout of every table in a schema, as the #171 adapter reads one.
fn layout(schema: &ProverSchema) -> Value {
    let mut tables = BTreeMap::new();
    for (name, table) in &schema.tables {
        let columns: Vec<Value> = table
            .columns
            .iter()
            .map(|c| json!([c, table.types.get(c)]))
            .collect();
        tables.insert(name.clone(), Value::Array(columns));
    }
    json!(tables)
}

pub fn group_distinct_report(cases: &[Case], records: &[Record]) -> Value {
    use kumosql::prover::certificate::group_distinct;
    let mut recordings = Vec::new();
    let mut proven = 0;
    for run in records.iter().filter(|run| run.status == "proven") {
        proven += 1;
        let case = cases.iter().find(|case| case.id == run.id).unwrap();
        let input = input(case, run.mode).unwrap();
        let opts = options(&input);
        let before = &input.left_sql;
        let after = &input.right_sql;
        if let Ok(cert) = group_distinct::record(before, after, &opts) {
            assert_eq!(case.expected, Expected::Equivalent);
            group_distinct::replay(&cert, before, after, &opts).unwrap();
            recordings.push(json!({
                "origin": run.origin, "id": run.id, "mode": run.mode.name(), "status": run.status,
                "before": before, "after": after, "layout": layout(input.schema.as_ref().unwrap()),
                "certificate": cert,
            }));
        }
    }
    let inventory: Vec<_> = records
        .iter()
        .map(|run| json!([run.origin, run.id, run.mode.name(), run.status]))
        .collect();
    json!({"runs": records.len(), "proven": proven, "recordings": recordings, "inventory": inventory})
}

/// Measure the certificate path for every record. `records` must come from one run of the suite
/// over `cases`; inputs are rebuilt from the case, which is deterministic, so the prover is not
/// run again.
pub fn measure(cases: &[Case], records: &[Record]) -> Coverage {
    let by_id: BTreeMap<&str, &Case> = cases.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut entries = Vec::new();
    let mut unproved = Vec::new();
    for r in records {
        let case = by_id[r.id.as_str()];
        let Ok(input) = input(case, r.mode) else {
            assert_ne!(r.status, "proven", "{} proved without an input", r.id);
            continue;
        };
        let opts = options(&input);
        let recorded = input
            .schema
            .as_ref()
            .and_then(|_| record_either(&input.left_sql, &input.right_sql, &opts));
        if r.status != "proven" {
            if let Some((direction, certificate, before, after)) = recorded {
                let replays = replay(&certificate, &before, &after, &opts).is_ok();
                unproved.push(Unproved {
                    id: r.id.clone(),
                    mode: r.mode,
                    expected: case.expected,
                    status: r.status,
                    direction,
                    certificate,
                    before,
                    after,
                    replays,
                });
            }
            continue;
        }
        let (path, bound) = match (&input.schema, recorded) {
            (None, _) => (Path::NoSchema, None),
            (Some(_), None) => (Path::OutsideScope, None),
            (Some(schema), Some((direction, cert, before, after))) => {
                let path = match replay(&cert, &before, &after, &opts) {
                    Ok(()) => Path::Replayed {
                        direction,
                        rules: cert.steps.iter().map(|s| format!("{:?}", s.rule)).collect(),
                    },
                    Err(_) => Path::ReplayFailed { direction },
                };
                (path, Some((cert, before, after, layout(schema))))
            }
        };
        entries.push(Entry {
            id: r.id.clone(),
            family: r.family.clone(),
            origin: r.origin,
            mode: r.mode,
            credit: r.credit.class(),
            identity: r.identity,
            path,
            bound,
        });
    }
    Coverage {
        runs: records.len(),
        entries,
        unproved,
    }
}

impl Coverage {
    pub fn count(&self, class: &str) -> usize {
        self.entries
            .iter()
            .filter(|e| e.path.class() == class)
            .count()
    }

    pub fn recorded(&self) -> usize {
        self.entries.iter().filter(|e| e.bound.is_some()).count()
    }

    /// Everything that makes the counts unreportable. Every recording, proven or not, must
    /// replay on the inputs it was recorded from; a recording for an unproven run must be for a
    /// pair expected `equivalent`; and the denominator must be non-empty.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.entries.is_empty() {
            problems.push("no successful verdict to measure".into());
        }
        for e in &self.entries {
            if let Path::ReplayFailed { direction } = e.path {
                problems.push(format!(
                    "{} [{}] recorded {} but Rust replay failed",
                    e.id,
                    e.mode.name(),
                    direction.name()
                ));
            }
        }
        for u in &self.unproved {
            if !u.replays {
                problems.push(format!(
                    "{} [{}] recorded {} for an unproven run but Rust replay failed",
                    u.id,
                    u.mode.name(),
                    u.direction.name()
                ));
            }
            if u.expected != Expected::Equivalent {
                problems.push(format!(
                    "{} [{}] certificate recorded for a pair expected {:?}",
                    u.id,
                    u.mode.name(),
                    u.expected
                ));
            }
        }
        problems
    }

    /// With `inputs`, the JSON includes the synthetic SQL, layout and certificate for each
    /// recorded proven run, for an optional offline Lean step.
    pub fn to_json(&self, inputs: bool) -> Value {
        let mut by_mode: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
        let mut by_family: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
        for e in &self.entries {
            *by_mode
                .entry(e.mode.name())
                .or_default()
                .entry(e.path.class())
                .or_default() += 1;
            *by_family
                .entry(e.family.as_str())
                .or_default()
                .entry(e.path.class())
                .or_default() += 1;
        }
        let distinct: std::collections::BTreeSet<&str> =
            self.entries.iter().map(|e| e.id.as_str()).collect();
        let mut by_credit: BTreeMap<&str, usize> = BTreeMap::new();
        for e in &self.entries {
            *by_credit.entry(e.credit).or_default() += 1;
        }
        let certificates: Vec<Value> = self
            .entries
            .iter()
            .filter_map(|e| {
                let (cert, before, after, layout) = e.bound.as_ref()?;
                let (direction, rules) = match &e.path {
                    Path::Replayed { direction, rules } => (*direction, rules.clone()),
                    Path::ReplayFailed { direction } => (*direction, Vec::new()),
                    _ => return None,
                };
                let mut v = json!({
                    "id": e.id, "mode": e.mode.name(), "direction": direction.name(),
                    "rust_replay": e.path.class(), "rules": rules,
                    "lean": "not_run_by_this_test",
                });
                if inputs {
                    v["before_sql"] = json!(before);
                    v["after_sql"] = json!(after);
                    v["layout"] = layout.clone();
                    v["certificate"] = serde_json::to_value(cert).unwrap();
                }
                Some(v)
            })
            .collect();
        json!({
            "format": "kumosql-certificate-coverage-1",
            "benchmark": "four-mode harness default corpus (smoke + bigquery_v1)",
            "runs": self.runs,
            "denominator": {
                "proven_runs": self.entries.len(),
                "distinct_proven_cases": distinct.len(),
                "identity_pair_runs": self.entries.iter().filter(|e| e.identity).count(),
                "by_harness_credit": by_credit,
            },
            "rust_certificate": {
                "recorded": self.recorded(),
                "replayed": self.count("rust_replayed"),
                "replay_failed": self.count("rust_replay_failed"),
                "gap_no_schema": self.count("gap_no_schema"),
                "gap_outside_certificate_scope": self.count("gap_outside_certificate_scope"),
            },
            "lean_independent_replay": {
                "measured_by_this_test": false,
                "upper_bound": self.recorded(),
                "note": "Lean can only replay a certificate Rust recorded for the same inputs; the #171 fixtures are not benchmark cases and earn no credit here",
            },
            "recorded_outside_denominator": self.unproved.iter().map(|u| json!({
                "id": u.id, "mode": u.mode.name(), "expected": format!("{:?}", u.expected),
                "status": u.status, "direction": u.direction.name(), "rust_replays": u.replays,
            })).collect::<Vec<_>>(),
            "by_mode": by_mode,
            "by_family": by_family,
            "certificates": certificates,
        })
    }

    pub fn summary(&self) -> String {
        let mut out = String::new();
        let distinct: std::collections::BTreeSet<&str> =
            self.entries.iter().map(|e| e.id.as_str()).collect();
        out.push_str(&format!(
            "certificate coverage of proven runs: {} proven of {} runs ({} distinct cases, {} identity-pair runs)\n",
            self.entries.len(),
            self.runs,
            distinct.len(),
            self.entries.iter().filter(|e| e.identity).count()
        ));
        out.push_str(&format!(
            "  rust recorded {} | rust replayed {} | replay failed {} | gap: no schema {} | gap: outside scope {}\n",
            self.recorded(),
            self.count("rust_replayed"),
            self.count("rust_replay_failed"),
            self.count("gap_no_schema"),
            self.count("gap_outside_certificate_scope"),
        ));
        out.push_str(&format!(
            "  lean independent replay: not run here; upper bound {} (certificates recorded)\n",
            self.recorded()
        ));
        out.push_str(&format!(
            "  certificates recorded outside the denominator (not proven): {}\n",
            self.unproved.len()
        ));
        for mode in Mode::ALL {
            let in_mode: Vec<&Entry> = self.entries.iter().filter(|e| e.mode == mode).collect();
            let rec = in_mode.iter().filter(|e| e.bound.is_some()).count();
            out.push_str(&format!(
                "  {:9} proven {:3} recorded {:3}\n",
                mode.name(),
                in_mode.len(),
                rec
            ));
        }
        for u in &self.unproved {
            out.push_str(&format!(
                "  recorded, not proven: {} [{}] prover {} expected {:?} {} replays={}\n",
                u.id,
                u.mode.name(),
                u.status,
                u.expected,
                u.direction.name(),
                u.replays
            ));
        }
        for e in self.entries.iter().filter(|e| e.bound.is_some()) {
            out.push_str(&format!(
                "  recorded: {} [{}] {} {:?} credit={}\n",
                e.id,
                e.mode.name(),
                e.origin,
                e.path,
                e.credit
            ));
        }
        out
    }
}
