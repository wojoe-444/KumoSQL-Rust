//! Which assertions a reduction keeps, and what keeps each one.
//!
//! An assertion is a data-quality guard. Deleting one because it "reads nothing the kept outputs
//! need" silently removes the guard of an input a kept action still uses, and can remove the
//! check behind a fact a proof leaned on. The reduction therefore decides, for every standalone
//! assertion and every table with `assertions` in its config:
//!
//! * **keep** it when it checks a table that a kept action reads, directly or through the
//!   intermediates the reduction may fold (a declared source, a model, or a kept output itself);
//!   the tables the assertion reads then stay as well;
//! * **keep** it, in `strict` mode, always;
//! * **drop** it only when it checks nothing a kept action reads, and say why.
//!
//! The dependency that kept each assertion is recorded ([`Dependency`]). Facts are tracked the
//! same way: [`declared_facts`] lists the keys and NOT NULL columns the reduction may prove with,
//! each with the assertion (mined by [`kumosql_analysis::assertion_facts`]) or the declaration
//! that supplies it. A fact whose every supplying assertion is dropped is removed before the
//! search ([`strip_unbacked`]), so no move can rest on it; a retained assertion that supplies a
//! fact is never rewritten, because a proof under its own fact would weaken the check.
//!
//! Nothing here reads a file or runs a query.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::assertion_facts::mine_pipeline;
use kumosql_facts::Fact;
use serde_json::{json, Map, Value};

/// How the caller asked assertions to be treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AssertionMode {
    /// Keep what guards a kept input, drop the rest with a reason.
    #[default]
    Guarding,
    /// Never drop any assertion (`--keep-assertions strict`).
    Strict,
}

impl AssertionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AssertionMode::Guarding => "guarding",
            AssertionMode::Strict => "strict",
        }
    }
}

/// What keeps one assertion.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Dependency {
    /// It checks `table`, which the kept actions `read_by` read.
    ChecksInput { table: String, read_by: Vec<String> },
    /// It checks `table`, which is itself a kept output or an action that stays.
    ChecksKept { table: String },
    /// The caller named it in `--keep`, or an action that stays lists it in `dependencies`.
    Named { read_by: Vec<String> },
    /// The table has `assertions` in its config and kept actions `read_by` read it.
    ConfigAssertions { table: String, read_by: Vec<String> },
    /// It supplies a declared fact (`fact`) about `table`.
    SuppliesFact { table: String, fact: String },
    /// `--keep-assertions strict`: no assertion goes.
    Strict,
}

impl Dependency {
    pub(super) fn to_json(&self) -> Value {
        match self {
            Dependency::ChecksInput { table, read_by } => {
                json!({"kind": "checks_kept_input", "table": table, "read_by": read_by})
            }
            Dependency::ChecksKept { table } => {
                json!({"kind": "checks_kept_action", "table": table})
            }
            Dependency::ConfigAssertions { table, read_by } => {
                json!({"kind": "config_assertions_on_kept_table", "table": table, "read_by": read_by})
            }
            Dependency::Named { read_by } => json!({"kind": "named", "read_by": read_by}),
            Dependency::SuppliesFact { table, fact } => {
                json!({"kind": "supplies_fact", "table": table, "fact": fact})
            }
            Dependency::Strict => json!({"kind": "strict_mode"}),
        }
    }
}

/// The models whose assertions state a fact and run in `pipeline` (enabled, not computed).
pub(super) fn enabled_suppliers(pipeline: &kumosql_pipeline::Pipeline) -> BTreeSet<String> {
    mine_pipeline(pipeline)
        .mined
        .iter()
        .filter(|m| m.status.is_enabled())
        .map(|m| m.origin.model.clone())
        .collect()
}

