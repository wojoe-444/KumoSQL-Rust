//! `compare_queries`: is my rewrite still the same query?
//!
//! The equivalence prover behind one call: first with nothing assumed (structural and algebraic
//! proof, SMT, and the bounded counterexample search), then, when that does not settle it, with the
//! columns, keys and NOT NULL columns the project declares. The answer is `equivalent` (with the
//! assumptions the proof rests on), `not_equivalent` (a small made-up database on which the two
//! queries return different rows) or `unknown` (with the reason; it is never read as "different"
//! or as "the same").
//!
//! What `kumosql prove` and `kumosql difference` report about conditions, differences and check SQL is
//! asked for too, with the same prover calls, and only inside the same time limit:
//!
//! * when the verdict is not `equivalent`, the **conditional search** looks for facts the queries
//!   do not state (a NOT NULL column, a unique key, a foreign key) under which the pair is proven
//!   equivalent. Each condition comes with the query that counts the rows breaking it, and says
//!   `not checked`: this tool runs no query, so a condition is never read as true and the verdict
//!   stays what it was;
//! * when no conditions settle it, the **difference search** asks for a verified predicate P
//!   ([`kumosql_prover::find_difference_surface`]): "the same except on rows where P holds";
//! * the **verifier SQL**, a query that compares the two result bags on real data, comes with every
//!   verdict but `equivalent`;
//! * when the pair is proven only with the project's declared facts, the **needed-facts search**
//!   drops one fact at a time while the proof still goes through, and the answer names each fact
//!   the proof needs with where it was declared (a model's `assertions`, a declaration, an assertion
//!   file, a Malloy or docs file, `--assume-grain`, the schema snapshot, the model's own query) and
//!   how it is checked.
//!
//! Each search starts only with at least [`MIN_SEARCH_SECONDS`] of the limit left, and one that does
//! not finish says so; a search that finds nothing adds nothing. SQL in an answer is shown whole or
//! not at all ([`keep_sql_whole`]). Nothing here touches a database or the network.

use kumosql_core::num::round_half_away;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kumosql_analysis::source_grain::ClaimKind;
use kumosql_analysis::table_profile::GrainStatus;
use kumosql_prover::{
    find_difference_surface, prove_equivalent, Condition, EquivalenceResult, EquivalenceStatus,
    ProveOptions, ProverSchema, TableSchema, DECLARED_FACTS_NOTE,
};

use crate::answer::{clip, clip_strings, render, Answer, Listing, ToolError, MAX_BYTES};
use crate::json::J;
use crate::project::Project;
use crate::reasons::bare;
use crate::registry::{boolean, integer, string, Args, Tool};

pub const DEFAULT_SECONDS: i64 = 10;
pub const MAX_SECONDS: i64 = 60;
const MAX_SQL: usize = 50_000;
const SHOWN_ROWS: usize = 3;
/// The least time left of the limit that a follow-up search (conditions, difference, needed
/// facts) is started with.
pub const MIN_SEARCH_SECONDS: f64 = 1.0;
/// The keys under which a list item or a field of an answer carries SQL: shown whole or not at
/// all (a query cut short can still run, and count something else).
pub const SQL_KEYS: [&str; 3] = ["check", "sql", "where"];

/// How a declared fact or a condition is known to hold.
pub const NOT_CHECKED: &str = "not checked";
pub const CHECKED_BY_USER: &str = "checked by the user";
pub const CHECKED_BY_QUERY: &str = "checked with a query";
pub const INFERRED: &str = "inferred from the model's query";
pub const ENFORCED: &str = "enforced by BigQuery";
/// A standalone contract whose enforcement the caller authorized
/// ([`kumosql_contracts::Authorization::trust_enforcement`]). Neither BigQuery nor this server was
/// asked: the caller vouches that the warehouse enforces it.
pub const ENFORCEMENT_AUTHORIZED: &str = "enforcement authorized by the caller, not checked here";
/// A standalone contract whose recorded check result the caller authorized
/// ([`kumosql_contracts::Authorization::trust_observations`]). This server did not run the check.
pub const CHECK_AUTHORIZED: &str = "check result authorized by the caller, not run here";

fn status_rank(status: &str) -> u8 {
    match status {
        ENFORCED => 0,
        INFERRED => 1,
        CHECKED_BY_QUERY => 2,
        CHECKED_BY_USER | ENFORCEMENT_AUTHORIZED | CHECK_AUTHORIZED => 3,
        _ => 4,
    }
}

/// Statuses that no query or warehouse reading backs here: the answer gives the query that counts
/// the rows breaking the fact, and says to run it.
fn needs_check(status: &str) -> bool {
    matches!(
        status,
        NOT_CHECKED | CHECKED_BY_USER | ENFORCEMENT_AUTHORIZED | CHECK_AUTHORIZED
    )
}

fn status_note(status: &str) -> Option<&'static str> {
    match status {
        CHECKED_BY_QUERY => Some("Dataform runs the assertion with the pipeline; its last result is not read here"),
        ENFORCED => Some("a REQUIRED column in the schema snapshot; BigQuery rejects NULLs while the column stays REQUIRED"),
        INFERRED => Some("the model's query groups or deduplicates by these columns, so each value set is one row of a table or view it builds"),
        ENFORCEMENT_AUTHORIZED => Some("the caller that loaded the contracts vouches that the warehouse enforces this; this server cannot see the warehouse"),
        CHECK_AUTHORIZED => Some("the caller that loaded the contracts vouches for a recorded passing check; this server did not run it"),
        _ => None,
    }
}

pub fn tool() -> Tool {
    Tool {
        name: "compare_queries",
        title: "Compare two queries",
        description: "Is my rewrite still the same query? Compares two SELECT queries as SQL or Dataform SQLX, with or without a project, \
and answers equivalent (proven, with its assumptions; a proof that needs the project's declared keys or NOT NULL columns names \
each fact it needs and where it was declared), not equivalent (with a small database on which they differ) or unknown (with the \
reason). Unknown is not a claim either way. When the answer is not equivalent, the rest of the time limit looks for conditions that \
would make the queries equivalent (each with a query that checks it; never assumed true) and for a predicate they differ only under, \
and the answer adds a query that compares the two results on real data. Rows are compared as bags unless respect_row_order is set. \
Stops at time_limit seconds.",
        properties: vec![
            ("left", string("The original query (Dataform ${ref(\"table\")} is read as that table).")),
            ("right", string("The rewritten query.")),
            ("time_limit", integer(&format!("Seconds the check and its follow-up searches may take together (default {DEFAULT_SECONDS}, from 1 to {MAX_SECONDS})."))),
            ("respect_row_order", boolean("Also require the same ORDER BY on both (default false: rows are compared as a bag; the follow-up searches then do not run).")),
            ("same_tie_breaking", boolean("Assume both queries break ordering ties the same way. Default false. This does not guarantee deterministic results.")),
            ("self_table", string("The project table ${self()} stands for in the queries (optional; without it ${self()} is not read).")),
        ],
        required: &["left", "right"],
        open_world: false,
        run,
        assets: None,
    }
}

