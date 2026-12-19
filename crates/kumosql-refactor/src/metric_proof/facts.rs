//! The facts a metric proof may use: what the project declares and its assertions state, in the
//! forms the prover (schema) and the vacuity check (predicate facts) read.
//!
//! Only declared and admitted facts take part: NOT NULL columns and unique keys of declarations,
//! models and assertions, and the facts Dataform assertions state when they pass (accepted values
//! and other row conditions), admitted under the contractual policy exactly as `prove` does.
//! Nothing is read from data.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::assertion_facts::{mine_pipeline, MiningReport};
use kumosql_contracts::{ApplyReport, Contract, ContractSet, ProverBridge};
use kumosql_facts::{AdmissionContext, FactId, SelectionPolicy};
use kumosql_pipeline::table_profile::meaning_tree;
use kumosql_pipeline::{sqlutil, Pipeline};
use kumosql_prover::logic::{PredicateFacts, RowAxiom};
use kumosql_prover::ProverSchema;
use kumosql_sql::ast::{Expr, Literal};

use super::types::UsedFact;
use crate::pipeline_equivalence::prover_schema_checked;

/// The project's facts, ready for a proof.
pub(crate) struct ProofFacts {
    /// What the project declares (keys, NOT NULL, types), before the contracts.
    pub schema: ProverSchema,
    /// `schema` with the admitted assertion facts written into it: what the prover and the
    /// counterexample search read.
    pub applied_schema: ProverSchema,
    pub bridge: ProverBridge,
    pub applied: ApplyReport,
    /// Fact id to the places it is asserted, for the listing of facts a verdict used.
    origins: BTreeMap<FactId, Vec<String>>,
    /// Facts of the project left out, with the reason.
    pub withheld: Vec<String>,
}

impl ProofFacts {
    pub fn of(pipeline: &Pipeline) -> ProofFacts {
        let (schema, config) = prover_schema_checked(pipeline, None);
        let report: MiningReport = mine_pipeline(pipeline);
        let mut set = ContractSet::named("assertion");
        let mut origins: BTreeMap<FactId, Vec<String>> = BTreeMap::new();
        let mut withheld = config.withheld;
        for mined in &report.mined {
            // A computed `disabled` cannot establish that an assertion runs.
            let mut contract = Contract::asserted(mined.fact.clone());
            if !mined.status.is_enabled() {
                contract = contract.disabled();
            }
            if set.add(contract).is_err() {
                withheld.push(format!(
                    "an assertion fact of {} could not be represented and was not used",
                    mined.origin.model
                ));
                continue;
            }
            let places = origins.entry(mined.id.clone()).or_default();
            let label = mined.origin.label();
            if !places.contains(&label) {
                places.push(label);
            }
        }
        for places in origins.values_mut() {
            places.sort();
        }
        let bridge = ProverBridge::from_contracts(
            &set,
            SelectionPolicy::contractual(),
            &AdmissionContext::new(),
        );
        let mut applied_schema = schema.clone();
        let applied = bridge.apply(&mut applied_schema);
        let notes = bridge.notes(&applied);
        withheld.extend(notes.exclusions.iter().cloned());
        withheld.sort();
        withheld.dedup();
        ProofFacts {
            schema,
            applied_schema,
            bridge,
            applied,
            origins,
            withheld,
        }
    }

    /// The facts a proof listed among its premises, each with where it is declared.
    pub fn used(&self, assumptions: &[String]) -> Vec<UsedFact> {
        let mut out = Vec::new();
        for line in assumptions {
            let sources = self.applied.sources_of(line);
            let mut origins: Vec<String> = sources
                .iter()
                .flat_map(|a| self.origins.get(&a.fact).cloned().unwrap_or_default())
                .collect();
            origins.sort();
            origins.dedup();
            if origins.is_empty() && !is_declared_premise(line) {
                continue;
            }
            if origins.is_empty() {
                origins.push("the project's declarations and schema".into());
            }
            out.push(UsedFact {
                statement: line.clone(),
                origins,
            });
        }
        out.sort_by(|a, b| a.statement.cmp(&b.statement));
        out.dedup();
        out
    }
}

/// A premise line that states a declared fact (as opposed to a modeling assumption).
fn is_declared_premise(line: &str) -> bool {
    line.ends_with("(declared)")
        || line.ends_with("(declared key)")
        || line.contains("(declared ")
        || line.contains(" is NOT NULL")
        || line.contains("is unique in")
}