/// The tables the kept actions read (lower-case), each with the kept actions that read it.
///
/// `needed` is the closure of the kept outputs, so a table read only by an intermediate that
/// later folds away is still in the set: the guard of an input does not lapse when the
/// intermediate between the input and the output is folded.
pub(super) fn read_set(
    needed: &BTreeSet<String>,
    is_assertion: &dyn Fn(&str) -> bool,
    reads: &dyn Fn(&str) -> BTreeSet<String>,
) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in needed.iter().filter(|k| !is_assertion(k)) {
        out.entry(key.to_lowercase()).or_default();
        for table in reads(key) {
            let readers = out.entry(table.to_lowercase()).or_default();
            if !readers.contains(key) {
                readers.push(key.clone());
            }
        }
    }
    out
}

/// What an assertion's reads say about the kept actions: the dependencies that keep it, empty
/// when it checks nothing a kept action reads.
pub(super) fn guards(
    checks: &BTreeSet<String>,
    read_set: &BTreeMap<String, Vec<String>>,
) -> Vec<Dependency> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for table in checks {
        let lower = table.to_lowercase();
        if !seen.insert(lower.clone()) {
            continue;
        }
        if let Some(readers) = read_set.get(&lower) {
            out.push(if readers.is_empty() {
                Dependency::ChecksKept { table: lower }
            } else {
                Dependency::ChecksInput {
                    table: lower,
                    read_by: readers.clone(),
                }
            });
        }
    }
    out.sort();
    out
}

/// The reason an assertion goes, naming the tables it checks.
pub(super) fn drop_reason(checks: &BTreeSet<String>) -> (String, &'static str) {
    if checks.is_empty() {
        (
            "reads no table: it guards nothing a kept output uses".to_string(),
            "checks_nothing",
        )
    } else {
        (
            "checks only tables no kept output reads, directly or through actions it folds"
                .to_string(),
            "checks_unneeded_tables",
        )
    }
}

// ---------------------------------------------------------------------------------- facts

/// A key or NOT NULL column the reduction may prove with, and who supplies it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeclaredFact {
    /// The declared source (lower-case key).
    pub table: String,
    /// `key (a, b)` or `not null a`.
    pub fact: String,
    /// The running assertions whose mined facts state it (model keys).
    pub assertions: Vec<String>,
    /// Assertions that state it but are disabled, so check nothing (model keys).
    pub disabled: Vec<String>,
    /// Running assertions among `assertions` whose check is weaker than the declared key: they
    /// compare key values with SQL `=`, so rows with a `NULL` key may repeat. Such an assertion
    /// keeps its retention role, but passing it does not establish the key, so it is never the
    /// assertion a proof assumes.
    pub weaker: Vec<String>,
}

impl DeclaredFact {
    /// A fact nothing but its declaration supplies.
    pub(super) fn declaration_only(&self) -> bool {
        self.assertions.is_empty() && self.disabled.is_empty()
    }

    /// `table: fact`, the name notes and the stripped list use.
    pub(super) fn key(&self) -> String {
        format!("{}: {}", self.table, self.fact)
    }

    /// The key columns of a `key (..)` fact, or the column of a `not null ..` fact.
    pub(super) fn columns(&self) -> (bool, Vec<String>) {
        match self.fact.strip_prefix("not null ") {
            Some(column) => (false, vec![column.to_string()]),
            None => (
                true,
                self.fact
                    .trim_start_matches("key (")
                    .trim_end_matches(')')
                    .split(',')
                    .map(|c| c.trim().to_string())
                    .filter(|c| !c.is_empty())
                    .collect(),
            ),
        }
    }
}

/// Why a declared fact was left out of the search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Withheld {
    /// Every assertion that states it is dropped or switched off.
    NoRunningAssertion,
    /// A contract records a failed check of it.
    FailedObservation,
    /// Only a declaration states it, and declarations are not admitted.
    DeclarationOnly,
    /// Its assertions are not enabled in the state that is proved.
    AssertionNotInHead,
    /// Its running assertions compare the key with SQL `=` and let `NULL` keys repeat.
    WeakerCheck,
}

