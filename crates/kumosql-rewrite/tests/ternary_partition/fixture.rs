//! Retained, minimized synthetic regressions (`regressions.json`, compiled in) and their replay.
//!
//! A record stands alone: SQL text, typed witness tables and both result bags, so it replays without the
//! generator. When it names `origin.case_seed`, the test suite also regenerates the case from that seed,
//! finds the failure again, shrinks it and checks that the same record comes out.
//!
//! The witness shape `{ "tables": ..., "left_bag": ..., "right_bag": ... }` follows the #93/#98 fixtures.

use serde_json::{json, Map, Value as Json};

use super::classify::{classify, execute, prove, replay, FindingKind, ProverVerdict};
use super::data::Db;
use super::oracle::{run, Run};
use super::rules::{rule, Claim, KUMOSQL_PIPELINE};
use super::run::{run_case, shrink_finding, Budget, Case, Finding, Report};

pub const FORMAT: &str = "kumosql.ternary_partition.regressions.v1";
const SOURCE: &str = include_str!("regressions.json");

#[derive(Debug, Clone, PartialEq)]
pub struct Regression {
    pub id: String,
    pub kind: FindingKind,
    /// `planted` (a deliberate fault the harness must keep catching) or `open` (a real defect, unfixed).
    pub status: String,
    pub rule: String,
    pub origin_seed: Option<u64>,
    pub origin_budget: Option<String>,
    pub left_sql: String,
    pub right_sql: String,
    pub tables: Json,
    pub left_bag: Json,
    pub right_bag: Json,
    /// The classifier's prover label (`proven_under_violated_assumption`, `false_proof`, ...).
    pub prover: String,
    pub assumptions: Vec<String>,
    /// NaN can be compared or ordered on the witness (recorded, since the predicate AST is not stored).
    pub nan_reachable: bool,
    pub note: String,
}

fn strict<'a>(
    obj: &'a Map<String, Json>,
    allowed: &[&str],
    what: &str,
) -> Result<&'a Map<String, Json>, String> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{what}: unknown key {key}"));
        }
    }
    for key in allowed {
        if !obj.contains_key(*key) {
            return Err(format!("{what}: missing key {key}"));
        }
    }
    Ok(obj)
}

fn text(obj: &Map<String, Json>, key: &str) -> Result<String, String> {
    obj[key]
        .as_str()
        .map(String::from)
        .ok_or(format!("{key} must be a string"))
}

pub fn load_regressions() -> Result<Vec<Regression>, String> {
    let root: Json = serde_json::from_str(SOURCE).map_err(|e| e.to_string())?;
    let root = strict(
        root.as_object().ok_or("root must be an object")?,
        &["format", "regressions"],
        "root",
    )?;
    if root["format"] != FORMAT {
        return Err(format!("format must be {FORMAT}"));
    }
    let mut out: Vec<Regression> = Vec::new();
    for (k, r) in root["regressions"]
        .as_array()
        .ok_or("regressions must be an array")?
        .iter()
        .enumerate()
    {
        let what = format!("regression {k}");
        let r = strict(
            r.as_object().ok_or(format!("{what} must be an object"))?,
            &[
                "id",
                "kind",
                "status",
                "rule",
                "origin",
                "left_sql",
                "right_sql",
                "witness",
                "prover",
                "note",
            ],
            &what,
        )?;
        let origin = strict(
            r["origin"].as_object().ok_or("origin must be an object")?,
            &["case_seed", "budget"],
            "origin",
        )?;
        let witness = strict(
            r["witness"]
                .as_object()
                .ok_or("witness must be an object")?,
            &["tables", "left_bag", "right_bag"],
            "witness",
        )?;
        let prover = strict(
            r["prover"].as_object().ok_or("prover must be an object")?,
            &["label", "assumptions", "nan_reachable"],
            "prover",
        )?;
        let kind = FindingKind::parse(&text(r, "kind")?).ok_or(format!("{what}: unknown kind"))?;
        let status = text(r, "status")?;
        if status != "planted" && status != "open" {
            return Err(format!("{what}: status must be planted or open"));
        }
        let regression = Regression {
            id: text(r, "id")?,
            kind,
            status,
            rule: text(r, "rule")?,
            origin_seed: origin["case_seed"]
                .as_str()
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|e| e.to_string())?,
            origin_budget: origin["budget"].as_str().map(String::from),
            left_sql: text(r, "left_sql")?,
            right_sql: text(r, "right_sql")?,
            tables: witness["tables"].clone(),
            left_bag: witness["left_bag"].clone(),
            right_bag: witness["right_bag"].clone(),
            prover: text(prover, "label")?,
            assumptions: prover["assumptions"]
                .as_array()
                .ok_or("assumptions must be an array")?
                .iter()
                .map(|a| {
                    a.as_str()
                        .map(String::from)
                        .ok_or("assumption must be a string")
                })
                .collect::<Result<_, _>>()?,
            nan_reachable: prover["nan_reachable"]
                .as_bool()
                .ok_or("nan_reachable must be a boolean")?,
            note: text(r, "note")?,
        };
        Db::from_json(&regression.tables).map_err(|e| format!("{}: {e}", regression.id))?;
        if out.iter().any(|o| o.id == regression.id) {
            return Err(format!("duplicate id {}", regression.id));
        }
        out.push(regression);
    }
    Ok(out)
}