// ------------------------------------------------------------------ the project's facts

/// One fact the prover may assume about a table: `(table, kind, columns)`, the table lower case
/// as the prover's schema names it, `kind` `not_null`, `unique` or `foreign_key`. A foreign key's
/// columns are `child columns, "->", parent table, parent columns` (see [`foreign_key_fact`]).
pub type FactKey = (String, String, Vec<String>);

const FK_ARROW: &str = "->";

/// The [`FactKey`] of a foreign key of `table`.
pub fn foreign_key_fact(table: &str, fk: &kumosql_prover::ForeignKey) -> FactKey {
    let mut columns: Vec<String> = fk.columns.iter().map(|c| c.to_lowercase()).collect();
    columns.push(FK_ARROW.to_string());
    columns.push(fk.parent.clone());
    columns.extend(fk.parent_columns.iter().map(|c| c.to_lowercase()));
    (table.to_string(), "foreign_key".to_string(), columns)
}

/// `(child columns, parent table, parent columns)` of a `foreign_key` fact's columns.
fn foreign_key_parts(columns: &[String]) -> Option<(&[String], &str, &[String])> {
    let arrow = columns.iter().position(|c| c == FK_ARROW)?;
    let parent = columns.get(arrow + 1)?;
    Some((&columns[..arrow], parent.as_str(), &columns[arrow + 2..]))
}

/// The facts handed to the prover, and where each came from.
pub struct ProjectFacts {
    pub schema: ProverSchema,
    /// fact -> `(origin, status)` in the order they were found.
    pub origins: BTreeMap<FactKey, Vec<(String, &'static str)>>,
    /// What the standalone contracts of [`crate::project::Inputs::contracts`] left out of the
    /// schema, and the assumptions of the ones written to it. `None` without contracts.
    pub contracts: Option<kumosql_contracts::ContractNotes>,
    /// Config facts of models that were not given to the prover (a merge key that nothing checks,
    /// the assertions of a model Dataform does not run or may not run, assertions a strict or
    /// snapshot policy does not admit), each with the reason.
    pub withheld: Vec<String>,
}

impl ProjectFacts {
    fn record(
        &mut self,
        table: &str,
        kind: &str,
        columns: &[String],
        origin: String,
        status: &'static str,
    ) {
        let key = (
            kumosql_prover::schema::normalize_table_key(table),
            kind.to_string(),
            columns.iter().map(|c| c.to_lowercase()).collect(),
        );
        let found = self.origins.entry(key).or_default();
        if !found.iter().any(|(o, _)| *o == origin) {
            found.push((origin, status));
        }
    }