impl Withheld {
    pub(super) fn code(self) -> &'static str {
        match self {
            Withheld::NoRunningAssertion => "no_running_assertion",
            Withheld::FailedObservation => "failed_observation",
            Withheld::DeclarationOnly => "declaration_only",
            Withheld::AssertionNotInHead => "assertion_not_in_head",
            Withheld::WeakerCheck => "weaker_check",
        }
    }

    pub(super) fn note(self, fact: &str) -> String {
        match self {
            Withheld::NoRunningAssertion => format!(
                "declared fact {fact} was not used: no running assertion that states it stays"
            ),
            Withheld::FailedObservation => format!(
                "declared fact {fact} was not used: a contract records a failed check of it"
            ),
            Withheld::DeclarationOnly => format!(
                "declared fact {fact} was not used: only a declaration states it, and assertion-backed facts are the only ones assumed (admit `data` to authorize declarations)"
            ),
            Withheld::AssertionNotInHead => format!(
                "declared fact {fact} was not used: no assertion that states it is enabled in the proved state"
            ),
            Withheld::WeakerCheck => format!(
                "declared fact {fact} was not used: its assertions let rows with a NULL key repeat, so passing them does not establish the key"
            ),
        }
    }
}

/// The assertions among `by` that run (`enabled`) or are switched off.
fn suppliers(by: Option<&BTreeMap<String, bool>>, enabled: bool) -> Vec<String> {
    by.into_iter()
        .flatten()
        .filter(|(_, on)| **on == enabled)
        .map(|(model, _)| model.clone())
        .collect()
}

