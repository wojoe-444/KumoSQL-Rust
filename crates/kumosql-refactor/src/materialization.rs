//! Choose what to materialize: view selection under a calibrated cost model.
//!
//! The classic view-selection problem (Harinarayan, Rajaraman and Ullman, SIGMOD 1996) with
//! BigQuery's pricing. A [`Template`] is work that runs `runs_per_day` times with one or more
//! [`Option`]s (the first needs nothing stored: it is how the work runs now); a [`Candidate`] is one
//! change a person could accept (store a view, un-store a table) with its refresh and storage cost.
//! [`select`] picks the candidates whose combination saves the most per day: every combination up to
//! `exact_limit` candidates, else greedy plus local search. For facility-shaped problems
//! [`upper_bound`] gives a Lagrangian bound on the best saving.
//!
//! Only candidates whose evidence is `proven` **and** admitted ([`Evidence::admitted`]) can be
//! selected; a bare `proven` label without a decision is refused. A change that needs a condition is
//! listed with what it would need, never counted as a saving. Costs are in one caller-chosen unit.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_prover::admission::{Admission, AdmissionCode, AdmissionReason};
use serde_json::{json, Map, Value};

/// Evidence labels, strongest first.
pub const EVIDENCE: &[&str] = &["proven", "conditional", "unknown", "changes_results"];

/// Why a change keeps every result, or what it would need to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub label: String,
    pub reason: String,
    pub conditions: Vec<String>,
    /// Whether the change may count as a saving. A label alone admits nothing: evidence built
    /// with [`Evidence::new`] is refused until whoever established it attaches a decision with
    /// [`Evidence::with_admission`] (the advisor does, for what it shows itself).
    pub admission: Admission,
}

impl Evidence {
    pub fn new(
        label: &str,
        reason: impl Into<String>,
        conditions: Vec<String>,
    ) -> Result<Self, String> {
        if !EVIDENCE.contains(&label) {
            return Err(format!("unknown evidence label '{label}'"));
        }
        let reason = reason.into();
        Ok(Evidence {
            label: label.into(),
            admission: Admission::refuse(AdmissionReason::new(
                AdmissionCode::Refused,
                format!("a {label} label without an admitted decision: {reason}"),
            )),
            reason,
            conditions,
        })
    }

    pub(crate) fn of(label: &str, reason: impl Into<String>) -> Self {
        Evidence::new(label, reason, Vec::new()).expect("a known label")
    }

    /// Attach the decision of whoever established the evidence (the caller owns it).
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = admission;
        self
    }

    /// The label says `proven`. A claim, not permission: see [`Evidence::admitted`].
    pub fn proven(&self) -> bool {
        self.label == "proven"
    }

    /// `proven` with a permitted admission: the only evidence [`select`] and [`upper_bound`] use.
    pub fn admitted(&self) -> bool {
        self.label == "proven" && self.admission.permitted
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({"label": self.label, "reason": self.reason,
                             "admission": self.admission});
        if !self.conditions.is_empty() {
            out["conditions"] = json!(self.conditions);
        }
        out
    }
}

/// One way to run a template.
#[derive(Debug, Clone, PartialEq)]
pub struct Option_ {
    pub cost: f64,
    pub requires: BTreeSet<String>,
    pub label: String,
}

pub use Option_ as RunOption;

/// Work that runs `runs_per_day` times a day.
pub trait Work {
    fn id(&self) -> &str;
    /// Daily cost under a set of stored models.
    fn daily(&self, stored: &BTreeSet<String>) -> f64;
    /// The options, when the template is option-shaped (needed for the bound).
    fn options(&self) -> Option<(&[RunOption], f64)> {
        None
    }
}

/// A template with explicit options.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub id: String,
    pub runs_per_day: f64,
    pub options: Vec<RunOption>,
}

impl Template {
    pub fn new(id: &str, runs_per_day: f64, options: Vec<RunOption>) -> Result<Self, String> {
        if options.first().is_none_or(|o| !o.requires.is_empty()) {
            return Err(format!("{id}: the first option must need no stored model"));
        }
        Ok(Template {
            id: id.into(),
            runs_per_day,
            options,
        })
    }