    /// One needed fact for the answer: the fact in words about the table it names, where it came
    /// from, its status, and (when nothing checks it) the query that counts the rows breaking it.
    pub fn describe(&self, fact: &FactKey) -> J {
        let (table, kind, columns) = fact;
        let fk = (kind == "foreign_key")
            .then(|| foreign_key_parts(columns))
            .flatten();
        let text = if let Some((child, parent, parent_columns)) = fk {
            format!(
                "{table}({}) references {parent}({}) (every non-NULL value occurs in the parent; not that the parent is unique)",
                child.join(", "),
                parent_columns.join(", ")
            )
        } else if kind == "not_null" {
            format!(
                "{table}.{} is NOT NULL",
                columns.first().cloned().unwrap_or_default()
            )
        } else {
            format!("({}) is unique in {table}", columns.join(", "))
        };
        let found = self.origins.get(fact).cloned().or_else(|| {
            (kind == "unique")
                .then(|| {
                    let wanted: std::collections::BTreeSet<&String> = columns.iter().collect();
                    self.origins
                        .iter()
                        .find(|((t, k, c), _)| {
                            t == table
                                && k == "unique"
                                && c.iter().collect::<std::collections::BTreeSet<_>>() == wanted
                        })
                        .map(|(_, v)| v.clone())
                })
                .flatten()
        });
        let found =
            found.unwrap_or_else(|| vec![("declared in the project".to_string(), NOT_CHECKED)]);
        let status = found
            .iter()
            .map(|(_, s)| *s)
            .min_by_key(|s| status_rank(s))
            .unwrap_or(NOT_CHECKED);
        let from: Vec<&str> = found.iter().map(|(o, _)| o.as_str()).collect();
        let mut item = crate::obj! {
            "fact" => text,
            "from" => clip(&from.join("; "), 160),
            "status" => status,
        };
        if needs_check(status) {
            let check = if let Some((child, parent, parent_columns)) = fk {
                Condition::foreign_key(table, child, parent, parent_columns).check_sql
            } else if kind == "not_null" {
                Condition::not_null(table, columns.first().map(String::as_str).unwrap_or(""))
                    .check_sql
            } else {
                Condition::unique(table, columns).check_sql
            };
            item.insert("check", check);
        }
        item
    }
}

/// The columns, types, NOT NULL columns and unique keys the project declares or derives, for the
/// prover, and where each fact comes from: a model's `assertions` (`nonNull`, `uniqueKey`), the
/// grain claims (declarations, assertion files, Malloy and docs files, `--assume-grain`), the grain
/// a model's query derives, and the REQUIRED columns of the schema snapshot.
///
/// What a model's config states is read through [`kumosql_refactor::pipeline_equivalence`]'s
/// `model_proof_facts`, the same rule the pipeline prover uses: an incremental table's merge
/// `uniqueKey` is not an assertion (nothing checks it), a disabled model, or one whose `disabled`
/// is computed, has no live assertions, and under a strict or snapshot contracts policy no
/// Dataform assertion is admitted. Grains are derived by an analysis that reads the merge key as
/// a declared key, so when anything is withheld the facts are built from a copy of the project
/// whose models hold only the usable keys; the loaded project keeps the merge keys for every
/// other tool.
pub fn project_facts(p: &Project) -> Arc<ProjectFacts> {
    p.memo("compare_facts", || {
        use kumosql_refactor::pipeline_equivalence::{assertions_denied, proof_pipeline};
        let denied = assertions_denied(p.inputs.contracts.as_deref());
        match proof_pipeline(&p.pipeline, denied.as_deref()) {
            Some((pipeline, withheld)) => {
                let view = Project::new(pipeline, p.settings.clone()).with_inputs(p.inputs.clone());
                build_facts(&view, withheld, denied.as_deref())
            }
            None => build_facts(p, Vec::new(), denied.as_deref()),
        }
    })
}

/// `denied` is [`kumosql_refactor::pipeline_equivalence::assertions_denied`]'s answer: when the
/// project's own facts may not rest a proof under the bridge's policy, no grain (declared,
/// asserted, from Malloy or docs, `--assume-grain`, or derived from a query that may read one) is
/// written as a unique key, and under the exploratory policy no snapshot column either. Each is
/// listed with its origin instead. The schema keeps its tables and columns, and the contracts the
/// bridge admitted are applied on top as before.
fn build_facts(p: &Project, withheld: Vec<String>, denied: Option<&str>) -> ProjectFacts {
    {
        let exploratory = p.inputs.contracts.as_deref().is_some_and(|b| {
            kumosql_refactor::pipeline_equivalence::policy_name(b) == "exploratory"
        });
        let mut used_config = 0usize;
        let mut facts = ProjectFacts {
            schema: ProverSchema::new(),
            origins: BTreeMap::new(),
            contracts: None,
            withheld,
        };
        let types = p.column_types();
        for key in p.tables() {
            let columns = p.columns_of(key);
            if columns.is_empty() {
                continue;
            }
            let name = p.physical_name(key);
            let typed: Vec<(String, String)> = columns
                .iter()
                .map(|c| {
                    (
                        c.clone(),
                        types
                            .type_of(key, c)
                            .map(|t| t.to_string())
                            .unwrap_or_default(),
                    )
                })
                .collect();
            // only the types the counterexample generator can fill: a TIMESTAMP column given as such would stop the search
            let mut table = TableSchema::new(columns.iter().map(String::as_str)).with_types(
                typed
                    .iter()
                    .filter(|(_, t)| kumosql_prover::ColType::from_bigquery(t).is_some())
                    .map(|(c, t)| (c.as_str(), t.as_str())),
            );
            let mut not_null: Vec<String> = Vec::new();
            if let Some(model) = p.pipeline.models.get(key) {
                for column in &model.non_null {
                    used_config += 1;
                    not_null.push(column.clone());
                    facts.record(
                        &name,
                        "not_null",
                        std::slice::from_ref(column),
                        format!("nonNull assertion of model {}", bare(key)),
                        CHECKED_BY_QUERY,
                    );
                }
                for unique in &model.unique_keys {
                    used_config += 1;
                    table = table.with_unique_key(unique.iter().map(String::as_str));
                    facts.record(
                        &name,
                        "unique",
                        unique,
                        format!("uniqueKey assertion of model {}", bare(key)),
                        CHECKED_BY_QUERY,
                    );
                }
            }
            if let Some(rows) = p.snapshot_columns(key) {
                for row in rows.iter().filter(|r| r.is_nullable == Some(false)) {
                    if exploratory {
                        facts.withheld.push(format!(
                            "schema snapshot: {}.{} is REQUIRED was not used: {}",
                            bare(key),
                            row.column,
                            denied.unwrap_or_default()
                        ));
                        continue;
                    }
                    not_null.push(row.column.clone());
                    facts.record(
                        &name,
                        "not_null",
                        std::slice::from_ref(&row.column),
                        format!("schema snapshot: {}.{} is REQUIRED", bare(key), row.column),
                        ENFORCED,
                    );
                }
            }
            if let Some(why) = denied {
                if let Some(grain) = p.grain_keys(key).filter(|g| !g.is_empty()) {
                    let origin = p
                        .grain_claim(key)
                        .map(|c| c.origin.clone())
                        .or_else(|| {
                            p.profiles()
                                .get(key)
                                .and_then(|prof| p.grain_origin(key, &prof.grain))
                        })
                        .unwrap_or_else(|| "the project".to_string());
                    facts.withheld.push(format!(
                        "grain ({}) of {} ({origin}) was not used: {why}",
                        grain.join(", "),
                        bare(key)
                    ));
                }
            } else if let Some(grain) = p.grain_keys(key).filter(|g| !g.is_empty()) {
                table = table.with_unique_key(grain.iter().map(String::as_str));
                let derived = p.profiles().get(key).is_some_and(|prof| {
                    prof.grain.known() && prof.grain.status == GrainStatus::Derived
                });
                if derived {
                    facts.record(
                        &name,
                        "unique",
                        &grain,
                        format!("the query of model {} (its grain)", bare(key)),
                        INFERRED,
                    );
                } else if let Some(claim) = p.grain_claim(key) {
                    let status = match claim.kind {
                        ClaimKind::Assume => CHECKED_BY_USER,
                        ClaimKind::Assertion => CHECKED_BY_QUERY,
                        ClaimKind::Config | ClaimKind::Malloy | ClaimKind::Docs => NOT_CHECKED,
                    };
                    facts.record(&name, "unique", &grain, claim.origin.clone(), status);
                } else if let Some(origin) = p
                    .profiles()
                    .get(key)
                    .and_then(|prof| p.grain_origin(key, &prof.grain))
                {
                    let status = if origin == "--assume-grain" {
                        CHECKED_BY_USER
                    } else {
                        NOT_CHECKED
                    };
                    facts.record(&name, "unique", &grain, origin, status);
                }
            }
            if !not_null.is_empty() {
                table = table.with_not_null(not_null.iter().map(String::as_str));
            }
            facts.schema.add_table(&name, table);
        }
        if let Some(bridge) = &p.inputs.contracts {
            apply_contracts(&mut facts, bridge, used_config);
        }
        facts
    }
}

/// Writes the facts of `bridge` that its policy admitted and a schema states exactly into
/// `facts.schema` (the same [`kumosql_contracts::ProverBridge::apply`] the pipeline prover
/// calls), records where each came from, and keeps what was left out.
fn apply_contracts(
    facts: &mut ProjectFacts,
    bridge: &kumosql_contracts::ProverBridge,
    used_config: usize,
) {
    use kumosql_contracts::{ProverFact, Support};
    let applied = bridge.apply(&mut facts.schema);
    let policy = format!("{:?}", bridge.policy().kind).to_lowercase();
    for a in &applied.applied {
        let Some(c) = bridge.converted().iter().find(|c| c.fact == a.fact) else {
            continue;
        };
        let status = match c.support {
            // both are claims the caller authorized ([`kumosql_contracts::Authorization`]); this
            // server neither asked the warehouse nor ran the check, so neither is "enforced by BigQuery"
            Support::Enforced => ENFORCEMENT_AUTHORIZED,
            Support::Verified => CHECK_AUTHORIZED,
            Support::Contract | Support::Derived => NOT_CHECKED,
        };
        let labels = if c.labels.is_empty() {
            "derived by a rule this server does not validate".to_string()
        } else {
            c.labels.join(", ")
        };
        let origin = format!("standalone contract `{labels}` (admitted under the {policy} policy)");
        let key = match &a.target {
            ProverFact::NotNull { table, column } => {
                (table.clone(), "not_null".to_string(), vec![column.clone()])
            }
            ProverFact::UniqueKey { table, columns } => {
                (table.clone(), "unique".to_string(), columns.clone())
            }
            // a dependency is never offered as a droppable fact (a proof that uses one lists it
            // among its own assumptions), so it has no origin entry to keep
            ProverFact::FunctionalDependency { .. } => continue,
            // likewise a key of some rows only: a proof that uses it lists it with its scope
            ProverFact::ScopedUniqueKey { .. } => continue,
            ProverFact::RowCondition { table, label, .. } => (
                table.clone(),
                "row_condition".to_string(),
                vec![label.clone()],
            ),
            ProverFact::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => foreign_key_fact(
                table,
                &kumosql_prover::ForeignKey {
                    columns: columns.clone(),
                    parent: parent.clone(),
                    parent_columns: parent_columns.clone(),
                },
            ),
        };
        let found = facts.origins.entry(key).or_default();
        if !found.iter().any(|(o, _)| *o == origin) {
            found.push((origin, status));
        }
    }
    // the bridge's own notes, plus a line for each fact that rests on a derivation nobody here
    // validates; the models' config facts left out are listed on their own (`withheld`)
    let config = kumosql_refactor::pipeline_equivalence::ConfigFacts {
        used: used_config,
        withheld: Vec::new(),
    };
    facts.contracts = Some(
        kumosql_refactor::pipeline_equivalence::pipeline_contract_notes(bridge, &applied, &config),
    );
}

/// The columns, types, NOT NULL columns and unique keys the project declares or derives, for the prover.
pub fn prover_schema(p: &Project) -> Arc<ProverSchema> {
    p.memo("prover_schema", || project_facts(p).schema.clone())
}

/// The schema keys of the tables `queries` name (`None` when one does not parse: every table is
/// then offered).
fn written_tables(schema: &ProverSchema, queries: &[&str]) -> Option<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    for sql in queries {
        let query = kumosql_sql::parse_query(sql).ok()?;
        for name in query.referenced_tables() {
            let spelled: Vec<String> = [
                name.project.clone(),
                name.dataset.clone(),
                Some(name.name.clone()),
            ]
            .into_iter()
            .flatten()
            .collect();
            if let Some(key) = schema.resolve_key(&spelled.join(".")) {
                if !found.contains(&key) {
                    found.push(key);
                }
            }
        }
    }
    Some(found)
}

