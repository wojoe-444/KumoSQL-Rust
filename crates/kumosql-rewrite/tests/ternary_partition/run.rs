//! Seeded cases, the suite runner, budgets and the machine-readable report.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value as Json};

use super::classify::{
    classify, execute, nan_possible, prove, replay, Classified, FindingKind, ProverVerdict, Replay,
};
use super::data::Db;
use super::data::Ty;
use super::expr::{and, or, CallKind, Expr, Gen, GenConfig};
use super::oracle::{
    check_guard, check_tlp, original_sql, truth_counts, Partition, Source, Tlp, Variant,
};
use super::rng::Rng;
use super::rules::{apply_chain, random_chain, Claim, Step, KUMOSQL_PIPELINE};
use super::shrink::{shrink, ShrinkBudget, Subject};

/// Execution budgets. Every bound is explicit and reported.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    pub cases: usize,
    pub time: Duration,
    /// Rows of `t` per generated database (`u` holds at most three).
    pub max_rows: usize,
    /// Seeded databases per case besides the case's own and the boundary database.
    pub extra_dbs: usize,
    pub max_depth: u32,
    pub prover_timeout: Duration,
    pub shrink_attempts: usize,
    /// Off (`None`) by default, so shrinking is bounded by attempts only and its result does not depend on
    /// machine load. `KUMOSQL_TLP_SHRINK_SECS` sets it for an exploratory extended run.
    pub shrink_time: Option<Duration>,
    /// Findings shrunk per run (the rest are reported unshrunk).
    pub max_shrunk: usize,
}

impl Budget {
    /// The bounded offline smoke suite run by `cargo test`.
    pub fn smoke() -> Budget {
        Budget {
            cases: 160,
            time: Duration::from_secs(60),
            max_rows: 5,
            extra_dbs: 1,
            max_depth: 3,
            prover_timeout: Duration::from_secs(2),
            shrink_attempts: 400,
            shrink_time: None,
            max_shrunk: 6,
        }
    }