fn columns_of(spec: &Value, member: &str) -> Vec<String> {
    spec.get(member)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

/// Every declared key and NOT NULL column of `sources` (its `key`, `not_null` and `facts`), with
/// the assertions that state it.
///
/// An assertion supplies a declared key when it was mined to a unique fact on exactly the key's
/// columns of the same table, and a NOT NULL column when mined to a NOT NULL fact on it.
/// Only unscoped facts count (a scoped check says nothing about the rows outside its scope).
pub(super) fn declared_facts(
    pipeline: &kumosql_pipeline::Pipeline,
    sources: &Map<String, Value>,
) -> Vec<DeclaredFact> {
    let mined = mine_pipeline(pipeline);
    let mut unique: BTreeMap<(String, Vec<String>), BTreeMap<String, bool>> = BTreeMap::new();
    // models whose unique check lets NULL keys repeat; a null-safe check of the same key by the
    // same model wins
    let mut sql_matching: BTreeMap<(String, Vec<String>), BTreeSet<String>> = BTreeMap::new();
    let mut null_safe: BTreeMap<(String, Vec<String>), BTreeSet<String>> = BTreeMap::new();
    let mut not_null: BTreeMap<(String, String), BTreeMap<String, bool>> = BTreeMap::new();
    for m in &mined.mined {
        match &m.fact {
            Fact::Unique(f) if f.scope.filter == kumosql_facts::Predicate::True => {
                let mut cols: Vec<String> = f
                    .columns
                    .iter()
                    .map(|c| c.as_str().to_lowercase())
                    .collect();
                cols.sort();
                let key = (f.scope.relation.as_str().to_lowercase(), cols);
                if f.matching == kumosql_facts::Matching::NullSafe {
                    null_safe
                        .entry(key.clone())
                        .or_default()
                        .insert(m.origin.model.clone());
                } else {
                    sql_matching
                        .entry(key.clone())
                        .or_default()
                        .insert(m.origin.model.clone());
                }
                unique
                    .entry(key)
                    .or_default()
                    .insert(m.origin.model.clone(), m.status.is_enabled());
            }
            Fact::NotNull(f) if f.scope.filter == kumosql_facts::Predicate::True => {
                not_null
                    .entry((
                        f.scope.relation.as_str().to_lowercase(),
                        f.column.as_str().to_lowercase(),
                    ))
                    .or_default()
                    .insert(m.origin.model.clone(), m.status.is_enabled());
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (table, spec) in sources {
        let lower = table.to_lowercase();
        let (stated_unique, stated_not_null) = crate::table_minimizer::stated_facts(spec);
        let mut keys = vec![columns_of(spec, "key")];
        keys.extend(stated_unique);
        for key in keys.into_iter().filter(|k| !k.is_empty()) {
            let mut sorted = key.clone();
            sorted.sort();
            let index = (lower.clone(), sorted);
            let by = unique.get(&index);
            let assertions = suppliers(by, true);
            let weaker = assertions
                .iter()
                .filter(|a| {
                    sql_matching.get(&index).is_some_and(|s| s.contains(*a))
                        && !null_safe.get(&index).is_some_and(|s| s.contains(*a))
                })
                .cloned()
                .collect();
            out.push(DeclaredFact {
                table: lower.clone(),
                fact: format!("key ({})", key.join(", ")),
                assertions,
                disabled: suppliers(by, false),
                weaker,
            });
        }
        for column in columns_of(spec, "not_null")
            .into_iter()
            .chain(stated_not_null)
        {
            let by = not_null.get(&(lower.clone(), column.clone()));
            out.push(DeclaredFact {
                table: lower.clone(),
                fact: format!("not null {column}"),
                assertions: suppliers(by, true),
                disabled: suppliers(by, false),
                weaker: Vec::new(),
            });
        }
    }
    out.sort_by(|a, b| (&a.table, &a.fact).cmp(&(&b.table, &b.fact)));
    out
}

/// Remove from `sources` every declared fact that an assertion states, when no running assertion
/// that states it stays: every one is dropped or switched off (a disabled assertion checks
/// nothing). A search over the stripped sources cannot prove with the fact, so a move that needs
/// it is rejected: the reduction re-proves without it, or abandons the move.
///
/// Returns the facts removed, as `table: fact`.
pub(super) fn strip_unbacked(
    sources: &mut Map<String, Value>,
    facts: &[DeclaredFact],
    retained: &BTreeSet<String>,
) -> Vec<String> {
    strip_where(sources, facts, |fact| {
        !fact.declaration_only() && !fact.assertions.iter().any(|a| retained.contains(a))
    })
}

/// Remove from `sources` every fact of `facts` that `drop` selects. Returns the facts removed,
/// as `table: fact`.
pub(super) fn strip_where(
    sources: &mut Map<String, Value>,
    facts: &[DeclaredFact],
    drop: impl Fn(&DeclaredFact) -> bool,
) -> Vec<String> {
    let mut removed = Vec::new();
    for fact in facts {
        if !drop(fact) {
            continue;
        }
        let Some(spec) = sources
            .iter_mut()
            .find(|(k, v)| k.to_lowercase() == fact.table && v.is_object())
            .map(|(_, v)| v)
        else {
            continue;
        };
        let (is_key, columns) = fact.columns();
        let (mut unique, mut not_null) = crate::table_minimizer::stated_facts(spec);
        if is_key {
            if columns_of(spec, "key") == columns {
                spec.as_object_mut().map(|spec| spec.remove("key"));
            }
            unique.retain(|k| *k != columns);
        } else {
            if let Some(list) = spec.get_mut("not_null").and_then(Value::as_array_mut) {
                list.retain(|c| c.as_str().map(str::to_lowercase).as_ref() != columns.first());
            }
            not_null.retain(|c| Some(c) != columns.first());
        }
        crate::table_minimizer::write_facts(spec, unique, not_null);
        removed.push(fact.key());
    }
    removed
}

/// Every table `key` reads, directly or through the actions it reads (lower-case).
pub(super) fn closure(key: &str, reads_of: &dyn Fn(&str) -> BTreeSet<String>) -> BTreeSet<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![key.to_string()];
    let mut out = BTreeSet::new();
    while let Some(next) = stack.pop() {
        if !seen.insert(next.clone()) {
            continue;
        }
        for table in reads_of(&next) {
            out.insert(table.to_lowercase());
            stack.push(table);
        }
    }
    out
}

/// The declared facts a kept output's proof may have rested on (none unless `authorized`: the
/// policy lets no proof rest on a declared fact otherwise): its proof records the note that
/// declared keys and NOT NULL columns hold, and the output (through the actions it reads) reads
/// the fact's table. The prover does not say which fact it used, so every fact on a table the
/// output reads counts.
pub(super) fn used_by(
    facts: &[DeclaredFact],
    proof_assumptions: &BTreeMap<String, Vec<String>>,
    stripped: &BTreeMap<String, Withheld>,
    admission: &FactAdmission,
    reads_of: &dyn Fn(&str) -> BTreeSet<String>,
) -> Vec<Value> {
    let authorized = admission.authorized;
    let outputs_using: Vec<(&String, BTreeSet<String>)> = proof_assumptions
        .iter()
        .filter(|(_, notes)| {
            authorized
                && notes
                    .iter()
                    .any(|n| n == kumosql_prover::DECLARED_FACTS_NOTE)
        })
        .map(|(output, _)| {
            (
                output,
                reads_of(output)
                    .into_iter()
                    .map(|t| t.to_lowercase())
                    .collect(),
            )
        })
        .collect();
    facts
        .iter()
        .map(|fact| {
            let users: Vec<&String> = outputs_using
                .iter()
                .filter(|(_, reads)| reads.contains(&fact.table))
                .map(|(o, _)| *o)
                .collect();
            let mut supplied: Vec<Value> = fact
                .assertions
                .iter()
                .map(|a| json!({"kind": "assertion", "model": a}))
                .collect();
            if supplied.is_empty() {
                supplied.push(json!({"kind": "declaration"}));
            }
            let key = fact.key();
            let withheld = stripped.get(&key);
            let mut entry = json!({
                "table": fact.table, "fact": fact.fact,
                "supplied_by": supplied, "used_by_proofs": users,
                "stripped": withheld.is_some(),
            });
            if let Some(why) = withheld {
                entry["withheld"] = json!(why.code());
            } else if authorized {
                // what the authorization rests on: an enabled, retained assertion assumed to
                // pass, or the caller's own declaration
                entry["admitted_as"] = json!(if admission.assumed.contains(&key) {
                    "assumed_passing_assertion"
                } else {
                    "authorized_declaration"
                });
            }
            if admission.check_sql && withheld.is_none() && !fact.assertions.is_empty() {
                if let Some(check) = check_sql(fact) {
                    entry["check_sql"] = check;
                }
            }
            entry
        })
        .collect()
}

/// What the run let proofs rest on: whether declared facts were authorized, which of them by
/// assuming an enabled, retained assertion passes (`table: fact`), and whether check SQL is
/// wanted for the assertion-backed facts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FactAdmission {
    /// The caller asked to assume enabled, retained assertions pass.
    pub requested: bool,
    pub authorized: bool,
    pub assumed: BTreeSet<String>,
    pub check_sql: bool,
}

/// The read-only query that finds a violation of `fact` (it returns a zero count when the fact
/// holds), built by [`kumosql_prover::assumption_checks`]: identifiers only, never data.
pub(super) fn check_sql(fact: &DeclaredFact) -> Option<Value> {
    use kumosql_prover::{Assumption, AssumptionCategory, CheckTarget, ContractFactCheck};
    let (key, columns) = fact.columns();
    let target = if key {
        CheckTarget::Unique {
            table: fact.table.clone(),
            columns,
        }
    } else {
        CheckTarget::NotNull {
            table: fact.table.clone(),
            column: columns.into_iter().next()?,
        }
    };
    let text = fact.key();
    let assumption = Assumption::declared(
        AssumptionCategory::Data,
        "contract_declaration",
        Some(target.subject()),
        text.clone(),
    );
    let checks = kumosql_prover::assumption_checks(
        &[assumption],
        None,
        None,
        &[ContractFactCheck { text, target }],
    );
    let check = checks.into_iter().next()?;
    let sql = check.sql?;
    Some(json!({"sql": sql, "expect": check.expect}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(table: &str, fact: &str, assertions: &[&str]) -> DeclaredFact {
        DeclaredFact {
            table: table.into(),
            fact: fact.into(),
            assertions: assertions.iter().map(|s| s.to_string()).collect(),
            disabled: Vec::new(),
            weaker: Vec::new(),
        }
    }

    fn sources() -> Map<String, Value> {
        json!({
            "p.raw.lookup": {"columns": {"id": "INT64", "name": "STRING"},
                             "key": ["id"], "not_null": ["name"]},
            "p.raw.other": {"columns": {"id": "INT64"}, "key": ["id"]},
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn a_fact_whose_only_assertion_is_dropped_is_stripped() {
        let facts = vec![
            fact("p.raw.lookup", "key (id)", &["p.d.lookup_unique"]),
            fact("p.raw.lookup", "not null name", &["p.d.lookup_named"]),
            fact("p.raw.other", "key (id)", &[]),
        ];
        let retained: BTreeSet<String> = ["p.d.lookup_named".to_string()].into();
        let mut stripped = sources();
        let removed = strip_unbacked(&mut stripped, &facts, &retained);
        assert_eq!(removed, ["p.raw.lookup: key (id)"]);
        assert!(stripped["p.raw.lookup"].get("key").is_none());
        // a retained supplier and a declaration-only fact stay
        assert_eq!(stripped["p.raw.lookup"]["not_null"], json!(["name"]));
        assert_eq!(stripped["p.raw.other"]["key"], json!(["id"]));
    }

    #[test]
    fn a_fact_with_one_retained_supplier_among_dropped_ones_stays() {
        let facts = vec![fact("p.raw.other", "key (id)", &["p.d.a", "p.d.b"])];
        let retained: BTreeSet<String> = ["p.d.b".to_string()].into();
        let mut stripped = sources();
        assert!(strip_unbacked(&mut stripped, &facts, &retained).is_empty());
        assert_eq!(stripped, sources());
    }

    fn authorized() -> FactAdmission {
        FactAdmission {
            authorized: true,
            ..FactAdmission::default()
        }
    }

    #[test]
    fn proofs_without_the_facts_note_use_no_fact() {
        let facts = vec![fact("p.raw.lookup", "key (id)", &["p.d.lookup_unique"])];
        let mut notes = BTreeMap::new();
        notes.insert("p.d.report".to_string(), vec!["something else".to_string()]);
        let reads = |_: &str| BTreeSet::from(["p.raw.lookup".to_string()]);
        let out = used_by(&facts, &notes, &BTreeMap::new(), &authorized(), &reads);
        assert_eq!(out[0]["used_by_proofs"], json!([]));
        notes.insert(
            "p.d.report".to_string(),
            vec![kumosql_prover::DECLARED_FACTS_NOTE.to_string()],
        );
        let out = used_by(&facts, &notes, &BTreeMap::new(), &authorized(), &reads);
        assert_eq!(out[0]["used_by_proofs"], json!(["p.d.report"]));
        assert_eq!(out[0]["supplied_by"][0]["model"], "p.d.lookup_unique");
    }

    #[test]
    fn guards_name_the_reader_of_a_checked_table() {
        let needed: BTreeSet<String> = ["p.d.report".to_string()].into();
        let set = read_set(&needed, &|_| false, &|_| {
            BTreeSet::from(["P.Raw.Lookup".to_string()])
        });
        let checks: BTreeSet<String> = ["p.raw.lookup".to_string()].into();
        assert_eq!(
            guards(&checks, &set),
            [Dependency::ChecksInput {
                table: "p.raw.lookup".into(),
                read_by: vec!["p.d.report".into()]
            }]
        );
        let elsewhere: BTreeSet<String> = ["p.raw.unrelated".to_string()].into();
        assert!(guards(&elsewhere, &set).is_empty());
        let kept: BTreeSet<String> = ["p.d.report".to_string()].into();
        assert_eq!(
            guards(&kept, &set),
            [Dependency::ChecksKept {
                table: "p.d.report".into()
            }]
        );
    }
}