/// Every declared fact on the tables the queries name, in a fixed order.
fn offered_facts(schema: &ProverSchema, left: &str, right: &str) -> Vec<FactKey> {
    let tables = written_tables(schema, &[left, right])
        .unwrap_or_else(|| schema.tables.keys().cloned().collect());
    let mut out: Vec<FactKey> = Vec::new();
    for key in tables {
        let Some(table) = schema.tables.get(&key) else {
            continue;
        };
        for column in &table.not_null {
            let fact = (
                key.clone(),
                "not_null".to_string(),
                vec![column.to_lowercase()],
            );
            if !out.contains(&fact) {
                out.push(fact);
            }
        }
        for unique in &table.unique_keys {
            let fact = (
                key.clone(),
                "unique".to_string(),
                unique.iter().map(|c| c.to_lowercase()).collect(),
            );
            if !out.contains(&fact) {
                out.push(fact);
            }
        }
        for fk in &table.foreign_keys {
            let fact = foreign_key_fact(&key, fk);
            if !out.contains(&fact) {
                out.push(fact);
            }
        }
    }
    out
}

/// `schema` with only the facts in `kept` on the tables `facts` concerns.
fn schema_with(schema: &ProverSchema, all: &[FactKey], kept: &[FactKey]) -> ProverSchema {
    let mut out = schema.clone();
    let tables: std::collections::BTreeSet<&String> = all.iter().map(|(t, _, _)| t).collect();
    for key in tables {
        if let Some(table) = out.tables.get_mut(key) {
            table.not_null.retain(|c| {
                kept.contains(&(key.clone(), "not_null".to_string(), vec![c.to_lowercase()]))
            });
            table.unique_keys.retain(|u| {
                kept.contains(&(
                    key.clone(),
                    "unique".to_string(),
                    u.iter().map(|c| c.to_lowercase()).collect(),
                ))
            });
            table
                .foreign_keys
                .retain(|fk| kept.contains(&foreign_key_fact(key, fk)));
        }
    }
    out
}

// ------------------------------------------------------------------ the prover calls

/// `f()` on a worker thread, or `Err("timeout")` when it does not finish within `seconds`. A
/// check that runs past the cap is abandoned: its answer is never used.
pub fn run_capped<T: Send + 'static>(
    seconds: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, &'static str> {
    run_capped_for(Duration::from_secs(seconds), f)
}

/// [`run_capped`] with a [`Duration`]. A panic in `f` is `Err("crash")`, located and logged by
/// nothing (the caller says it stopped with an error).
pub fn run_capped_for<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, &'static str> {
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("kumosql-mcp-check".into())
        .spawn(move || {
            let outcome = crate::failure::guarded(f);
            let _ = sender.send(outcome);
        });
    if spawned.is_err() {
        return Err("crash");
    }
    match receiver.recv_timeout(limit) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err("crash"),
        Err(mpsc::RecvTimeoutError::Timeout) => Err("timeout"),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("crash"),
    }
}

/// The time limit argument, checked.
pub fn time_limit(args: &Args, default: i64) -> Result<u64, ToolError> {
    let seconds = args.int("time_limit").unwrap_or(default);
    if !(1..=MAX_SECONDS).contains(&seconds) {
        return Err(ToolError::new(format!(
            "time_limit must be from 1 to {MAX_SECONDS} seconds"
        ))
        .with_next(format!("Pass time_limit between 1 and {MAX_SECONDS}.")));
    }
    Ok(seconds as u64)
}

struct Outcome {
    result: EquivalenceResult,
    proof_outcome: kumosql_prover::ProofOutcome,
    admission: kumosql_prover::admission::AdmissionSummary,
    with_facts: bool,
    /// The plain check's bag-comparison query.
    verifier_sql: Option<String>,
}

#[derive(Clone, Copy)]
struct Comparison {
    ordered: bool,
    same_tie_breaking: bool,
}

fn options(mode: Comparison, schema: Option<ProverSchema>, conditional: bool) -> ProveOptions {
    ProveOptions {
        ignore_row_order: !mode.ordered,
        conditional,
        ..ProveOptions::for_caller(
            schema,
            mode.same_tie_breaking,
            kumosql_prover::SearchConfig::default(),
        )
    }
}

fn prove_pair(left: &str, right: &str, mode: Comparison, schema: &ProverSchema) -> Outcome {
    let plain = options(mode, None, false);
    let first = prove_equivalent(left, right, &plain);
    let verifier_sql = first.verifier_sql.clone();
    // Include assessment in the same time budget as the proof. Only reason
    // codes leave this boundary, never raw diagnostics from a failed proof.
    let finish = |result: EquivalenceResult, opts: &ProveOptions| {
        let assessment = kumosql_prover::assess(left, right, &result, opts);
        Outcome {
            admission: kumosql_prover::decide(&assessment, &Default::default()).summary(),
            proof_outcome: assessment.outcome,
            result,
            with_facts: opts.schema.is_some(),
            verifier_sql,
        }
    };
    if first.status == EquivalenceStatus::Proven || schema.is_empty() {
        return finish(first, &plain);
    }
    let scoped = options(mode, Some(schema.clone()), false);
    let second = prove_equivalent(left, right, &scoped);
    if second.status == EquivalenceStatus::Unknown && first.status == EquivalenceStatus::Unknown {
        return finish(first, &plain);
    }
    finish(second, &scoped)
}