// ------------------------------------------------------------------------------ predicate facts

/// One fact the vacuity check may use.
#[derive(Debug, Clone)]
enum Item {
    /// A source column that is never NULL.
    NotNull { token: String },
    /// A row condition of a source table.
    Axiom {
        statement: String,
        scope: Option<Expr>,
        predicate: Expr,
        unknown_permitted: bool,
    },
}

/// The facts as items, and what the predicates are written over. Tokens are the meaning texts of
/// source columns (`col:proj.raw.orders.status`); each gets one placeholder column shared by every
/// predicate and every row condition.
pub(crate) struct PredicateWorld {
    tokens: BTreeMap<String, usize>,
    items: Vec<Item>,
    integer: BTreeSet<String>,
    exact: BTreeSet<String>,
}

fn placeholder(index: usize) -> String {
    format!("__kumo_p{index}")
}

impl PredicateWorld {
    pub fn new(facts: &ProofFacts) -> PredicateWorld {
        let mut world = PredicateWorld {
            tokens: BTreeMap::new(),
            items: Vec::new(),
            integer: BTreeSet::new(),
            exact: BTreeSet::new(),
        };
        for (table, schema) in &facts.applied_schema.tables {
            for column in &schema.not_null {
                world.items.push(Item::NotNull {
                    token: token(table, column),
                });
            }
            for (column, declared) in &schema.types {
                let t = token(table, column);
                match kumosql_prover::schema::base_type(declared).as_str() {
                    "INT64" => {
                        world.integer.insert(t.clone());
                        world.exact.insert(t);
                    }
                    "NUMERIC" | "BIGNUMERIC" => {
                        world.exact.insert(t);
                    }
                    _ => {}
                }
            }
            for condition in &schema.row_conditions {
                let Some(predicate) = world.bare_condition(table, &condition.predicate) else {
                    continue;
                };
                let scope = match &condition.scope {
                    Some(text) => match world.bare_condition(table, text) {
                        Some(expr) => Some(expr),
                        None => continue,
                    },
                    None => None,
                };
                world.items.push(Item::Axiom {
                    statement: condition.describe(table),
                    scope,
                    predicate,
                    unknown_permitted: condition.unknown_permitted,
                });
            }
        }
        world.items.sort_by_key(item_text);
        world.items.dedup_by(|a, b| item_text(a) == item_text(b));
        world
    }

    fn slot(&mut self, token: String) -> usize {
        let next = self.tokens.len();
        *self.tokens.entry(token).or_insert(next)
    }

    /// A condition written over bare columns of `table`, as an expression over placeholders.
    fn bare_condition(&mut self, table: &str, text: &str) -> Option<Expr> {
        let mut expr = kumosql_sql::parse_expr(text).ok()?;
        let mut slots: Vec<(String, usize)> = Vec::new();
        let mut unsupported = false;
        sqlutil::transform_bottom_up(&mut expr, &mut |e| match e {
            Expr::Identifier(id) => {
                let name = id.value.clone();
                if !name.starts_with("__kumo_p") {
                    slots.push((token(table, &name), slots.len()));
                    id.value = format!("__kumo_pending{}", slots.len() - 1);
                }
            }
            Expr::CompoundIdentifier(_) => unsupported = true,
            _ => {}
        });
        if unsupported {
            return None;
        }
        let resolved: Vec<usize> = slots.iter().map(|(t, _)| self.slot(t.clone())).collect();
        sqlutil::transform_bottom_up(&mut expr, &mut |e| {
            if let Expr::Identifier(id) = e {
                if let Some(i) = id
                    .value
                    .strip_prefix("__kumo_pending")
                    .and_then(|i| i.parse::<usize>().ok())
                {
                    id.value = placeholder(resolved[i]);
                    id.quoted = false;
                }
            }
        });
        Some(expr)
    }