    /// The opt-in run: thousands of cases by default, every bound overridable from the environment.
    pub fn extended() -> Budget {
        let d = Budget::extended_defaults();
        let env = |name: &str, default: u64| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        Budget {
            cases: env("KUMOSQL_TLP_CASES", d.cases as u64) as usize,
            time: Duration::from_secs(env("KUMOSQL_TLP_TIME_SECS", d.time.as_secs())),
            max_rows: env("KUMOSQL_TLP_MAX_ROWS", d.max_rows as u64) as usize,
            extra_dbs: env("KUMOSQL_TLP_EXTRA_DBS", d.extra_dbs as u64) as usize,
            max_depth: env("KUMOSQL_TLP_MAX_DEPTH", d.max_depth as u64) as u32,
            prover_timeout: Duration::from_millis(env(
                "KUMOSQL_TLP_PROVER_TIMEOUT_MS",
                d.prover_timeout.as_millis() as u64,
            )),
            shrink_attempts: env("KUMOSQL_TLP_SHRINK_ATTEMPTS", d.shrink_attempts as u64) as usize,
            shrink_time: std::env::var("KUMOSQL_TLP_SHRINK_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .map(Duration::from_secs)
                .or(d.shrink_time),
            max_shrunk: env("KUMOSQL_TLP_MAX_SHRUNK", d.max_shrunk as u64) as usize,
        }
    }

    /// The extended budget without environment overrides (what a recorded `extended` seed replays under).
    pub fn extended_defaults() -> Budget {
        Budget {
            cases: 3000,
            time: Duration::from_secs(1800),
            max_rows: 6,
            extra_dbs: 3,
            max_depth: 4,
            prover_timeout: Duration::from_secs(3),
            shrink_attempts: 1500,
            shrink_time: None,
            max_shrunk: 25,
        }
    }

    pub fn to_json(self) -> Json {
        json!({
            "cases": self.cases,
            "time_secs": self.time.as_secs(),
            "max_rows": self.max_rows,
            "extra_dbs": self.extra_dbs,
            "max_depth": self.max_depth,
            "prover_timeout_ms": self.prover_timeout.as_millis() as u64,
            "shrink_attempts": self.shrink_attempts,
            "shrink_time_secs": self.shrink_time.map(|t| t.as_secs()),
            "max_shrunk": self.max_shrunk,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Total,
    Partial,
    Volatile,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Total => "total",
            Kind::Partial => "partial",
            Kind::Volatile => "volatile",
        }
    }
}

/// One generated case. Everything follows from `seed` and the budget's generation bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Case {
    pub seed: u64,
    pub kind: Kind,
    pub source: Source,
    pub variant: Variant,
    pub pred: Expr,
    pub dbs: Vec<Db>,
    pub chain: Vec<&'static str>,
}

impl Case {
    pub fn generate(seed: u64, budget: &Budget) -> Case {
        let mut rng = Rng::new(seed);
        let roll = rng.below(100);
        let mut kind = match roll {
            0..=59 => Kind::Total,
            60..=91 => Kind::Partial,
            _ => Kind::Volatile,
        };
        let source = if rng.percent(20) {
            Source::LeftJoin
        } else {
            Source::Table
        };
        let variant = match rng.below(100) {
            0..=69 => Variant::Where,
            70..=84 => Variant::Distinct,
            _ => Variant::Count,
        };
        let cfg = GenConfig {
            depth: 1 + rng.below(budget.max_depth as usize) as u32,
            partial: kind == Kind::Partial,
            volatile: false,
            join: source == Source::LeftJoin,
        };
        let mut pred = {
            let mut g = Gen { rng: &mut rng, cfg };
            g.predicate(cfg.depth)
        };
        if kind == Kind::Volatile {
            let rand = Expr::Call {
                name: "RAND_LT_HALF",
                args: vec![],
                ty: Ty::Bool,
                kind: CallKind::Volatile,
            };
            pred = if rng.percent(50) {
                and(rand, pred)
            } else {
                or(pred, rand)
            };
        }
        if kind == Kind::Partial && !pred.partial() {
            kind = Kind::Total;
        }
        let mut db_rng = rng.fork(1);
        let mut dbs = vec![Db::generate(&mut db_rng, budget.max_rows), Db::boundary()];
        for _ in 0..budget.extra_dbs {
            dbs.push(Db::generate(&mut db_rng, budget.max_rows));
        }
        let start = Partition::tlp(source, variant, pred.clone());
        let mut chain_rng = rng.fork(2);
        let chain = applicable(&start, &random_chain(&mut chain_rng));
        Case {
            seed,
            kind,
            source,
            variant,
            pred,
            dbs,
            chain,
        }
    }