impl Regression {
    pub fn from_finding(f: &Finding, id: &str, status: &str, budget: &str) -> Regression {
        let (db, l, r) = f.witness.clone().expect("a retained finding has a witness");
        Regression {
            id: id.into(),
            kind: f.kind,
            status: status.into(),
            rule: f.rule.into(),
            origin_seed: Some(f.case_seed),
            origin_budget: Some(budget.into()),
            left_sql: f.left_sql.clone(),
            right_sql: f.right_sql.clone(),
            nan_reachable: super::classify::nan_possible(f.subject.source, &f.subject.pred, &db),
            tables: db.to_json(),
            left_bag: l,
            right_bag: r,
            prover: f.prover.clone(),
            assumptions: f.assumptions.clone(),
            note: f.note.clone(),
        }
    }

    pub fn to_json(&self) -> Json {
        json!({
            "id": self.id,
            "kind": self.kind.name(),
            "status": self.status,
            "rule": self.rule,
            "origin": {"case_seed": self.origin_seed.map(|s| s.to_string()), "budget": self.origin_budget},
            "left_sql": self.left_sql,
            "right_sql": self.right_sql,
            "witness": {"tables": self.tables, "left_bag": self.left_bag, "right_bag": self.right_bag},
            "prover": {"label": self.prover, "assumptions": self.assumptions, "nan_reachable": self.nan_reachable},
            "note": self.note,
        })
    }

    /// Re-run both queries on the witness through `kumosql_eval` and the pair through the prover, and check
    /// the recorded bags, the prover label and the finding class.
    pub fn replay(&self) -> Result<(), String> {
        let db = Db::from_json(&self.tables)?;
        let bag = |sql: &str| match run(sql, &db) {
            Run::Rows(b, _) => Ok(b.to_json()),
            other => Err(format!("{sql}: {other:?}")),
        };
        if bag(&self.left_sql)? != self.left_bag {
            return Err(format!("left bag changed: {}", bag(&self.left_sql)?));
        }
        if bag(&self.right_sql)? != self.right_bag {
            return Err(format!("right bag changed: {}", bag(&self.right_sql)?));
        }
        let verdict = prove(
            &self.left_sql,
            &self.right_sql,
            std::time::Duration::from_secs(5),
        );
        if let ProverVerdict::Proven { assumptions, .. } = &verdict {
            if *assumptions != self.assumptions {
                return Err(format!("proof assumptions changed: {assumptions:?}"));
            }
        }
        let replayed = match &verdict {
            ProverVerdict::Refuted { witness, .. } => {
                Some(replay(&self.left_sql, &self.right_sql, witness))
            }
            _ => None,
        };
        let exec = execute(&self.left_sql, &self.right_sql, std::slice::from_ref(&db));
        let claim = match self.rule.as_str() {
            "tlp_identity" | "guarded_tlp" | KUMOSQL_PIPELINE => Claim::Safe,
            name => rule(name).claim,
        };
        let nan = self.nan_reachable;
        let classified = classify(
            claim,
            self.rule == KUMOSQL_PIPELINE,
            &verdict,
            replayed.as_ref(),
            &exec,
            &|d: &Db| nan || d.has_nan(),
        );
        if classified.prover != self.prover {
            return Err(format!(
                "prover label {} (recorded {}): {verdict:?}",
                classified.prover, self.prover
            ));
        }
        let expected = if self.rule == "tlp_identity" && self.kind == FindingKind::IdentityViolation
        {
            FindingKind::UnsafeMarkedSafe
        } else {
            self.kind
        };
        if !classified.findings.contains(&expected) {
            return Err(format!(
                "class {:?} not reproduced: {:?}",
                self.kind, classified.findings
            ));
        }
        Ok(())
    }

    /// Generate the case from `origin.case_seed`, find the failure again and shrink it.
    pub fn regenerate_from_seed(&self) -> Result<Regression, String> {
        let seed = self.origin_seed.ok_or("no seed")?;
        let budget = match self.origin_budget.as_deref() {
            Some("smoke") => Budget::smoke(),
            Some("extended") => Budget::extended_defaults(),
            other => return Err(format!("unknown budget {other:?}")),
        };
        let case = Case::generate(seed, &budget);
        let mut report = Report::default();
        run_case(&case, &budget, &mut report);
        let found = report
            .findings
            .iter()
            .find(|f| f.kind == self.kind && f.rule == self.rule)
            .ok_or(format!(
                "seed {seed} no longer shows {} at {}",
                self.kind.name(),
                self.rule
            ))?;
        let shrunk = shrink_finding(found, &budget);
        let mut out = Regression::from_finding(
            &shrunk,
            &self.id,
            &self.status,
            self.origin_budget.as_deref().unwrap(),
        );
        out.note = self.note.clone();
        if std::env::var("KUMOSQL_TLP_PRINT_FIXTURE").is_ok() {
            println!("{}", serde_json::to_string_pretty(&out.to_json()).unwrap());
        }
        Ok(out)
    }

    /// The finding is this known regression (same class and rule, same minimized SQL when shrunk).
    pub fn matches(&self, f: &Finding) -> bool {
        f.kind == self.kind
            && f.rule == self.rule
            && f.left_sql == self.left_sql
            && f.right_sql == self.right_sql
    }
}