/// A conditional proof as plain data: the conditions in one line, and each with its check query.
struct Conditional {
    when: String,
    how: String,
    assumptions: Vec<String>,
    conditions: Vec<(String, String)>,
}

fn conditional_of(result: &EquivalenceResult) -> Option<Conditional> {
    if result.conditions.is_empty() || result.status == EquivalenceStatus::Proven {
        return None;
    }
    let texts: Vec<String> = result.conditions.iter().map(|c| c.text.clone()).collect();
    Some(Conditional {
        when: texts.join(" and "),
        how: result.reason.clone(),
        assumptions: result.conditional_assumptions.clone(),
        conditions: result
            .conditions
            .iter()
            .map(|c| (c.text.clone(), c.check_sql.clone()))
            .collect(),
    })
}

/// A verified "differs only when P".
struct Difference {
    sql: String,
    exact: bool,
    tables: Vec<String>,
}

/// Which facts a proof needs: `(status, needed, proofs run)`, `status` `proven` when the proof
/// still goes through with the facts on the queried tables alone.
struct Needed {
    status: &'static str,
    needed: Vec<FactKey>,
    proofs_run: usize,
}

fn find_needed(
    left: &str,
    right: &str,
    mode: Comparison,
    schema: &ProverSchema,
    deadline: Instant,
) -> Needed {
    let all = offered_facts(schema, left, right);
    let proves = |kept: &[FactKey]| {
        let trial = schema_with(schema, &all, kept);
        let mut opts = options(mode, Some(trial), false);
        opts.counterexamples = false;
        prove_equivalent(left, right, &opts).status == EquivalenceStatus::Proven
    };
    let mut runs = 1;
    if !proves(&all) {
        return Needed {
            status: "not_proven",
            needed: Vec::new(),
            proofs_run: runs,
        };
    }
    let mut kept = all.clone();
    for fact in &all {
        if Instant::now() >= deadline {
            return Needed {
                status: "timeout",
                needed: Vec::new(),
                proofs_run: runs,
            };
        }
        let trial: Vec<FactKey> = kept.iter().filter(|f| *f != fact).cloned().collect();
        runs += 1;
        if proves(&trial) {
            kept = trial;
        }
    }
    Needed {
        status: "proven",
        needed: kept,
        proofs_run: runs,
    }
}

/// `(result, how)` of one follow-up search given the time left until `deadline`: `how` is
/// `done`, `no_time`, `timeout:<seconds>` or `crash`.
fn search<T: Send + 'static>(
    deadline: Instant,
    f: impl FnOnce(Instant) -> T + Send + 'static,
) -> (Option<T>, String) {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.as_secs_f64() < MIN_SEARCH_SECONDS {
        return (None, "no_time".into());
    }
    match run_capped_for(left, move || f(deadline)) {
        Ok(value) => (Some(value), "done".into()),
        Err("timeout") => (None, format!("timeout:{:.0}", left.as_secs_f64())),
        Err(_) => (None, "crash".into()),
    }
}

fn searched(how: &str, found: bool) -> String {
    if how == "done" {
        return if found { "found" } else { "none found" }.into();
    }
    if how == "no_time" {
        return format!("not run: less than {MIN_SEARCH_SECONDS:.0} s of the time limit was left");
    }
    if let Some(seconds) = how.strip_prefix("timeout:") {
        return format!("did not finish in the {seconds} s left of the time limit");
    }
    "stopped with an error".into()
}

fn value(v: &kumosql_prover::Value) -> J {
    clip_strings(&J::from(v.to_json()), 40)
}

// ------------------------------------------------------------------ the tool

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let mut answer = compare(p, args)?;
    if args.flag("same_tie_breaking") {
        // Give the opt-in precedence over the six-item assumption summary, including
        // on conditional proofs and on paths that never reached the SMT solver.
        let note = "same_tie_breaking assumes identical handling of ties";
        let mut items = vec![J::from(note)];
        if let Some(previous) = answer.lists.shift_remove("assumptions") {
            let prefix = clip(kumosql_prover::smt::SAME_TIE_BREAKING_ASSUMPTION, 140);
            items.extend(
                previous
                    .items
                    .into_iter()
                    .filter(|a| a.as_str() != Some(prefix.as_str())),
            );
        }
        answer.list("assumptions", Listing::new(items).keep(1));
    }
    keep_sql_whole(&mut answer, args.max_bytes());
    Ok(answer)
}