    /// A predicate of a metric definition (meaning text over `col:` tokens) as an expression over
    /// the same placeholders. `None` for text that is not a parseable condition.
    pub fn parse(&mut self, text: &str) -> Option<Expr> {
        if text.starts_with("const:") || text.starts_with("opaque:") {
            return None;
        }
        let (mut tree, local) = meaning_tree(text)?;
        let global: Vec<usize> = local.iter().map(|t| self.slot(t.clone())).collect();
        sqlutil::transform_bottom_up(&mut tree, &mut |e| {
            if let Expr::Identifier(id) = e {
                if let Some(i) = id
                    .value
                    .strip_prefix("__kumo_m")
                    .and_then(|i| i.parse::<usize>().ok())
                {
                    if let Some(g) = global.get(i) {
                        id.value = placeholder(*g);
                        id.quoted = false;
                    }
                }
            }
        });
        Some(tree)
    }

    /// The item that says a source column (`col:...`) is never NULL.
    pub fn not_null_item(&self, token: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|i| matches!(i, Item::NotNull { token: t } if t == token))
    }

    /// The prover's facts with only the `chosen` items (indexes into the item list).
    pub fn facts(&self, chosen: &[usize]) -> PredicateFacts {
        let mut facts = PredicateFacts::default();
        // The prover reads `col = 'word'` (a lowercase ASCII word) as a label distinct from every
        // other word only when a row premise is present; one that says nothing (TRUE for every
        // row, about no column) switches that reading on without assuming anything.
        facts.row_axioms.push(RowAxiom {
            label: None,
            scope: None,
            predicate: Expr::Literal(Literal::Bool(true)),
            unknown_permitted: false,
            present_when: None,
        });
        for (token, index) in &self.tokens {
            let name = placeholder(*index);
            if self.integer.contains(token) {
                facts.integer.insert(name.clone());
                facts.exact.insert(name.clone());
            }
            if self.exact.contains(token) {
                facts.exact.insert(name);
            }
        }
        for index in chosen {
            match &self.items[*index] {
                Item::NotNull { token } => {
                    if let Some(i) = self.tokens.get(token) {
                        facts.not_null.insert(placeholder(*i));
                    }
                }
                Item::Axiom {
                    statement,
                    scope,
                    predicate,
                    unknown_permitted,
                } => facts.row_axioms.push(RowAxiom {
                    label: Some(statement.clone()),
                    scope: scope.clone(),
                    predicate: predicate.clone(),
                    unknown_permitted: *unknown_permitted,
                    present_when: None,
                }),
            }
        }
        facts
    }

    /// The smallest set of items (found by dropping each in turn) for which `holds` still holds,
    /// or `None` when it does not hold even with every item.
    pub fn needed(&self, holds: &dyn Fn(&PredicateFacts) -> bool) -> Option<Vec<usize>> {
        if holds(&self.facts(&[])) {
            return Some(Vec::new());
        }
        let mut chosen: Vec<usize> = (0..self.items.len()).collect();
        if !holds(&self.facts(&chosen)) {
            return None;
        }
        let mut at = 0;
        while at < chosen.len() {
            let mut without = chosen.clone();
            without.remove(at);
            if holds(&self.facts(&without)) {
                chosen = without;
            } else {
                at += 1;
            }
        }
        Some(chosen)
    }

    /// The chosen items as the facts a verdict listed, with where each is declared.
    pub fn used(&self, facts: &ProofFacts, chosen: &[usize]) -> Vec<UsedFact> {
        let mut out: Vec<UsedFact> = chosen
            .iter()
            .map(|i| {
                let statement = item_text(&self.items[*i]);
                let mut origins: Vec<String> = facts
                    .applied
                    .sources_of(&statement)
                    .iter()
                    .flat_map(|a| facts.origins.get(&a.fact).cloned().unwrap_or_default())
                    .collect();
                origins.sort();
                origins.dedup();
                if origins.is_empty() {
                    origins.push("the project's declarations and schema".into());
                }
                UsedFact { statement, origins }
            })
            .collect();
        out.sort_by(|a, b| a.statement.cmp(&b.statement));
        out
    }
}

fn item_text(item: &Item) -> String {
    match item {
        Item::NotNull { token } => {
            let name = token.strip_prefix("col:").unwrap_or(token);
            let (table, column) = name.rsplit_once('.').unwrap_or(("", name));
            format!("{table}.{column} is NOT NULL (declared)")
        }
        Item::Axiom { statement, .. } => statement.clone(),
    }
}

/// The meaning token of a column of a table.
pub(crate) fn token(table: &str, column: &str) -> String {
    format!("col:{}.{}", table.to_lowercase(), column.to_lowercase())
}