    pub fn option(&self, stored: &BTreeSet<String>) -> &RunOption {
        let mut best = &self.options[0];
        for option in &self.options[1..] {
            if option.cost < best.cost && option.requires.is_subset(stored) {
                best = option;
            }
        }
        best
    }
}

impl Work for Template {
    fn id(&self) -> &str {
        &self.id
    }

    fn daily(&self, stored: &BTreeSet<String>) -> f64 {
        self.runs_per_day * self.option(stored).cost
    }

    fn options(&self) -> Option<(&[RunOption], f64)> {
        Some((&self.options, self.runs_per_day))
    }
}

/// One change a person could accept.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub kind: String,
    /// The model whose storage the change flips.
    pub node: String,
    pub refresh_per_day: f64,
    /// Per refresh, in the problem's unit.
    pub refresh_cost: f64,
    pub storage_bytes: Option<f64>,
    pub evidence: Evidence,
    pub detail: Map<String, Value>,
    /// `true` stores the model; `false` turns a table back into a view.
    pub store: bool,
}

/// Templates, candidates and how storage is priced, all in one unit.
pub struct Problem<'a> {
    pub templates: Vec<Box<dyn Work + 'a>>,
    pub candidates: Vec<Candidate>,
    pub unit: String,
    /// Cost of one byte stored for a day; `None` leaves storage unpriced.
    pub storage_per_byte_day: Option<f64>,
    /// Models stored before any change.
    pub stored: BTreeSet<String>,
    by_id: BTreeMap<String, usize>,
    facility: bool,
}

impl<'a> Problem<'a> {
    pub fn new(
        templates: Vec<Box<dyn Work + 'a>>,
        candidates: Vec<Candidate>,
        unit: &str,
        storage_per_byte_day: Option<f64>,
        stored: BTreeSet<String>,
    ) -> Result<Self, String> {
        let by_id: BTreeMap<String, usize> = candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.clone(), i))
            .collect();
        if by_id.len() != candidates.len() {
            return Err("candidate ids must be unique".into());
        }
        let facility = stored.is_empty()
            && candidates.iter().all(|c| c.store)
            && templates.iter().all(|t| {
                t.options()
                    .is_some_and(|(options, _)| options.iter().all(|o| o.requires.len() <= 1))
            });
        Ok(Problem {
            templates,
            candidates,
            unit: unit.into(),
            storage_per_byte_day,
            stored,
            by_id,
            facility,
        })
    }

    pub fn candidate(&self, id: &str) -> &Candidate {
        &self.candidates[self.by_id[id]]
    }

    pub fn stored_after(&self, chosen: &[String]) -> BTreeSet<String> {
        let mut stored = self.stored.clone();
        for id in chosen {
            let c = self.candidate(id);
            if c.store {
                stored.insert(c.node.clone());
            } else {
                stored.remove(&c.node);
            }
        }
        stored
    }

    /// What keeping a candidate's model stored costs a day: refreshes plus storage.
    pub fn candidate_daily(&self, c: &Candidate) -> f64 {
        let storage = match (self.storage_per_byte_day, c.storage_bytes) {
            (Some(rate), Some(bytes)) => bytes * rate,
            _ => 0.0,
        };
        c.refresh_per_day * c.refresh_cost + storage
    }

    pub fn daily_cost(&self, chosen: &[String]) -> f64 {
        let stored = self.stored_after(chosen);
        let mut total: f64 = self.templates.iter().map(|t| t.daily(&stored)).sum();
        for id in chosen {
            let c = self.candidate(id);
            let daily = self.candidate_daily(c);
            total += if c.store { daily } else { -daily };
        }
        total
    }

    pub fn saving(&self, chosen: &[String]) -> f64 {
        self.daily_cost(&[]) - self.daily_cost(chosen)
    }

    pub fn storage(&self, chosen: &[String]) -> f64 {
        chosen
            .iter()
            .map(|id| {
                let c = self.candidate(id);
                let bytes = c.storage_bytes.unwrap_or(0.0);
                if c.store {
                    bytes
                } else {
                    -bytes
                }
            })
            .sum()
    }

    /// Every option needs at most one stored model, nothing is stored yet and every change stores.
    pub fn facility_shaped(&self) -> bool {
        self.facility
    }
}