/// SQL is shown whole or not at all. Where the size bound would clip a query in a list item or a
/// field (its last resort, after cutting lists), the query is taken out and its place says which
/// `max_bytes` shows it.
pub fn keep_sql_whole(answer: &mut Answer, max_bytes: usize) {
    let out = render(answer, max_bytes);
    let mut everything: Option<usize> = None;
    let mut full = |answer: &Answer| -> usize {
        *everything.get_or_insert_with(|| MAX_BYTES.min(render(answer, MAX_BYTES).size() + 100))
    };
    let mut cut: Vec<(String, Option<usize>, &'static str)> = Vec::new();
    for (name, listing) in &answer.lists {
        let sent = out.get(name).and_then(J::as_list).unwrap_or(&[]);
        for (i, (item, sent_item)) in listing.items.iter().zip(sent.iter()).enumerate() {
            for key in SQL_KEYS {
                if item.get(key).is_some() && sent_item.get(key) != item.get(key) {
                    cut.push((name.clone(), Some(i), key));
                }
            }
        }
    }
    for (name, value) in &answer.fields {
        let Some(sent) = out.get(name) else { continue };
        if !matches!(sent, J::Map(_)) {
            continue;
        }
        for key in SQL_KEYS {
            if value.get(key).is_some() && sent.get(key) != value.get(key) {
                cut.push((name.clone(), None, key));
            }
        }
    }
    if cut.is_empty() {
        return;
    }
    let shows = full(answer);
    let note = if shows < MAX_BYTES {
        format!("cut by the size bound; ask again with max_bytes={shows} to see it")
    } else {
        "longer than an answer holds".to_string()
    };
    for (name, index, key) in cut {
        let target = match index {
            Some(i) => answer.lists.get_mut(&name).and_then(|l| l.items.get_mut(i)),
            None => answer.fields.get_mut(&name),
        };
        if let Some(J::Map(map)) = target {
            map.shift_remove(key);
            map.insert(format!("{key}_not_shown"), J::from(note.as_str()));
        }
    }
}

fn compare(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let (left, right) = (
        args.str("left").unwrap_or_default(),
        args.str("right").unwrap_or_default(),
    );
    for (name, sql) in [("left", left), ("right", right)] {
        if sql.len() > MAX_SQL {
            return Err(ToolError::new(format!(
                "{name} is too long (50,000 characters at most)"
            )));
        }
    }
    let seconds = time_limit(args, DEFAULT_SECONDS)?;
    let self_table = args.str("self_table");
    let mut answer = Answer::new("");
    let (left, left_refs) = crate::sqltext::draft_sql(p, left, self_table, &mut answer)?;
    let (right, right_refs) = crate::sqltext::draft_sql(p, right, self_table, &mut answer)?;
    if left.contains("${") || right.contains("${") {
        answer.summary = "Unknown. A SQLX expression needs compiled SQL.".into();
        answer.field("verdict", "unknown");
        answer.unknown(
            "equivalence",
            "the SQLX expression could expand to arbitrary SQL",
        );
        answer.next("Pass compiled SQL or set self_table for ${self()}.");
        return Ok(answer);
    }
    let mut refs: Vec<String> = Vec::new();
    for r in left_refs.into_iter().chain(right_refs) {
        if !refs.contains(&r) {
            refs.push(r);
        }
    }
    let ordered = args.flag("respect_row_order");
    let mode = Comparison {
        ordered,
        same_tie_breaking: args.flag("same_tie_breaking"),
    };
    let facts = project_facts(p);
    let schema = Arc::new(facts.schema.clone());

    let began = Instant::now();
    let deadline = began + Duration::from_secs(seconds);
    let outcome = {
        let (l, r, s) = (left.clone(), right.clone(), schema.clone());
        run_capped(seconds, move || prove_pair(&l, &r, mode, &s))
    };

    answer.field(
        "compared_as",
        if ordered {
            "ordered rows (ORDER BY must match)"
        } else {
            "bags of rows (row order ignored)"
        },
    );
    if !refs.is_empty() {
        answer.field("refs_read_as", refs);
    }
    let outcome = match outcome {
        Ok(o) => o,
        Err(failure) => {
            answer.count("seconds", round_half_away(began.elapsed().as_secs_f64(), 1));
            answer.count("time_limit", seconds);
            answer.summary = if failure == "timeout" {
                format!("Unknown: the check did not finish in {seconds} s.")
            } else {
                "Unknown: the check failed (the prover stopped with an error).".into()
            };
            answer.field("verdict", "unknown");
            answer.field("proof_outcome", "unresolved");
            answer.field(
                "admission",
                J::from(serde_json::json!({
                    "permitted": false,
                    "reasons": [if failure == "timeout" { "timed_out" } else { "inconclusive" }]
                })),
            );
            answer.unknown(
                "whether the queries are equivalent",
                if failure == "timeout" {
                    "no result within the time cap"
                } else {
                    "the prover stopped with an error"
                },
            );
            answer.next(format!(
                "Pass a larger time_limit (at most {MAX_SECONDS}) or compare smaller pieces; unknown does not mean different."
            ));
            return Ok(answer);
        }
    };
    let result = &outcome.result;
    let searchable = !ordered
        && kumosql_sql::parse_query(&left).is_ok()
        && kumosql_sql::parse_query(&right).is_ok();

    // the follow-up searches, in what is left of the time limit
    let mut conditional: Option<Conditional> = None;
    let mut difference: Option<Difference> = None;
    let mut searches: Vec<(&str, String)> = Vec::new();
    let mut needed: (Option<Needed>, String) = (None, "no_time".into());
    if result.status == EquivalenceStatus::Proven {
        if outcome.with_facts {
            let (l, r, s) = (left.clone(), right.clone(), schema.clone());
            needed = search(deadline, move |until| find_needed(&l, &r, mode, &s, until));
        }
    } else if searchable {
        let (l, r, s) = (left.clone(), right.clone(), schema.clone());
        let (found, how) = search(deadline, move |_| {
            let mut opts = options(mode, Some((*s).clone()), true);
            opts.counterexamples = false;
            conditional_of(&prove_equivalent(&l, &r, &opts))
        });
        let found = found.flatten();
        searches.push(("conditions", searched(&how, found.is_some())));
        if found.is_some() {
            conditional = found;
            searches.push(("difference", "not run: conditions settle the pair".into()));
        } else {
            let (l, r) = (left.clone(), right.clone());
            let (found, how) = search(deadline, move |_| {
                let mut opts = options(mode, None, false);
                opts.counterexamples = false;
                find_difference_surface(&l, &r, &opts)
                    .filter(|d| d.verified)
                    .map(|d| Difference {
                        sql: d.predicate_sql,
                        exact: d.exact,
                        tables: d.tables,
                    })
            });
            let found = found.flatten();
            searches.push(("difference", searched(&how, found.is_some())));
            difference = found;
        }
    }
    answer.count("seconds", round_half_away(began.elapsed().as_secs_f64(), 1));
    answer.count("time_limit", seconds);
    // Standalone contract facts the prover was not given as schema facts, and why. The facts it
    // was given are named, with where each came from, by the needed-facts search below.
    if let Some(notes) = facts
        .contracts
        .as_ref()
        .filter(|n| !n.exclusions.is_empty())
    {
        answer.list(
            "contract_facts_not_used",
            Listing::new(notes.exclusions.iter().map(|e| clip(e, 240)).collect()),
        );
    }

    if !facts.withheld.is_empty() {
        answer.list(
            "model_facts_not_used",
            Listing::new(facts.withheld.iter().map(|e| clip(e, 280)).collect()).keep(1),
        );
    }
    answer.field("proof_outcome", outcome.proof_outcome.as_str());
    answer.field("admission", J::from(serde_json::json!(outcome.admission)));
    let mut assumptions: Vec<String> = Vec::new();
    for a in &result.assumptions {
        let a = clip(a, 140);
        if !assumptions.contains(&a) {
            assumptions.push(a);
        }
    }
    match result.status {
        EquivalenceStatus::Proven => {
            answer.field("verdict", "equivalent");
            equivalent(
                &mut answer,
                result,
                outcome.with_facts,
                mode.same_tie_breaking,
                needed,
                &facts,
                &left,
                &right,
                assumptions,
            );
            return Ok(answer);
        }
        EquivalenceStatus::NotEquivalent => {
            answer.field("verdict", "not_equivalent");
            match &result.counterexample {
                Some(example) => {
                    answer.summary = format!(
                        "Not equivalent: on a small database the left query returns {} row(s) and the right {}.",
                        example.left_rows.len(),
                        example.right_rows.len()
                    );
                    let mut tables = J::map();
                    let mut table_rows = J::map();
                    for (name, rows) in example.tables.iter().take(4) {
                        let shown: Vec<J> = rows
                            .iter()
                            .take(SHOWN_ROWS)
                            .map(|row| {
                                let mut out = J::map();
                                for (c, v) in row {
                                    out.insert(c, value(v));
                                }
                                out
                            })
                            .collect();
                        tables.insert(name, shown);
                    }
                    for (name, rows) in &example.tables {
                        table_rows.insert(name, rows.len());
                    }
                    let rows = |rows: &[Vec<kumosql_prover::Value>]| -> Vec<J> {
                        rows.iter()
                            .take(SHOWN_ROWS)
                            .map(|r| J::List(r.iter().map(value).collect()))
                            .collect()
                    };
                    answer.field(
                        "counterexample",
                        crate::obj! {
                            "tables" => tables,
                            "table_rows" => table_rows,
                            "left_returns" => rows(&example.left_rows),
                            "right_returns" => rows(&example.right_rows),
                        },
                    );
                    answer.field(
                        "note",
                        "the rows are made up by the prover, not data from your tables",
                    );
                }
                None => {
                    answer.summary = format!(
                        "Not equivalent: {}.",
                        clip(&result.reason, 200).trim_end_matches('.')
                    );
                }
            }
        }
        EquivalenceStatus::Unknown => {
            answer.field("verdict", "unknown");
            answer.summary = "Unknown: the prover could neither prove the queries equivalent nor find a difference.".into();
            answer.unknown(
                "whether the queries are equivalent",
                clip(&result.reason, 220),
            );
        }
    }
    let not_equivalent = result.status == EquivalenceStatus::NotEquivalent;
    if let Some(found) = &conditional {
        conditions(&mut answer, found, not_equivalent, &facts, &left, &right);
    } else if let Some(found) = &difference {
        let named = if found.sql.chars().count() <= 200 {
            found.sql.clone()
        } else {
            "the predicate under differs_only_when".to_string()
        };
        answer.summary = if found.exact {
            format!(
                "The same except on rows where {named}: they differ exactly there (verified). {}",
                answer.summary
            )
        } else {
            format!("Every difference is on rows where {named} (verified; they may also agree on some of those rows). {}", answer.summary)
        };
        // SQL: never clipped (see keep_sql_whole)
        answer.field(
            "differs_only_when",
            crate::obj! {
                "where" => found.sql.as_str(),
                "exact" => found.exact,
                "tables" => found.tables.iter().take(4).cloned().collect::<Vec<_>>(),
            },
        );
    }
    if conditional.is_none() {
        answer.list("assumptions", premises(assumptions));
        if !searches.is_empty() {
            let mut out = J::map();
            for (what, how) in &searches {
                out.insert(what, how.as_str());
            }
            answer.field("searched", out);
        }
    }
    verifier(&mut answer, outcome.verifier_sql.as_deref().unwrap_or(""));
    if conditional.is_some() {
        // its next step is to check the conditions
    } else if not_equivalent {
        if result.counterexample.is_some() {
            answer.next("The rows above are made-up values showing one difference; fix the rewrite where that case differs, then ask again.");
        } else {
            answer.next("Fix the difference the reason names, then ask again.");
        }
    } else if result.reason.to_lowercase().contains("parse") {
        answer.next("Fix the SQL so that it parses (one SELECT statement, written against the project's tables), then ask again.");
    } else {
        answer.next("This does not mean they differ. Simplify the rewrite in smaller steps, or compare the two result sets on real data.");
    }
    if searches
        .iter()
        .any(|(_, how)| how.starts_with("did not finish"))
    {
        answer.next(format!(
            "A follow-up search ran out of time: ask again with a larger time_limit (at most {MAX_SECONDS}) to let it finish."
        ));
    }
    Ok(answer)
}

/// Every declared fact on the tables the queries write, described: what a proof given the
/// project's facts may rest on.
fn offered(facts: &ProjectFacts, left: &str, right: &str) -> Vec<J> {
    let mut out: Vec<J> = Vec::new();
    for fact in offered_facts(&facts.schema, left, right) {
        let item = facts.describe(&fact);
        if !out.iter().any(|o| o.get("fact") == item.get("fact")) {
            out.push(item);
        }
    }
    out
}

/// An `equivalent` answer; one that rests on declared facts names the facts the proof needs.
#[allow(clippy::too_many_arguments)]
fn equivalent(
    answer: &mut Answer,
    result: &EquivalenceResult,
    with_facts: bool,
    same_tie_breaking: bool,
    needed: (Option<Needed>, String),
    facts: &ProjectFacts,
    left: &str,
    right: &str,
    mut assumptions: Vec<String>,
) {
    answer.field(
        "proof",
        match (with_facts, same_tie_breaking) {
            (true, true) => "given declared project facts and same_tie_breaking",
            (true, false) => "given declared project facts",
            (false, true) => "given same_tie_breaking",
            (false, false) => "unconditional",
        },
    );
    answer.field(
        "how",
        clip(
            result.proof_method.as_deref().unwrap_or(&result.reason),
            160,
        ),
    );
    let mut rests: Vec<J> = Vec::new();
    if !with_facts {
        answer.summary = if same_tie_breaking {
            "Equivalent assuming both queries break ordering ties the same way."
        } else {
            "Equivalent (proven)."
        }
        .into();
    } else {
        match needed {
            (Some(found), how) if how == "done" && found.status == "proven" => {
                rests = found.needed.iter().map(|f| facts.describe(f)).collect();
                if rests.is_empty() {
                    answer.summary = "Equivalent (proven, given the project's declared columns; it needs no declared key or NOT NULL fact).".into();
                } else {
                    let listed: Vec<String> = rests
                        .iter()
                        .map(|item| {
                            format!(
                                "{} ({}, {})",
                                item.get("fact").and_then(J::as_str).unwrap_or(""),
                                clip(item.get("from").and_then(J::as_str).unwrap_or(""), 60),
                                item.get("status").and_then(J::as_str).unwrap_or("")
                            )
                        })
                        .collect();
                    let one = rests.len() == 1;
                    answer.summary = clip(
                        &format!(
                            "Equivalent, given {} declared fact{}: safe only while {}: {}.",
                            rests.len(),
                            if one { "" } else { "s" },
                            if one { "it holds" } else { "they hold" },
                            listed.join("; ")
                        ),
                        400,
                    );
                    let mut notes: Vec<&str> = rests
                        .iter()
                        .filter_map(|item| {
                            item.get("status").and_then(J::as_str).and_then(status_note)
                        })
                        .collect();
                    notes.sort();
                    notes.dedup();
                    if !notes.is_empty() {
                        answer.field("status_note", notes.join("; "));
                    }
                    answer.count("proofs_run", found.proofs_run);
                    if !assumptions.iter().any(|a| a == DECLARED_FACTS_NOTE) {
                        assumptions.push(clip(DECLARED_FACTS_NOTE, 140));
                    }
                }
            }
            (found, how) => {
                answer.summary = "Equivalent (proven, given the project's declared columns, keys and NOT NULL columns).".into();
                let may = offered(facts, left, right);
                let reason = match (how.as_str(), &found) {
                    ("no_time", _) => "the proof used the time limit, so the search did not start".to_string(),
                    ("done", Some(n)) if n.status == "timeout" => {
                        "the search did not finish in the time limit".to_string()
                    }
                    ("done", _) => "the facts could not be narrowed down (the proof did not go through with the queried tables' facts alone)".to_string(),
                    (other, _) => searched(other, false),
                };
                let tail = if may.is_empty() {
                    ""
                } else {
                    "; it may rest on any fact under may_rest_on"
                };
                if !may.is_empty() {
                    answer.list("may_rest_on", Listing::new(may).keep(1));
                }
                answer.unknown(
                    "which declared facts the proof needs",
                    format!("{reason}{tail}"),
                );
            }
        }
    }
    answer.list("assumptions", premises(assumptions));
    contract_assumptions(answer, facts);
    let unchecked = rests.iter().any(|item| {
        item.get("status")
            .and_then(J::as_str)
            .is_some_and(needs_check)
    });
    if !rests.is_empty() {
        answer.list("rests_on", Listing::new(rests).keep(1));
    }
    if unchecked {
        answer.next("Run the check query of each fact not checked by a query: 0 means it holds today. If a fact can stop holding, the rewrite can stop being equivalent.");
    }
    answer.next("Equivalence covers the rows only: confirm column types and names with check_query dry_run=true project=... before replacing the original.");
}

/// The conditional verdict: equivalent only if every condition holds. The verdict field keeps
/// the plain verdict. The proof also assumed the project's declared facts on the queried tables
/// (a declared fact is never a condition), so they are listed with where each came from.
fn conditions(
    answer: &mut Answer,
    found: &Conditional,
    not_equivalent: bool,
    facts: &ProjectFacts,
    left: &str,
    right: &str,
) {
    let count = found.conditions.len();
    let one = count == 1;
    let without = if not_equivalent {
        "they differ (the database below breaks one)"
    } else {
        "not proven either way"
    };
    let declared = offered(facts, left, right);
    let also = if declared.is_empty() {
        String::new()
    } else {
        format!(
            " The proof also assumes {} declared fact{} (assumes_declared).",
            declared.len(),
            if declared.len() > 1 { "s" } else { "" }
        )
    };
    let plain = if not_equivalent {
        format!(" {}", answer.summary)
    } else {
        String::new()
    };
    answer.summary = format!(
        "{}{also}{plain}",
        clip(
            &format!(
                "Equivalent only if {} ({}); without {}, {without}.",
                found.when,
                if one {
                    "not checked".to_string()
                } else {
                    format!("{count} conditions, none checked")
                },
                if one { "it" } else { "them" }
            ),
            400
        )
    );
    // proven under the conditions; verdict is the answer without them
    answer.field("if_conditions_hold", "equivalent");
    let items: Vec<J> = found
        .conditions
        .iter()
        .map(|(text, check)| {
            let mut item = crate::obj! {"condition" => text.as_str(), "status" => NOT_CHECKED};
            if check.is_empty() {
                item.insert(
                    "no_check",
                    "no query can check it: it is about how the queries are run, not the data",
                );
            } else {
                item.insert("check", check.as_str());
            }
            item
        })
        .collect();
    answer.list("conditions", Listing::new(items).keep(1));
    let any_declared = !declared.is_empty();
    if any_declared {
        answer.list("assumes_declared", Listing::new(declared));
    }
    // the prover's reason repeats the conditions; what it adds, if anything, is a caveat
    let caveat = caveat(&found.how, &found.when);
    if !caveat.is_empty() {
        answer.field("prover_note", clip(&caveat, 160));
    }
    let mut assumptions: Vec<String> = Vec::new();
    for a in found
        .assumptions
        .iter()
        .map(String::as_str)
        .chain(any_declared.then_some(DECLARED_FACTS_NOTE))
    {
        let a = clip(a, 140);
        if !assumptions.contains(&a) {
            assumptions.push(a);
        }
    }
    answer.list("assumptions", premises(assumptions));
    contract_assumptions(answer, facts);
    answer.next("Run each check on the warehouse (0 violations: it holds today). To rely on it, declare it (assertions: uniqueKey or nonNull) and ask again.");
}

/// The assumptions a verdict rests on. Never cut silently: when the answer has no room for all
/// of them it says so (`incomplete`), so a proof is never read as resting on fewer.
fn premises(assumptions: Vec<String>) -> Listing {
    Listing::new(assumptions).must_show("the assumptions the verdict rests on")
}

/// What the standalone contracts that fed the proof still assume, in the bridge's own words
/// ([`kumosql_contracts::ProverBridge::notes`]): a declared fact nobody verified, the fact a
/// derived one rests on, a claim the caller authorized. They are listed whole (the general
/// `assumptions` list is shortened) and never cut silently: when the answer has no room for all
/// of them it says so (`incomplete`), so that a proof is never read as more settled than the
/// contracts behind it.
fn contract_assumptions(answer: &mut Answer, facts: &ProjectFacts) {
    if let Some(notes) = facts
        .contracts
        .as_ref()
        .filter(|n| !n.assumptions.is_empty())
    {
        // whole and unclipped: a proof must not lose one of the assumptions it rests on, and when
        // the answer is too small for them it says so (`incomplete`, see `Listing::must_show`)
        let lines: Vec<String> = notes.assumptions.clone();
        answer.list(
            "contract_assumptions",
            Listing::new(lines).must_show("the contracts the proof rests on"),
        );
    }
}

/// What a conditional proof's reason says beyond the conditions themselves ("the search for fewer
/// conditions ran out of time"), or nothing.
fn caveat(how: &str, when: &str) -> String {
    let mut text = how.trim();
    text = text
        .strip_prefix("not proven unconditionally;")
        .unwrap_or(text)
        .trim();
    text = text.strip_suffix("(see conditions)").unwrap_or(text).trim();
    if text.starts_with("equivalent on every database meeting") {
        text = text
            .find("condition(s)")
            .map(|i| &text[i + "condition(s)".len()..])
            .unwrap_or("");
    }
    text = text
        .trim_start_matches([' ', ';'])
        .strip_prefix("equivalent whenever:")
        .unwrap_or(text)
        .trim();
    text = text.strip_prefix(when).unwrap_or(text);
    text.trim_matches([' ', ';', '(', ')']).to_string()
}

/// The bag-comparison query, as a one-item list. It is the first thing the size bound cuts, and
/// the bound then says which `max_bytes` shows everything; a query too long for any answer is not
/// shown, and the answer says so.
fn verifier(answer: &mut Answer, sql: &str) {
    if sql.is_empty() {
        return;
    }
    if J::from(sql).size() > MAX_BYTES / 2 {
        answer.field(
            "verifier_not_shown",
            format!(
                "{} characters, longer than an answer holds; kumosql difference LEFT RIGHT prints it as verifier_sql",
                crate::warehouse::thousands(sql.chars().count() as u64)
            ),
        );
        return;
    }
    answer.list(
        "verifier",
        Listing::new(vec![crate::obj! {
            "sql" => sql,
            "returns" => "equivalent = true when both return the same rows (as bags) on the data it runs on: evidence, not a proof",
        }]),
    );
}

#[cfg(test)]
mod premise_tests {
    use super::*;

    #[test]
    fn every_assumption_of_a_verdict_is_listed() {
        let all: Vec<String> = (0..9).map(|i| format!("assumption {i}")).collect();
        let listing = premises(all.clone());
        assert_eq!(listing.items.len(), all.len());
        assert_eq!(listing.total, all.len());
        assert_eq!(listing.keep, all.len());
        assert!(listing.must_show.is_some());
    }
}