    pub fn subject(&self) -> Subject {
        Subject {
            source: self.source,
            variant: self.variant,
            pred: self.pred.clone(),
            chain: self.chain.clone(),
            db: self.dbs[0].clone(),
        }
    }
}

/// Keep the rules of `chain` that apply, in order.
pub fn applicable(start: &Partition, chain: &[&'static str]) -> Vec<&'static str> {
    let mut kept: Vec<&'static str> = Vec::new();
    for name in chain {
        let mut trial = kept.clone();
        trial.push(name);
        if apply_chain(start, &trial).is_some() {
            kept = trial;
        }
    }
    kept
}

/// A classified step with the evidence needed to report it.
#[derive(Debug, Clone)]
pub struct StepResult {
    pub step: Step,
    pub verdict: ProverVerdict,
    pub classified: Classified,
}

pub fn check_step(
    step: &Step,
    source: Source,
    pred: &Expr,
    dbs: &[Db],
    prover_timeout: Duration,
) -> StepResult {
    let verdict = prove(&step.before, &step.after, prover_timeout);
    let replayed = match &verdict {
        ProverVerdict::Refuted { witness, .. } => Some(replay(&step.before, &step.after, witness)),
        _ => None,
    };
    let exec = execute(&step.before, &step.after, dbs);
    let classified = classify(
        step.claim,
        step.rule == KUMOSQL_PIPELINE,
        &verdict,
        replayed.as_ref(),
        &exec,
        &|db: &Db| nan_possible(source, pred, db),
    );
    StepResult {
        step: step.clone(),
        verdict,
        classified,
    }
}

/// The TLP identity as a step: the unpartitioned query rewritten to its partition, safe by construction.
pub fn identity_step(source: Source, variant: Variant, pred: &Expr) -> Step {
    Step {
        rule: "tlp_identity",
        before: original_sql(source, variant),
        after: Partition::tlp(source, variant, pred.clone()).sql(),
        claim: Claim::Safe,
        verification: None,
        truly_safe: true,
    }
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub kind: FindingKind,
    pub case_seed: u64,
    pub rule: &'static str,
    /// The rule wrongly claimed safe by construction (a planted fault the harness must catch).
    pub planted: bool,
    pub subject: Subject,
    pub left_sql: String,
    pub right_sql: String,
    pub prover: String,
    pub assumptions: Vec<String>,
    pub witness: Option<(Db, Json, Json)>,
    pub note: String,
    pub shrunk: Option<ShrinkInfo>,
}

#[derive(Debug, Clone)]
pub struct ShrinkInfo {
    pub attempts: usize,
    pub accepted: usize,
    pub exhausted: bool,
    pub before: (usize, usize, usize),
    pub after: (usize, usize, usize),
}

impl Finding {
    pub fn to_json(&self) -> Json {
        json!({
            "kind": self.kind.name(),
            "planted": self.planted,
            "case_seed": self.case_seed,
            "rule": self.rule,
            "chain": self.subject.chain,
            "source": self.subject.source.name(),
            "variant": self.subject.variant.name(),
            "predicate": self.subject.pred.sql(),
            "left_sql": self.left_sql,
            "right_sql": self.right_sql,
            "prover": self.prover,
            "assumptions": self.assumptions,
            "witness": self.witness.as_ref().map(|(db, l, r)| json!({"tables": db.to_json(), "left_bag": l, "right_bag": r})),
            "note": self.note,
            "shrunk": self.shrunk.as_ref().map(|s| json!({
                "attempts": s.attempts, "accepted": s.accepted, "exhausted": s.exhausted,
                "chain_pred_rows_before": [s.before.0, s.before.1, s.before.2],
                "chain_pred_rows_after": [s.after.0, s.after.1, s.after.2],
            })),
        })
    }
}

/// Does `subject` still show `kind` at a step of `rule`? Runs the chain on the subject's own database only.
pub fn reproduces(
    subject: &Subject,
    rule_name: &str,
    kind: FindingKind,
    prover_timeout: Duration,
) -> Option<StepResult> {
    let dbs = std::slice::from_ref(&subject.db);
    if kind == FindingKind::IdentityViolation {
        if subject.pred.volatile() || subject.pred.partial() {
            return None;
        }
        return match check_tlp(subject.source, subject.variant, &subject.pred, &subject.db) {
            Tlp::Violated { .. } => Some(check_step(
                &identity_step(subject.source, subject.variant, &subject.pred),
                subject.source,
                &subject.pred,
                dbs,
                prover_timeout,
            )),
            _ => None,
        };
    }
    let steps = if rule_name == "tlp_identity" {
        vec![identity_step(
            subject.source,
            subject.variant,
            &subject.pred,
        )]
    } else {
        apply_chain(
            &Partition::tlp(subject.source, subject.variant, subject.pred.clone()),
            &subject.chain,
        )?
    };
    steps
        .iter()
        .filter(|s| s.rule == rule_name)
        .map(|s| check_step(s, subject.source, &subject.pred, dbs, prover_timeout))
        .find(|r| r.classified.findings.contains(&kind))
}

fn finding_from(
    kind: FindingKind,
    case_seed: u64,
    subject: Subject,
    r: &StepResult,
    note: String,
) -> Finding {
    let assumptions = match &r.verdict {
        ProverVerdict::Proven { assumptions, .. } => assumptions.clone(),
        _ => vec![],
    };
    let witness = match (&r.classified.witness, &r.verdict) {
        (Some(d), _) => Some((d.db.clone(), d.left.to_json(), d.right.to_json())),
        (
            None,
            ProverVerdict::Refuted {
                witness: Ok(db), ..
            },
        ) if kind == FindingKind::BadWitness => {
            match replay(&r.step.before, &r.step.after, &Ok(db.clone())) {
                Replay::Agrees(bag) => Some((db.clone(), bag.to_json(), bag.to_json())),
                _ => None,
            }
        }
        _ => None,
    };
    Finding {
        kind,
        case_seed,
        rule: r.step.rule,
        planted: kind == FindingKind::UnsafeMarkedSafe
            && r.step.claim == Claim::Safe
            && !r.step.truly_safe,
        subject,
        left_sql: r.step.before.clone(),
        right_sql: r.step.after.clone(),
        prover: r.classified.prover.to_string(),
        assumptions,
        witness,
        note,
        shrunk: None,
    }
}

/// Shrink a finding while it keeps its kind at a step of the same rule, then re-derive its evidence.
pub fn shrink_finding(f: &Finding, budget: &Budget) -> Finding {
    let mut check = |s: &Subject| reproduces(s, f.rule, f.kind, budget.prover_timeout).is_some();
    let shrunk = shrink(
        f.subject.clone(),
        &mut check,
        ShrinkBudget {
            max_attempts: budget.shrink_attempts,
            time: budget.shrink_time,
        },
    );
    if shrunk.not_reproducible {
        let mut out = f.clone();
        out.note = format!(
            "{} (not reproducible on its own database; not shrunk)",
            f.note
        );
        return out;
    }
    let r = reproduces(&shrunk.subject, f.rule, f.kind, budget.prover_timeout)
        .expect("shrunk subject reproduces");
    let mut out = finding_from(
        f.kind,
        f.case_seed,
        shrunk.subject.clone(),
        &r,
        f.note.clone(),
    );
    out.shrunk = Some(ShrinkInfo {
        attempts: shrunk.attempts,
        accepted: shrunk.accepted,
        exhausted: shrunk.exhausted,
        before: f.subject.weight(),
        after: shrunk.subject.weight(),
    });
    out
}

type Counts = BTreeMap<String, BTreeMap<String, usize>>;

fn bump(c: &mut Counts, group: &str, key: &str) {
    *c.entry(group.to_string())
        .or_default()
        .entry(key.to_string())
        .or_default() += 1;
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub seed: u64,
    pub cases_run: usize,
    pub stopped_by: &'static str,
    pub elapsed: Duration,
    /// Per case kind, per TLP outcome (case x database).
    pub tlp: Counts,
    /// Per family tag, per TLP outcome.
    pub families: Counts,
    /// TRUE / FALSE / NULL rows of `P` over every evaluated database.
    pub truth: [usize; 3],
    pub guard: BTreeMap<String, usize>,
    /// Per rule: step outcomes and prover labels.
    pub rules: Counts,
    pub findings: Vec<Finding>,
}

impl Report {
    pub fn unexpected(&self) -> Vec<&Finding> {
        self.findings.iter().filter(|f| !f.planted).collect()
    }

    pub fn count(&self, group: &Counts, outer: &str, inner: &str) -> usize {
        group
            .get(outer)
            .and_then(|m| m.get(inner))
            .copied()
            .unwrap_or(0)
    }

    /// Without the wall-clock fields, for determinism checks.
    pub fn deterministic_json(&self) -> Json {
        let mut j = self.to_json();
        let obj = j.as_object_mut().unwrap();
        obj.remove("elapsed_ms");
        for f in obj.get_mut("findings").unwrap().as_array_mut().unwrap() {
            f.as_object_mut().unwrap().remove("shrunk");
        }
        j
    }

    pub fn to_json(&self) -> Json {
        let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
        for f in &self.findings {
            *by_kind
                .entry(if f.planted {
                    "planted_detected"
                } else {
                    f.kind.name()
                })
                .or_default() += 1;
        }
        json!({
            "format": "kumosql.ternary_partition.report.v1",
            "evidence": "finite execution on synthetic databases through kumosql-eval; agreement is test evidence only, never a proof",
            "seed": self.seed,
            "cases_run": self.cases_run,
            "stopped_by": self.stopped_by,
            "elapsed_ms": self.elapsed.as_millis() as u64,
            "tlp_by_kind": self.tlp,
            "tlp_by_family": self.families,
            "truth_values": {"true": self.truth[0], "false": self.truth[1], "null": self.truth[2]},
            "guarded_evaluation": self.guard,
            "rules": self.rules,
            "finding_counts": by_kind,
            "findings": self.findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
        })
    }
}

impl Report {
    fn merge(&mut self, other: Report) {
        self.cases_run += other.cases_run;
        for (k, inner) in other.tlp {
            let dst = self.tlp.entry(k).or_default();
            for (k2, v) in inner {
                *dst.entry(k2).or_default() += v;
            }
        }
        for (k, inner) in other.families {
            let dst = self.families.entry(k).or_default();
            for (k2, v) in inner {
                *dst.entry(k2).or_default() += v;
            }
        }
        for (a, b) in self.truth.iter_mut().zip(other.truth) {
            *a += b;
        }
        for (k, v) in other.guard {
            *self.guard.entry(k).or_default() += v;
        }
        for (k, inner) in other.rules {
            let dst = self.rules.entry(k).or_default();
            for (k2, v) in inner {
                *dst.entry(k2).or_default() += v;
            }
        }
        self.findings.extend(other.findings);
    }
}

/// Run `budget.cases` cases from `seed` (or until the time budget). Findings are shrunk up to
/// `budget.max_shrunk`, unexpected ones first.
pub fn run_suite(seed: u64, budget: &Budget) -> Report {
    let started = Instant::now();
    let mut report = Report {
        seed,
        stopped_by: "case_limit",
        ..Report::default()
    };
    let mut seen_planted: BTreeMap<&str, usize> = BTreeMap::new();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8)
        .min(budget.cases.max(1));
    if workers > 1 && budget.cases >= 8 {
        let indices: Vec<usize> = (0..budget.cases).collect();
        let chunk_size = indices.len().div_ceil(workers).max(1);
        let parts: Vec<(Report, bool)> = std::thread::scope(|s| {
            let handles: Vec<_> = indices
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut local = Report::default();
                        let mut timed_out = false;
                        for &index in chunk {
                            if started.elapsed() > budget.time {
                                timed_out = true;
                                break;
                            }
                            let case = Case::generate(Rng::case_seed(seed, index as u64), budget);
                            run_case(&case, budget, &mut local);
                            local.cases_run += 1;
                        }
                        (local, timed_out)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (part, timed_out) in parts {
            report.merge(part);
            if timed_out {
                report.stopped_by = "time_limit";
            }
        }
    } else {
        for index in 0..budget.cases {
            if started.elapsed() > budget.time {
                report.stopped_by = "time_limit";
                break;
            }
            let case = Case::generate(Rng::case_seed(seed, index as u64), budget);
            run_case(&case, budget, &mut report);
            report.cases_run += 1;
        }
    }
    // Shrink: every unexpected finding first, then one planted finding per rule.
    let mut order: Vec<usize> = (0..report.findings.len()).collect();
    order.sort_by_key(|&k| report.findings[k].planted);
    let mut shrunk = 0;
    for k in order {
        if shrunk >= budget.max_shrunk {
            break;
        }
        let f = &report.findings[k];
        if f.planted {
            let n = seen_planted.entry(f.rule).or_default();
            *n += 1;
            if *n > 1 {
                continue;
            }
        }
        report.findings[k] = shrink_finding(f, budget);
        shrunk += 1;
    }
    report.elapsed = started.elapsed();
    report
}

pub fn run_case(case: &Case, budget: &Budget, report: &mut Report) {
    let mut tags: Vec<String> = case.pred.tags().into_iter().map(String::from).collect();
    tags.push(format!("source:{}", case.source.name()));
    tags.push(format!("variant:{}", case.variant.name()));
    tags.push(format!("kind:{}", case.kind.name()));
    let mut violated = false;
    for db in &case.dbs {
        let tlp = check_tlp(case.source, case.variant, &case.pred, db);
        bump(&mut report.tlp, case.kind.name(), tlp.label());
        for t in &tags {
            bump(&mut report.families, t, tlp.label());
        }
        match &tlp {
            Tlp::Violated { .. } if case.kind == Kind::Total => violated = true,
            Tlp::Violated { .. } => {}
            Tlp::AnalysisError { message, .. } => {
                report.findings.push(Finding {
                    kind: FindingKind::EvaluatorFailure,
                    case_seed: case.seed,
                    rule: "tlp_identity",
                    planted: false,
                    subject: case.subject(),
                    left_sql: original_sql(case.source, case.variant),
                    right_sql: Partition::tlp(case.source, case.variant, case.pred.clone()).sql(),
                    prover: String::new(),
                    assumptions: vec![],
                    witness: None,
                    note: format!("the evaluator rejected generated SQL: {message}"),
                    shrunk: None,
                });
            }
            _ => {}
        }
        if case.kind != Kind::Volatile {
            if let Some(c) = truth_counts(case.source, &case.pred, db) {
                for (total, n) in report.truth.iter_mut().zip(c) {
                    *total += n;
                }
            }
        }
    }
    if violated {
        let step = identity_step(case.source, case.variant, &case.pred);
        let r = check_step(
            &step,
            case.source,
            &case.pred,
            &case.dbs,
            budget.prover_timeout,
        );
        let mut subject = case.subject();
        if let Some(d) = &r.classified.witness {
            subject.db = d.db.clone();
        }
        let mut f = finding_from(
            FindingKind::IdentityViolation,
            case.seed,
            subject,
            &r,
            "TLP identity violated for a total, deterministic predicate".into(),
        );
        f.rule = "tlp_identity";
        report.findings.push(f);
    }
    if case.kind == Kind::Partial {
        let guarded = case.pred.guarded();
        for db in &case.dbs {
            let tlp = check_tlp(case.source, case.variant, &guarded, db);
            *report
                .guard
                .entry(format!("guarded_tlp_{}", tlp.label()))
                .or_default() += 1;
            if !matches!(tlp, Tlp::Holds) {
                let mut subject = case.subject();
                subject.pred = guarded.clone();
                subject.db = db.clone();
                report.findings.push(Finding {
                    kind: FindingKind::IdentityViolation,
                    case_seed: case.seed,
                    rule: "guarded_tlp",
                    planted: false,
                    subject,
                    left_sql: original_sql(case.source, case.variant),
                    right_sql: Partition::tlp(case.source, case.variant, guarded.clone()).sql(),
                    prover: String::new(),
                    assumptions: vec![],
                    witness: None,
                    note: format!(
                        "the guarded predicate did not satisfy the identity: {}",
                        tlp.label()
                    ),
                    shrunk: None,
                });
            }
            if !case.pred.reads_u() {
                let g = check_guard(&case.pred, &guarded, db);
                *report.guard.entry("rows_checked".into()).or_default() += g.rows;
                *report.guard.entry("rows_agreeing".into()).or_default() += g.agreeing;
                *report
                    .guard
                    .entry("rows_error_absorbed".into())
                    .or_default() += g.absorbed_errors;
                *report.guard.entry("rows_disagreeing".into()).or_default() +=
                    g.disagreements.len();
                if let Some(first) = g.disagreements.first() {
                    let mut subject = case.subject();
                    subject.db = db.clone();
                    report.findings.push(Finding {
                        kind: FindingKind::IdentityViolation,
                        case_seed: case.seed,
                        rule: "guard_oracle",
                        planted: false,
                        subject,
                        left_sql: case.pred.sql(),
                        right_sql: guarded.sql(),
                        prover: String::new(),
                        assumptions: vec![],
                        witness: None,
                        note: format!("guarded and unguarded predicates disagree: {first}"),
                        shrunk: None,
                    });
                }
            }
        }
    }
    // The identity pair through the prover (total, deterministic predicates only: the prover does not model
    // run-time errors).
    let mut steps: Vec<Step> = Vec::new();
    if case.kind == Kind::Total {
        steps.push(identity_step(case.source, case.variant, &case.pred));
    }
    if let Some(chain) = apply_chain(
        &Partition::tlp(case.source, case.variant, case.pred.clone()),
        &case.chain,
    ) {
        steps.extend(chain);
    }
    for step in steps {
        let r = check_step(
            &step,
            case.source,
            &case.pred,
            &case.dbs,
            budget.prover_timeout,
        );
        bump(&mut report.rules, step.rule, r.classified.outcome);
        bump(
            &mut report.rules,
            step.rule,
            &format!("prover:{}", r.classified.prover),
        );
        if let Some(v) = &step.verification {
            bump(&mut report.rules, step.rule, &format!("verification:{v}"));
        }
        for kind in &r.classified.findings {
            // A TLP identity difference is reported once, above, as an identity violation.
            if step.rule == "tlp_identity" && *kind == FindingKind::UnsafeMarkedSafe {
                continue;
            }
            let mut subject = case.subject();
            subject.chain = case.chain.clone();
            if let Some(d) = &r.classified.witness {
                subject.db = d.db.clone();
            }
            report.findings.push(finding_from(
                *kind,
                case.seed,
                subject,
                &r,
                format!("step {} of chain {:?}", step.rule, case.chain),
            ));
        }
    }
}