/// The chosen set and how it was found.
#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    pub chosen: Vec<String>,
    pub saving: f64,
    pub baseline: f64,
    pub method: String,
    pub evaluated: usize,
    pub upper_bound: Option<f64>,
    pub storage_bytes: f64,
}

impl Selection {
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "chosen": self.chosen, "saving_per_day": self.saving, "baseline_per_day": self.baseline,
            "method": self.method, "combinations_evaluated": self.evaluated,
            "added_storage_bytes": self.storage_bytes,
        });
        if let Some(bound) = self.upper_bound {
            out["upper_bound_per_day"] = json!(bound);
            out["share_of_bound"] = json!(if bound > 0.0 {
                self.saving / bound
            } else {
                1.0
            });
        }
        out
    }
}

fn combinations(pool: &[String], size: usize, out: &mut Vec<Vec<String>>) {
    fn rec(
        pool: &[String],
        size: usize,
        start: usize,
        current: &mut Vec<String>,
        out: &mut Vec<Vec<String>>,
    ) {
        if current.len() == size {
            out.push(current.clone());
            return;
        }
        for i in start..pool.len() {
            current.push(pool[i].clone());
            rec(pool, size, i + 1, current, out);
            current.pop();
        }
    }
    rec(pool, size, 0, &mut Vec::new(), out);
}

/// The proven candidates whose combination saves the most per day. `budget_bytes` caps the extra
/// storage; `allowed` restricts the pool.
pub fn select(
    problem: &Problem<'_>,
    budget_bytes: Option<f64>,
    exact_limit: usize,
    allowed: Option<&BTreeSet<String>>,
) -> Selection {
    let mut pool: Vec<String> = problem
        .candidates
        .iter()
        .filter(|c| c.evidence.admitted())
        .map(|c| c.id.clone())
        .filter(|id| allowed.is_none_or(|a| a.contains(id)))
        .collect();
    let baseline = problem.daily_cost(&[]);
    let mut evaluated = 0;
    let fits = |chosen: &[String]| budget_bytes.is_none_or(|b| problem.storage(chosen) <= b);
    if problem.facility_shaped() {
        // a change that saves nothing alone saves nothing in any company (submodularity)
        pool.retain(|id| problem.saving(std::slice::from_ref(id)) > 0.0);
        evaluated += problem.candidates.len();
    }
    let (chosen, method) = if pool.len() <= exact_limit {
        let mut best: (f64, Vec<String>) = (0.0, Vec::new());
        for size in 1..=pool.len() {
            let mut combos = Vec::new();
            combinations(&pool, size, &mut combos);
            for combo in combos {
                evaluated += 1;
                if !fits(&combo) {
                    continue;
                }
                let value = problem.saving(&combo);
                if value > best.0 + 1e-12 {
                    best = (value, combo);
                }
            }
        }
        (best.1, "exact".to_string())
    } else {
        let (chosen, count) = greedy(problem, &pool, &fits, budget_bytes.is_some());
        evaluated += count;
        let (chosen, count) = local_search(problem, &pool, chosen, &fits);
        evaluated += count;
        (chosen, "greedy with local search".to_string())
    };
    let bound = (problem.facility_shaped() && budget_bytes.is_none())
        .then(|| upper_bound(problem, Some(&pool), 400).unwrap_or(0.0));
    let mut sorted = chosen.clone();
    sorted.sort();
    Selection {
        saving: problem.saving(&chosen),
        storage_bytes: problem.storage(&chosen),
        chosen: sorted,
        baseline,
        method,
        evaluated,
        upper_bound: bound,
    }
}

fn greedy(
    problem: &Problem<'_>,
    pool: &[String],
    fits: &dyn Fn(&[String]) -> bool,
    per_byte: bool,
) -> (Vec<String>, usize) {
    let mut chosen: Vec<String> = Vec::new();
    let mut current = 0.0;
    let mut evaluated = 0;
    let mut remaining: Vec<String> = pool.to_vec();
    loop {
        let mut best: Option<(f64, String, f64)> = None;
        for id in &remaining {
            let mut trial = chosen.clone();
            trial.push(id.clone());
            evaluated += 1;
            if !fits(&trial) {
                continue;
            }
            let gain = problem.saving(&trial) - current;
            if gain <= 1e-12 {
                continue;
            }
            let score = if per_byte {
                gain / problem.candidate(id).storage_bytes.unwrap_or(1.0).max(1.0)
            } else {
                gain
            };
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, id.clone(), gain));
            }
        }
        let Some((_, id, gain)) = best else {
            break;
        };
        remaining.retain(|r| *r != id);
        chosen.push(id);
        current += gain;
    }
    (chosen, evaluated)
}

fn local_search(
    problem: &Problem<'_>,
    pool: &[String],
    mut chosen: Vec<String>,
    fits: &dyn Fn(&[String]) -> bool,
) -> (Vec<String>, usize) {
    let mut evaluated = 0;
    let mut current = problem.saving(&chosen);
    let mut improved = true;
    while improved {
        improved = false;
        let outside: Vec<String> = pool
            .iter()
            .filter(|c| !chosen.contains(c))
            .cloned()
            .collect();
        let mut moves: Vec<Vec<String>> = Vec::new();
        for id in &outside {
            let mut m = chosen.clone();
            m.push(id.clone());
            moves.push(m);
        }
        for id in &chosen {
            moves.push(chosen.iter().filter(|x| *x != id).cloned().collect());
        }
        for out in &chosen {
            for id in &outside {
                let mut m: Vec<String> = chosen.iter().filter(|x| *x != out).cloned().collect();
                m.push(id.clone());
                moves.push(m);
            }
        }
        for candidate in moves {
            evaluated += 1;
            if !fits(&candidate) {
                continue;
            }
            let value = problem.saving(&candidate);
            if value > current + 1e-9 {
                chosen = candidate;
                current = value;
                improved = true;
                break;
            }
        }
    }
    (chosen, evaluated)
}

/// A Lagrangian upper bound on the best saving for facility-shaped problems (every value tried by
/// the subgradient steps is a valid bound).
pub fn upper_bound(
    problem: &Problem<'_>,
    pool: Option<&[String]>,
    rounds: usize,
) -> Result<f64, String> {
    if !problem.facility_shaped() {
        return Err("the bound needs a facility-shaped problem".into());
    }
    let ids: Vec<String> = match pool {
        Some(p) => p.to_vec(),
        None => problem
            .candidates
            .iter()
            .filter(|c| c.evidence.admitted())
            .map(|c| c.id.clone())
            .collect(),
    };
    let costs: BTreeMap<&String, f64> = ids
        .iter()
        .map(|id| (id, problem.candidate_daily(problem.candidate(id))))
        .collect();
    let mut gains: Vec<BTreeMap<&String, f64>> = Vec::new();
    for t in &problem.templates {
        let Some((options, runs)) = t.options() else {
            continue;
        };
        let base = options[0].cost;
        let mut row = BTreeMap::new();
        for id in &ids {
            let node = &problem.candidate(id).node;
            let best = options
                .iter()
                .filter(|o| o.requires.iter().all(|r| r == node))
                .map(|o| o.cost)
                .fold(base, f64::min);
            let gain = runs * (base - best);
            if gain > 0.0 {
                row.insert(id, gain);
            }
        }
        if !row.is_empty() {
            gains.push(row);
        }
    }
    if gains.is_empty() || ids.is_empty() {
        return Ok(0.0);
    }
    let value = |lam: &[f64]| -> (f64, Vec<usize>) {
        let mut total: f64 = lam.iter().sum();
        let mut used = vec![0usize; gains.len()];
        for id in &ids {
            let mut inner = 0.0;
            let mut touched = Vec::new();
            for (i, row) in gains.iter().enumerate() {
                let g = row.get(id).copied().unwrap_or(0.0) - lam[i];
                if g > 0.0 {
                    inner += g;
                    touched.push(i);
                }
            }
            if inner - costs[id] > 0.0 {
                total += inner - costs[id];
                for i in touched {
                    used[i] += 1;
                }
            }
        }
        (total, used)
    };
    let mut lam = vec![0.0; gains.len()];
    let (mut best, mut used) = value(&lam);
    let scale = gains
        .iter()
        .flat_map(|r| r.values().copied())
        .fold(0.0, f64::max);
    for k in 0..rounds {
        let step = scale / ((k + 1) as f64).sqrt();
        lam = (0..gains.len())
            .map(|i| (lam[i] - step * (1.0 - used[i] as f64)).max(0.0))
            .collect();
        let (current, next) = value(&lam);
        used = next;
        best = best.min(current);
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(cost: f64, requires: &[&str]) -> RunOption {
        RunOption {
            cost,
            requires: requires.iter().map(|s| s.to_string()).collect(),
            label: String::new(),
        }
    }

    fn candidate(id: &str, node: &str, refresh: f64, label: &str) -> Candidate {
        Candidate {
            id: id.into(),
            title: id.into(),
            kind: "store_view".into(),
            node: node.into(),
            refresh_per_day: 1.0,
            refresh_cost: refresh,
            storage_bytes: None,
            evidence: Evidence::of(label, "test").with_admission(Admission::permit(
                AdmissionReason::new(AdmissionCode::Proven, "test"),
            )),
            detail: Map::new(),
            store: true,
        }
    }

    #[test]
    fn selects_only_proven_candidates_and_bounds_the_saving() {
        let templates: Vec<Box<dyn Work>> = vec![
            Box::new(
                Template::new("dash", 10.0, vec![option(100.0, &[]), option(10.0, &["v"])])
                    .unwrap(),
            ),
            Box::new(
                Template::new("other", 5.0, vec![option(50.0, &[]), option(5.0, &["w"])]).unwrap(),
            ),
        ];
        let problem = Problem::new(
            templates,
            vec![
                candidate("store:v", "v", 50.0, "proven"),
                candidate("store:w", "w", 1.0, "conditional"),
            ],
            "bytes_billed",
            None,
            BTreeSet::new(),
        )
        .unwrap();
        assert!(problem.facility_shaped());
        let selection = select(&problem, None, 12, None);
        assert_eq!(selection.chosen, vec!["store:v".to_string()]);
        assert!((selection.saving - 850.0).abs() < 1e-9);
        let bound = selection.upper_bound.unwrap();
        assert!(bound + 1e-6 >= selection.saving);
        assert!(Template::new("bad", 1.0, vec![option(1.0, &["x"])]).is_err());
    }

    #[test]
    fn a_bare_proven_label_is_never_selected() {
        let problem = |evidence: Evidence| {
            let templates: Vec<Box<dyn Work>> = vec![Box::new(
                Template::new("dash", 10.0, vec![option(100.0, &[]), option(10.0, &["v"])])
                    .unwrap(),
            )];
            let mut c = candidate("store:v", "v", 50.0, "proven");
            c.evidence = evidence;
            Problem::new(templates, vec![c], "bytes_billed", None, BTreeSet::new()).unwrap()
        };
        // a label someone typed is a claim without a decision: refused, reported with its reason
        let bare = Evidence::new("proven", "the caller says so", Vec::new()).unwrap();
        assert!(bare.proven() && !bare.admitted());
        assert_eq!(bare.to_json()["admission"]["permitted"], json!(false));
        assert!(select(&problem(bare), None, 12, None).chosen.is_empty());
        // the same label with a permitted decision is selected
        let decided = Evidence::new("proven", "shown", Vec::new())
            .unwrap()
            .with_admission(Admission::permit(AdmissionReason::new(
                AdmissionCode::Proven,
                "shown",
            )));
        assert_eq!(
            select(&problem(decided), None, 12, None).chosen,
            vec!["store:v".to_string()]
        );
        // a permitted decision never upgrades another label
        let conditional = Evidence::new("conditional", "needs a refresh", Vec::new())
            .unwrap()
            .with_admission(Admission::permit(AdmissionReason::new(
                AdmissionCode::Proven,
                "mislabelled",
            )));
        assert!(select(&problem(conditional), None, 12, None)
            .chosen
            .is_empty());
    }
}
