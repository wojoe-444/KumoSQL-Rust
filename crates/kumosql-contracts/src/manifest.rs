//! The standalone contract manifest: a versioned JSON or YAML document and the Rust builders that fill
//! the same [`ContractSet`].
//!
//! A manifest lists **contracts**. Each contract is one fact (see `kumosql-facts`) plus what the
//! manifest *claims* about it: who states it, whether the warehouse enforces it, an expiry, and
//! optionally recorded verification runs. Loading never reads a file, a clock or the network:
//! the caller passes the text.
//!
//! # Claims are not evidence
//!
//! A manifest vouches for itself, so what it says about enforcement and passing checks is kept
//! as a **claim** (readable as [`Contract::enforcement`] and [`Contract::observations`]) and does
//! **not** reach admission by default. A claimed `enforced` becomes `none` and a `passed`
//! observation is left out of the evidence, so a contract that says it is enforced or verified is
//! admitted exactly like any other declaration: as an assumption under the contractual policy,
//! and not at all under the strict one. Failed and inconclusive observations are always kept
//! (they can only withhold a fact). The calling program promotes claims with an
//! [`Authorization`] through [`ContractSet::authorize`]; the outcome of every claim is in
//! [`ContractSet::claims`]. See [`crate::authorization`].
//!
//! ```json
//! {
//!   "schema": "kumosql/contracts/v1",
//!   "contracts": [
//!     { "id": "orders_pk", "origin": "declared",
//!       "fact": { "kind": "unique", "relation": "sales.orders", "columns": ["order_id"] } },
//!     { "id": "orders_customer",
//!       "fact": { "kind": "inclusion",
//!                 "child":  { "relation": "sales.orders",    "columns": ["customer_id"] },
//!                 "parent": { "relation": "sales.customers", "columns": ["customer_id"] } } }
//!   ]
//! }
//! ```
//!
//! # Format `kumosql/contracts/v1`
//!
//! Top level (every key but `contracts` optional): `schema` (must be `kumosql/contracts/v1`
//! when present), `contracts` (array).
//!
//! A **contract**: `fact` (required) and optional `id` (evidence label, unique; default
//! `<source>#<index>`), `origin` (`declared` default, `asserted`, `warehouse`, `hypothesis`),
//! `enforcement` (`none` default, `detective`, `enforced`; `enforced` only with origin
//! `warehouse`, and a claim until authorized), `disabled` (default `false`), `expires_at` (Unix
//! seconds) and `observations`.
//!
//! An **observation**: `result` (`passed`, `failed`, `inconclusive`), `observed_at` (Unix
//! seconds), and optional `snapshot`, `population` (`unknown` default, `empty`, `non_empty`) and
//! `checked` (the id of the fact the run actually checked, `fact1:` and 32 hex digits, see
//! [`ContractSet::fact_id`]). An observation that checked a different fact or scope never
//! verifies this one, and one that does not say what it checked, or over which population,
//! never verifies anything: a pass that omits `checked` is not read as a pass of this fact, so
//! editing the fact later cannot leave a stale pass behind. A **failed** observation without
//! `checked` is read as a failure of this fact.
//!
//! A **fact** is an object with `kind`:
//!
//! | `kind` | fields (`where` is a predicate, default always true) |
//! | --- | --- |
//! | `unique` | `relation`, `columns`, `where`, `matching` (`null_safe` default, `sql`) |
//! | `not_null` | `relation`, `column`, `where` |
//! | `inclusion` | `child` and `parent` (each `relation`, `columns`, `where`), `matching` (`sql` default, `null_safe`), `multiplicity` (`set` default, `bag`) |
//! | `functional_dependency` | `relation`, `determinant`, `dependent`, `where`, `determinant_matching` (`null_safe` default, `sql`) |
//! | `row_predicate` | `relation`, `predicate`, `where`, `unknown` (`violates` default, `permitted`) |
//! | `column_agreement` | `source` and `reference` (each `relation`, `keys`, `columns`, `where`), `key_matching` (`sql` default, `null_safe`) |
//! | `custom` | `name` (`vendor/kind`), `scopes` (array of `relation`, `where`), `parameters` |
//!
//! A **predicate** is the JSON form of `kumosql_facts::Predicate`, for example
//! `{"op":"compare","cmp":"eq","left":{"term":"column","name":"status"},"right":{"term":"value","value":{"type":"str","value":"active"}}}`.
//!
//! The reader is strict: an unknown key, a wrong type, an unknown enum word, a duplicate id, a
//! different `schema` or a predicate that does not read back exactly as written is an error that
//! names the place (`contracts[2].fact.parent.columns`). Nothing is skipped silently and the
//! error text never repeats a literal value from the file.
//!
//! Columns are normalized by the fact builders (sorted, de-duplicated) so `to_json` writes the
//! normalized form; a manifest read back equals the set that wrote it.
//!
//! # Unsupported in v1
//!
//! Derivations between facts (every contract is given), several evidence records for one
//! contract (write two contracts with the same fact), value types beyond `NULL`, `BOOL`,
//! `INT64`, `STRING`, and TOML. Evidence in a manifest is the author's statement: a manifest
//! that records a passing observation says so on its own authority, which is why it stays a
//! claim until the caller authorizes it.

use crate::authorization::{
    Authorization, AuthorizationError, ClaimKind, ClaimMask, ClaimNote, ClaimOutcome, Target,
};
use kumosql_facts::{
    Enforcement, Evidence, EvidenceError, EvidenceTable, Fact, FactError, FactGraph, FactId,
    GraphError, InclusionMultiplicity, Matching, Observation, ObservationResult, Origin,
    Population, Predicate, Scope, SnapshotId, Timestamp, UnknownHandling, MAX_LABEL_BYTES,
};
use serde_json::{json, Map, Value};

/// The `schema` value of the manifest format.
pub const MANIFEST_SCHEMA: &str = "kumosql/contracts/v1";
/// Most contracts one set holds.
pub const MAX_CONTRACTS: usize = 20_000;
/// Longest manifest text accepted, in bytes.
pub const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
/// Longest part of a parser message kept in an error.
const MAX_MESSAGE: usize = 200;

/// Why a manifest or a contract was refused: where, and what is wrong. The message names
/// structure (keys, kinds, indexes), never a literal value of the file.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{path}: {message}")]
pub struct ManifestError {
    /// The place in the manifest, such as `contracts[2].fact.columns` (`$` is the whole text).
    pub path: String,
    /// What is wrong.
    pub message: String,
}

impl ManifestError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

/// One fact and what is claimed about it.
///
/// `origin`, `enforcement` and `observations` are the claims as written. Whether they become
/// evidence is decided by the set's [`Authorization`], not by the contract:
/// `Contract::warehouse_enforced(fact)` states "the warehouse enforces this", and admission
/// believes that only if the caller authorizes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contract {
    /// The evidence label, unique within a set. Assigned by [`ContractSet::add`] when `None`.
    pub label: Option<String>,
    /// The fact (normalized).
    pub fact: Fact,
    /// Who states it.
    pub origin: Origin,
    /// How it is kept true, as claimed. `Enforced` is a claim until authorized.
    pub enforcement: Enforcement,
    /// A disabled contract is ignored by admission and says so.
    pub disabled: bool,
    /// The contract is no longer trusted at or after this time.
    pub expires_at: Option<Timestamp>,
    /// Recorded verification runs, as claimed. Passing ones are claims until authorized. An
    /// observation read from a manifest that omitted `checked` carries a marker that matches no
    /// fact, so it never verifies anything.
    pub observations: Vec<Observation>,
}

impl Contract {
    fn new(fact: Fact, origin: Origin, enforcement: Enforcement) -> Self {
        Self {
            label: None,
            fact,
            origin,
            enforcement,
            disabled: false,
            expires_at: None,
            observations: Vec::new(),
        }
    }

    /// A declared contract: stated by a person, enforced and checked by nothing yet.
    pub fn declared(fact: Fact) -> Self {
        Self::new(fact, Origin::Declared, Enforcement::None)
    }

    /// A contract a pipeline assertion states (detective).
    pub fn asserted(fact: Fact) -> Self {
        Self::new(fact, Origin::Asserted, Enforcement::Detective)
    }

    /// Warehouse metadata the warehouse is claimed to enforce (for example a `REQUIRED` column).
    /// The claim reaches admission as enforcement only through [`ContractSet::authorize`] with
    /// [`Authorization::trust_enforcement`].
    pub fn warehouse_enforced(fact: Fact) -> Self {
        Self::new(fact, Origin::Warehouse, Enforcement::Enforced)
    }

    /// A suggestion. It never reaches a proof outside the exploratory policy.
    pub fn hypothesis(fact: Fact) -> Self {
        Self::new(fact, Origin::Hypothesis, Enforcement::None)
    }

    /// Names the contract (the evidence label).
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets the expiry.
    #[must_use]
    pub fn expiring_at(mut self, at: Timestamp) -> Self {
        self.expires_at = Some(at);
        self
    }

    /// Switches the contract off.
    #[must_use]
    pub fn disabled(mut self) -> Self {
        self.disabled = true;
        self
    }

    /// Records a verification run. Build it with `Observation::passed(contract.fact.id(), ..)`
    /// to check this very fact; any other id is a check of something else and never verifies it.
    /// A passing run counts as evidence only when the caller authorizes it
    /// ([`Authorization::trust_observations`]) and it states `Population::NonEmpty`.
    #[must_use]
    pub fn observed(mut self, observation: Observation) -> Self {
        self.observations.push(observation);
        self
    }

    /// The evidence admission may see for this contract: its claims, vetted by `auth`. Every
    /// claim that is not evidence is reported in `notes`.
    fn vetted_evidence(
        &self,
        label: &str,
        auth: &Authorization,
        mask: ClaimMask<'_>,
        notes: &mut Vec<ClaimNote>,
    ) -> Evidence {
        let own = self.fact.id();
        let mut note = |claim: ClaimKind, outcome: ClaimOutcome| {
            notes.push(ClaimNote {
                label: label.to_owned(),
                fact: own.clone(),
                claim,
                outcome,
            });
        };
        let enforcement = if self.enforcement == Enforcement::Enforced {
            if auth.enforcement_trusted(label, &own) {
                note(ClaimKind::Enforcement, ClaimOutcome::Authorized);
                if mask.keeps(label, ClaimKind::Enforcement) {
                    Enforcement::Enforced
                } else {
                    Enforcement::None
                }
            } else {
                note(ClaimKind::Enforcement, ClaimOutcome::NotAuthorized);
                Enforcement::None
            }
        } else {
            self.enforcement
        };
        let as_of = auth.observations_as_of(label, &own);
        let mut observations = Vec::new();
        for (index, o) in self.observations.iter().enumerate() {
            let stated = !is_unstated(&o.checked);
            match o.result {
                ObservationResult::Passed => {
                    let outcome = match as_of {
                        None => ClaimOutcome::NotAuthorized,
                        Some(_) if !stated => ClaimOutcome::CheckedNotStated,
                        Some(_) if o.population == Population::Unknown => {
                            ClaimOutcome::PopulationNotStated
                        }
                        Some(at) if o.observed_at > at => ClaimOutcome::DatedAfterAuthorization,
                        Some(_) => ClaimOutcome::Authorized,
                    };
                    let kind = ClaimKind::PassingObservation {
                        index,
                        observed_at: o.observed_at,
                    };
                    note(kind, outcome);
                    if outcome.accepted() && mask.keeps(label, kind) {
                        observations.push(o.clone());
                    }
                }
                // A failure or an unfinished check can only withhold the fact, so it needs no
                // authorization; one that does not say what it checked counts against this fact.
                ObservationResult::Failed | ObservationResult::Inconclusive => {
                    let mut o = o.clone();
                    if !stated {
                        o.checked = own.clone();
                    }
                    observations.push(o);
                }
            }
        }
        let mut e = match self.origin {
            Origin::Declared => Evidence::declared(label),
            Origin::Asserted => Evidence::asserted(label),
            Origin::Warehouse => Evidence::warehouse_informational(label),
            Origin::Hypothesis => Evidence::hypothesis(label),
        }
        .with_enforcement(enforcement);
        e.disabled = self.disabled;
        e.expires_at = self.expires_at;
        e.observations = observations;
        e
    }
}

/// The `checked` of an observation that did not say what it checked. It matches no fact id, so
/// it can never verify anything.
const UNSTATED_CHECK: &str = "unstated";

fn unstated() -> FactId {
    FactId::new(UNSTATED_CHECK)
}

fn is_unstated(id: &FactId) -> bool {
    id.as_str() == UNSTATED_CHECK
}

/// Why a contract could not be added.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    /// The label is already used by another contract of the set.
    #[error("contract label `{0}` is used twice")]
    DuplicateLabel(String),
    /// The label is empty, too long or has control characters.
    #[error("contract label is empty, longer than {MAX_LABEL_BYTES} bytes or contains control characters")]
    BadLabel,
    /// Only warehouse metadata can state enforcement.
    #[error("enforcement `enforced` needs origin `warehouse`: a person or a pipeline assertion cannot make the warehouse enforce a fact")]
    EnforcementWithoutWarehouse,
    /// The fact is ill-formed.
    #[error("{0}")]
    Fact(#[from] FactError),
    /// The set already holds [`MAX_CONTRACTS`] contracts.
    #[error("a contract set holds at most {MAX_CONTRACTS} contracts")]
    TooMany,
    /// The graph refused the fact.
    #[error("{0}")]
    Graph(#[from] GraphError),
    /// The evidence table refused the label.
    #[error("{0}")]
    Evidence(#[from] EvidenceError),
}

/// Contracts, loaded into the shared representation: every fact is given in [`FactGraph`] and
/// its origin, expiry and the claims that count as evidence are records in an
/// [`EvidenceTable`]. Hand both to [`kumosql_facts::admit`] (or use
/// [`crate::ProverBridge::from_contracts`]) with a policy.
///
/// The table holds what the set's [`Authorization`] lets through (nothing, by default): a
/// manifest's own statements of enforcement and success stay claims, listed by
/// [`claims`](Self::claims). See the [module documentation](self).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContractSet {
    source: String,
    contracts: Vec<Contract>,
    labels: std::collections::BTreeSet<String>,
    graph: FactGraph,
    evidence: EvidenceTable,
    authorization: Authorization,
    claims: Vec<ClaimNote>,
}

impl ContractSet {
    /// An empty set whose generated labels read `contracts#<index>`.
    pub fn new() -> Self {
        Self::named("contracts")
    }

    /// An empty set whose generated labels read `<source>#<index>`. Use a file name; labels are
    /// echoed in explanations, so never put data or credentials in it.
    pub fn named(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            ..Self::default()
        }
    }

    /// Adds a contract and returns its (possibly generated) label.
    ///
    /// The contract is vetted by the authorization **already in force**: [`Target::All`] and a
    /// [`Target::Fact`] for its fact cover it at once, so a duplicate of an authorized fact
    /// (under another label) or any contract added to a set authorized with `All` inherits the
    /// grant. Authorize after the last `add`, and pin facts rather than using `All`, when the set
    /// is built from more than one source.
    ///
    /// # Errors
    /// [`ContractError`]: a duplicate or malformed label, `enforced` without origin
    /// `warehouse`, an ill-formed fact, or a full set.
    pub fn add(&mut self, mut contract: Contract) -> Result<String, ContractError> {
        if self.contracts.len() >= MAX_CONTRACTS {
            return Err(ContractError::TooMany);
        }
        contract.fact.validate()?;
        contract.fact = contract.fact.normalized();
        if contract.enforcement == Enforcement::Enforced && contract.origin != Origin::Warehouse {
            return Err(ContractError::EnforcementWithoutWarehouse);
        }
        let label = match contract.label.clone() {
            Some(label) => {
                if label.is_empty()
                    || label.len() > MAX_LABEL_BYTES
                    || label.chars().any(char::is_control)
                {
                    return Err(ContractError::BadLabel);
                }
                if self.labels.contains(&label) {
                    return Err(ContractError::DuplicateLabel(label));
                }
                label
            }
            None => {
                // generated labels skip any explicit label already taken
                let mut n = self.contracts.len();
                loop {
                    let candidate = format!("{}#{n}", self.source);
                    if !self.labels.contains(&candidate) {
                        break candidate;
                    }
                    n += 1;
                }
            }
        };
        // everything that can fail has been checked: the graph and the table change together
        let mut notes = Vec::new();
        let evidence =
            contract.vetted_evidence(&label, &self.authorization, ClaimMask::All, &mut notes);
        self.graph.assume(contract.fact.clone())?;
        self.evidence.attach_to(&contract.fact, evidence)?;
        self.claims.extend(notes);
        self.labels.insert(label.clone());
        contract.label = Some(label.clone());
        self.contracts.push(contract);
        Ok(label)
    }

    /// The contracts in the order added.
    pub fn contracts(&self) -> &[Contract] {
        &self.contracts
    }

    /// The facts, all given.
    pub fn graph(&self) -> &FactGraph {
        &self.graph
    }

    /// The evidence of every contract, keyed by fact id: origin, expiry, failures, and the
    /// enforcement and passing checks the [`Authorization`] let through. A claim that was not
    /// authorized is not here; see [`claims`](Self::claims).
    pub fn evidence(&self) -> &EvidenceTable {
        &self.evidence
    }

    /// Every claim of enforcement or success the contracts make, and what became of it. Pass
    /// the set to [`crate::ProverBridge::from_contracts`] to carry the lines into a proof's
    /// notes.
    pub fn claims(&self) -> &[ClaimNote] {
        &self.claims
    }

    /// The authorization in force (none, until [`authorize`](Self::authorize)).
    pub fn authorization(&self) -> &Authorization {
        &self.authorization
    }

    /// The evidence every contract that states `fact` would give admission under the
    /// authorization in force, with `mask` applied to the authorized claims (and nothing else
    /// changed). Used to re-judge one fact with one claim removed or kept alone.
    pub(crate) fn evidence_of(&self, fact: &FactId, mask: ClaimMask<'_>) -> Vec<Evidence> {
        self.contracts
            .iter()
            .filter(|c| c.fact.id() == *fact)
            .map(|c| {
                let label = c.label.as_deref().unwrap_or_default();
                c.vetted_evidence(label, &self.authorization, mask, &mut Vec::new())
            })
            .collect()
    }

    /// The id of the fact of the contract labelled `label`: what an observation's `checked`
    /// must say for the run to count as a check of this contract's fact.
    pub fn fact_id(&self, label: &str) -> Option<FactId> {
        self.contracts
            .iter()
            .find(|c| c.label.as_deref() == Some(label))
            .map(|c| c.fact.id())
    }

    /// Replaces the authorization and rebuilds the evidence: claims the caller vouches for
    /// become evidence, others stay claims. Authorization is the calling program's decision and
    /// is never read from a manifest. The authorization belongs to this in-memory set only: it
    /// is not written by [`to_json`](Self::to_json), so a set read back from its own text starts
    /// with none and must be authorized again.
    ///
    /// # Errors
    /// [`AuthorizationError`] when a target names a label or fact the set does not have (the
    /// set is unchanged).
    pub fn authorize(&mut self, authorization: Authorization) -> Result<(), AuthorizationError> {
        for target in authorization.targets() {
            match target {
                Target::Label(l) if !self.labels.contains(l) => {
                    return Err(AuthorizationError::UnknownLabel(l.clone()))
                }
                Target::Fact(f) if !self.contracts.iter().any(|c| c.fact.id() == *f) => {
                    return Err(AuthorizationError::UnknownFact(f.as_str().to_owned()))
                }
                _ => {}
            }
        }
        let mut evidence = EvidenceTable::new();
        let mut claims = Vec::new();
        for c in &self.contracts {
            let label = c.label.as_deref().unwrap_or_default();
            evidence.attach_to(
                &c.fact,
                c.vetted_evidence(label, &authorization, ClaimMask::All, &mut claims),
            )?;
        }
        self.evidence = evidence;
        self.claims = claims;
        self.authorization = authorization;
        Ok(())
    }

    /// [`authorize`](Self::authorize) as a builder.
    ///
    /// # Errors
    /// As [`authorize`](Self::authorize).
    pub fn with_authorization(
        mut self,
        authorization: Authorization,
    ) -> Result<Self, AuthorizationError> {
        self.authorize(authorization)?;
        Ok(self)
    }

    /// The graph and the evidence table, for callers that add derivations or evidence of
    /// their own before admission.
    pub fn into_parts(self) -> (FactGraph, EvidenceTable) {
        (self.graph, self.evidence)
    }

    /// Switches off every contract with this label (admission then ignores it and says so).
    /// Returns whether one was found.
    pub fn disable(&mut self, label: &str) -> bool {
        let mut found = false;
        for c in &mut self.contracts {
            if c.label.as_deref() == Some(label) {
                c.disabled = true;
                found = true;
            }
        }
        self.evidence.disable_label(label);
        found
    }

    /// Reads a JSON manifest. Labels the manifest does not name read `contracts#<index>`.
    ///
    /// # Errors
    /// A [`ManifestError`] naming the first problem; see the module documentation.
    pub fn from_json(text: &str) -> Result<Self, ManifestError> {
        Self::from_json_named("contracts", text)
    }

    /// Like [`from_json`](Self::from_json), generated labels reading `<source>#<index>`.
    ///
    /// # Errors
    /// A [`ManifestError`] naming the first problem.
    pub fn from_json_named(source: &str, text: &str) -> Result<Self, ManifestError> {
        check_manifest_size(text)?;
        let root: Value = serde_json::from_str(text).map_err(|e| {
            ManifestError::new(
                "$",
                format!(
                    "not valid JSON (line {}, column {}): {}",
                    e.line(),
                    e.column(),
                    clip(&syntax_class(&e))
                ),
            )
        })?;
        Self::from_value(source, root)
    }

    /// Reads a YAML manifest. Labels the manifest does not name read `contracts#<index>`.
    ///
    /// # Errors
    /// A [`ManifestError`] naming the first problem; see the module documentation.
    pub fn from_yaml(text: &str) -> Result<Self, ManifestError> {
        Self::from_yaml_named("contracts", text)
    }

    /// Like [`from_yaml`](Self::from_yaml), generated labels reading `<source>#<index>`.
    ///
    /// # Errors
    /// A [`ManifestError`] naming the first problem.
    pub fn from_yaml_named(source: &str, text: &str) -> Result<Self, ManifestError> {
        check_manifest_size(text)?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        if text.trim().is_empty() {
            return Err(ManifestError::new(
                "$",
                "not valid YAML: unexpected end of input",
            ));
        }
        let root: Value = serde_yaml::from_str(text).map_err(|e| yaml_error(&e))?;
        Self::from_value(source, root)
    }

    /// Reads a JSON or YAML manifest. Labels the manifest does not name read `contracts#<index>`.
    ///
    /// # Errors
    /// A [`ManifestError`] naming the first problem; see the module documentation.
    pub fn from_str_auto(text: &str) -> Result<Self, ManifestError> {
        Self::from_str_auto_named("contracts", text)
    }

    /// Like [`from_str_auto`](Self::from_str_auto), generated labels reading `<source>#<index>`.
    ///
    /// Sources ending in `.json` are always parsed as JSON and sources ending in `.yaml` or
    /// `.yml` are always parsed as YAML. Otherwise text starting with `{` or `[` (ignoring
    /// whitespace and an optional UTF-8 BOM) is parsed as JSON so JSON syntax errors are not
    /// masked, and all other text is parsed as YAML.
    ///
    /// # Errors
    /// A [`ManifestError`] naming the first problem.
    pub fn from_str_auto_named(source: &str, text: &str) -> Result<Self, ManifestError> {
        check_manifest_size(text)?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        if has_extension(source, &["json"]) {
            return Self::from_json_named(source, text);
        }
        if has_extension(source, &["yaml", "yml"]) {
            return Self::from_yaml_named(source, text);
        }
        let trimmed = text.trim_start();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            Self::from_json_named(source, text)
        } else {
            Self::from_yaml_named(source, text)
        }
    }

    fn from_value(source: &str, root: Value) -> Result<Self, ManifestError> {
        let map = object(&root, "$")?;
        only(map, "$", &["schema", "contracts"])?;
        if let Some(schema) = map.get("schema") {
            match schema.as_str() {
                Some(MANIFEST_SCHEMA) => {}
                Some(_) => {
                    return Err(ManifestError::new(
                        "schema",
                        format!("unsupported schema; this reader reads `{MANIFEST_SCHEMA}`"),
                    ))
                }
                None => return Err(ManifestError::new("schema", "must be a string")),
            }
        }
        let list = match map.get("contracts") {
            Some(Value::Array(list)) => list,
            Some(_) => return Err(ManifestError::new("contracts", "must be an array")),
            None => return Err(ManifestError::new("contracts", "is required")),
        };
        if list.len() > MAX_CONTRACTS {
            return Err(ManifestError::new(
                "contracts",
                format!("holds more than {MAX_CONTRACTS} contracts"),
            ));
        }
        let mut set = ContractSet::named(source);
        for (i, item) in list.iter().enumerate() {
            let path = format!("contracts[{i}]");
            let contract = read_contract(item, &path)?;
            set.add(contract)
                .map_err(|e| ManifestError::new(path, e.to_string()))?;
        }
        Ok(set)
    }

    fn to_value(&self) -> Result<Value, ManifestError> {
        let mut contracts = Vec::with_capacity(self.contracts.len());
        for (i, c) in self.contracts.iter().enumerate() {
            contracts.push(write_contract(c, &format!("contracts[{i}]"))?);
        }
        Ok(json!({ "schema": MANIFEST_SCHEMA, "contracts": contracts }))
    }

    /// The manifest text for this set, pretty-printed, keys in a fixed order, defaults omitted.
    ///
    /// # Errors
    /// A [`ManifestError`] when a fact kind or a value cannot be written in v1 (a fact kind
    /// added to `kumosql-facts` after this version).
    pub fn to_json(&self) -> Result<String, ManifestError> {
        let doc = self.to_value()?;
        serde_json::to_string_pretty(&doc)
            .map_err(|e| ManifestError::new("$", format!("cannot write: {e}")))
    }

    /// The manifest text for this set as YAML, keys in the same order as [`to_json`](Self::to_json),
    /// defaults omitted.
    ///
    /// # Errors
    /// A [`ManifestError`] when a fact kind or a value cannot be written in v1 (a fact kind
    /// added to `kumosql-facts` after this version).
    pub fn to_yaml(&self) -> Result<String, ManifestError> {
        let doc = self.to_value()?;
        serde_yaml::to_string(&doc).map_err(|e| {
            ManifestError::new(
                "$",
                format!("cannot write YAML: {}", clip(&strip_data(&e.to_string()))),
            )
        })
    }
}

// ------------------------------------------------------------------------------- reading

fn check_manifest_size(text: &str) -> Result<(), ManifestError> {
    if text.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::new(
            "$",
            format!("manifest is longer than {MAX_MANIFEST_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn has_extension(source: &str, exts: &[&str]) -> bool {
    std::path::Path::new(source)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_MESSAGE {
        return text.to_owned();
    }
    let mut t: String = text.chars().take(MAX_MESSAGE).collect();
    t.push('…');
    t
}

/// A JSON syntax error as a class, so no fragment of the text is echoed.
fn syntax_class(e: &serde_json::Error) -> String {
    use serde_json::error::Category;
    match e.classify() {
        Category::Eof => "unexpected end of input".into(),
        Category::Syntax => "syntax error".into(),
        Category::Data => "unexpected data".into(),
        Category::Io => "input error".into(),
    }
}

/// A YAML parse error reduced to location and a fixed class, so no literal value is echoed.
fn yaml_error(e: &serde_yaml::Error) -> ManifestError {
    let place = match e.location() {
        Some(loc) => format!(" (line {}, column {})", loc.line(), loc.column()),
        None => String::new(),
    };
    let raw = e.to_string();
    let class = if raw.starts_with("EOF while parsing") {
        "unexpected end of input"
    } else if raw.contains("more than one document") {
        "multiple YAML documents are not supported"
    } else {
        "syntax error"
    };
    ManifestError::new("$", format!("not valid YAML{place}: {class}"))
}

fn object<'a>(v: &'a Value, path: &str) -> Result<&'a Map<String, Value>, ManifestError> {
    v.as_object()
        .ok_or_else(|| ManifestError::new(path, "must be an object"))
}

/// Rejects any key of `map` not in `allowed`, naming it (a key is structure, not data).
fn only(map: &Map<String, Value>, path: &str, allowed: &[&str]) -> Result<(), ManifestError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ManifestError::new(
                join(path, key),
                format!("unknown field (allowed here: {})", allowed.join(", ")),
            ));
        }
    }
    Ok(())
}

fn join(path: &str, key: &str) -> String {
    let key: String = key.chars().filter(|c| !c.is_control()).take(60).collect();
    if path == "$" {
        key
    } else {
        format!("{path}.{key}")
    }
}

fn req<'a>(map: &'a Map<String, Value>, path: &str, key: &str) -> Result<&'a Value, ManifestError> {
    map.get(key)
        .ok_or_else(|| ManifestError::new(join(path, key), "is required"))
}

fn string(v: &Value, path: &str) -> Result<String, ManifestError> {
    v.as_str()
        .map(str::to_owned)
        .ok_or_else(|| ManifestError::new(path, "must be a string"))
}

fn req_string(map: &Map<String, Value>, path: &str, key: &str) -> Result<String, ManifestError> {
    string(req(map, path, key)?, &join(path, key))
}

fn strings(v: &Value, path: &str) -> Result<Vec<String>, ManifestError> {
    let list = v
        .as_array()
        .ok_or_else(|| ManifestError::new(path, "must be an array of strings"))?;
    list.iter()
        .enumerate()
        .map(|(i, x)| string(x, &format!("{path}[{i}]")))
        .collect()
}

fn int(v: &Value, path: &str) -> Result<i64, ManifestError> {
    v.as_i64()
        .ok_or_else(|| ManifestError::new(path, "must be an integer (Unix seconds)"))
}

fn flag(v: &Value, path: &str) -> Result<bool, ManifestError> {
    v.as_bool()
        .ok_or_else(|| ManifestError::new(path, "must be true or false"))
}

/// An enum word of `kumosql-facts` (snake case), refused when it is not one of `words`.
fn word<T: serde::de::DeserializeOwned>(
    v: &Value,
    path: &str,
    words: &[&str],
) -> Result<T, ManifestError> {
    let ok = v.as_str().filter(|s| words.contains(s));
    match ok {
        Some(_) => serde_json::from_value(v.clone())
            .map_err(|_| ManifestError::new(path, "not a recognized value")),
        None => Err(ManifestError::new(
            path,
            format!("must be one of: {}", words.join(", ")),
        )),
    }
}

fn predicate(v: &Value, path: &str) -> Result<Predicate, ManifestError> {
    let parsed: Predicate = serde_json::from_value(v.clone()).map_err(|e| {
        ManifestError::new(
            path,
            format!(
                "not a valid predicate: {}",
                clip(&strip_data(&e.to_string()))
            ),
        )
    })?;
    // A key serde ignores (a typo, a stale field) must not be dropped silently: the predicate
    // has to read back exactly as written.
    match serde_json::to_value(&parsed) {
        Ok(back) if back == *v => Ok(parsed),
        _ => Err(ManifestError::new(
            path,
            "predicate has an unknown field or a value that does not read back exactly as written",
        )),
    }
}

/// A serde message without the quoted fragments (they can be literal values).
fn strip_data(message: &str) -> String {
    let mut out = String::new();
    let mut in_quote = false;
    for c in message.chars() {
        match c {
            '`' | '"' => in_quote = !in_quote,
            _ if !in_quote => out.push(c),
            _ => {}
        }
    }
    out
}

fn scope_filter(
    map: &Map<String, Value>,
    path: &str,
    key: &str,
) -> Result<Predicate, ManifestError> {
    match map.get(key) {
        None => Ok(Predicate::always()),
        Some(v) => predicate(v, &join(path, key)),
    }
}

fn read_contract(v: &Value, path: &str) -> Result<Contract, ManifestError> {
    let map = object(v, path)?;
    only(
        map,
        path,
        &[
            "id",
            "origin",
            "enforcement",
            "disabled",
            "expires_at",
            "observations",
            "fact",
        ],
    )?;
    let fact_path = join(path, "fact");
    let fact = read_fact(req(map, path, "fact")?, &fact_path)?;
    let origin = match map.get("origin") {
        None => Origin::Declared,
        Some(v) => word(
            v,
            &join(path, "origin"),
            &["declared", "asserted", "warehouse", "hypothesis"],
        )?,
    };
    let enforcement = match map.get("enforcement") {
        None => Enforcement::None,
        Some(v) => word(
            v,
            &join(path, "enforcement"),
            &["none", "detective", "enforced"],
        )?,
    };
    let mut contract = Contract::new(fact.clone(), origin, enforcement);
    if let Some(v) = map.get("id") {
        let id = string(v, &join(path, "id"))?;
        contract.label = Some(id);
    }
    if let Some(v) = map.get("disabled") {
        contract.disabled = flag(v, &join(path, "disabled"))?;
    }
    if let Some(v) = map.get("expires_at") {
        contract.expires_at = Some(Timestamp::from_unix_seconds(int(
            v,
            &join(path, "expires_at"),
        )?));
    }
    if let Some(v) = map.get("observations") {
        let p = join(path, "observations");
        let list = v
            .as_array()
            .ok_or_else(|| ManifestError::new(&p, "must be an array"))?;
        for (i, o) in list.iter().enumerate() {
            contract
                .observations
                .push(read_observation(o, &format!("{p}[{i}]"))?);
        }
    }
    Ok(contract)
}

fn read_observation(v: &Value, path: &str) -> Result<Observation, ManifestError> {
    let map = object(v, path)?;
    only(
        map,
        path,
        &["result", "observed_at", "snapshot", "population", "checked"],
    )?;
    let result: ObservationResult = word(
        req(map, path, "result")?,
        &join(path, "result"),
        &["passed", "failed", "inconclusive"],
    )?;
    let at = Timestamp::from_unix_seconds(int(
        req(map, path, "observed_at")?,
        &join(path, "observed_at"),
    )?);
    // an omitted `checked` is kept as the unstated marker, never read as "this fact"
    let checked = match map.get("checked") {
        None => unstated(),
        Some(v) => {
            let text = string(v, &join(path, "checked"))?;
            if !valid_fact_id(&text) {
                return Err(ManifestError::new(
                    join(path, "checked"),
                    "not a fact id (`fact1:` followed by 32 hex digits)",
                ));
            }
            FactId::new(text)
        }
    };
    let mut o = match result {
        ObservationResult::Passed => Observation::passed(checked, at),
        ObservationResult::Failed => Observation::failed(checked, at),
        ObservationResult::Inconclusive => Observation::inconclusive(checked, at),
    };
    if let Some(v) = map.get("snapshot") {
        o = o.on_snapshot(SnapshotId::new(string(v, &join(path, "snapshot"))?));
    }
    if let Some(v) = map.get("population") {
        let p: Population = word(
            v,
            &join(path, "population"),
            &["unknown", "empty", "non_empty"],
        )?;
        o = o.with_population(p);
    }
    Ok(o)
}

fn valid_fact_id(text: &str) -> bool {
    text.strip_prefix("fact1:")
        .is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

struct Side {
    relation: String,
    filter: Predicate,
    columns: Vec<String>,
}

fn read_side(v: &Value, path: &str) -> Result<Side, ManifestError> {
    let map = object(v, path)?;
    only(map, path, &["relation", "columns", "where"])?;
    Ok(Side {
        relation: req_string(map, path, "relation")?,
        columns: strings(req(map, path, "columns")?, &join(path, "columns"))?,
        filter: scope_filter(map, path, "where")?,
    })
}

struct AgreementSide {
    relation: String,
    keys: Vec<String>,
    columns: Vec<String>,
    filter: Predicate,
}

fn read_agreement_side(v: &Value, path: &str) -> Result<AgreementSide, ManifestError> {
    let map = object(v, path)?;
    only(map, path, &["relation", "keys", "columns", "where"])?;
    Ok(AgreementSide {
        relation: req_string(map, path, "relation")?,
        keys: strings(req(map, path, "keys")?, &join(path, "keys"))?,
        columns: strings(req(map, path, "columns")?, &join(path, "columns"))?,
        filter: scope_filter(map, path, "where")?,
    })
}

fn read_fact(v: &Value, path: &str) -> Result<Fact, ManifestError> {
    let map = object(v, path)?;
    let kind = req_string(map, path, "kind")?;
    let built = match kind.as_str() {
        "unique" => {
            only(
                map,
                path,
                &["kind", "relation", "columns", "where", "matching"],
            )?;
            let mut b = Fact::unique(req_string(map, path, "relation")?).columns(strings(
                req(map, path, "columns")?,
                &join(path, "columns"),
            )?);
            b = b.filter(scope_filter(map, path, "where")?);
            if let Some(m) = map.get("matching") {
                b = b.matching(matching(m, &join(path, "matching"))?);
            }
            b.build()
        }
        "not_null" => {
            only(map, path, &["kind", "relation", "column", "where"])?;
            Fact::not_null(
                req_string(map, path, "relation")?,
                req_string(map, path, "column")?,
            )
            .filter(scope_filter(map, path, "where")?)
            .build()
        }
        "inclusion" => {
            only(
                map,
                path,
                &["kind", "child", "parent", "matching", "multiplicity"],
            )?;
            let child = read_side(req(map, path, "child")?, &join(path, "child"))?;
            let parent = read_side(req(map, path, "parent")?, &join(path, "parent"))?;
            let mut b = Fact::inclusion(child.relation, child.columns)
                .references(parent.relation, parent.columns)
                .child_filter(child.filter)
                .parent_filter(parent.filter);
            if let Some(m) = map.get("matching") {
                b = b.matching(matching(m, &join(path, "matching"))?);
            }
            if let Some(m) = map.get("multiplicity") {
                let mult: InclusionMultiplicity =
                    word(m, &join(path, "multiplicity"), &["set", "bag"])?;
                if mult == InclusionMultiplicity::Bag {
                    b = b.bag();
                }
            }
            b.build()
        }
        "column_agreement" => {
            only(map, path, &["kind", "source", "reference", "key_matching"])?;
            let source = read_agreement_side(req(map, path, "source")?, &join(path, "source"))?;
            let reference =
                read_agreement_side(req(map, path, "reference")?, &join(path, "reference"))?;
            let mut b = Fact::column_agreement(source.relation, source.keys, source.columns)
                .with_reference(reference.relation, reference.keys, reference.columns)
                .source_filter(source.filter)
                .reference_filter(reference.filter);
            if let Some(m) = map.get("key_matching") {
                b = b.key_matching(matching(m, &join(path, "key_matching"))?);
            }
            b.build()
        }
        "functional_dependency" => {
            only(
                map,
                path,
                &[
                    "kind",
                    "relation",
                    "determinant",
                    "dependent",
                    "where",
                    "determinant_matching",
                ],
            )?;
            let mut b = Fact::functional_dependency(
                req_string(map, path, "relation")?,
                strings(
                    req(map, path, "determinant")?,
                    &join(path, "determinant"),
                )?,
                strings(req(map, path, "dependent")?, &join(path, "dependent"))?,
            )
            .filter(scope_filter(map, path, "where")?);
            if let Some(m) = map.get("determinant_matching") {
                b = b.determinant_matching(matching(m, &join(path, "determinant_matching"))?);
            }
            b.build()
        }
        "row_predicate" => {
            only(
                map,
                path,
                &["kind", "relation", "predicate", "where", "unknown"],
            )?;
            let mut b = Fact::row_predicate(
                req_string(map, path, "relation")?,
                predicate(req(map, path, "predicate")?, &join(path, "predicate"))?,
            )
            .filter(scope_filter(map, path, "where")?);
            if let Some(u) = map.get("unknown") {
                let u: UnknownHandling =
                    word(u, &join(path, "unknown"), &["violates", "permitted"])?;
                b = b.unknown(u);
            }
            b.build()
        }
        "custom" => {
            only(map, path, &["kind", "name", "scopes", "parameters"])?;
            let mut b = Fact::custom(req_string(map, path, "name")?);
            let sp = join(path, "scopes");
            if let Some(list) = map.get("scopes") {
                let list = list
                    .as_array()
                    .ok_or_else(|| ManifestError::new(&sp, "must be an array"))?;
                for (i, s) in list.iter().enumerate() {
                    let p = format!("{sp}[{i}]");
                    let m = object(s, &p)?;
                    only(m, &p, &["relation", "where"])?;
                    b = b.scope(Scope::filtered(
                        req_string(m, &p, "relation")?,
                        scope_filter(m, &p, "where")?,
                    ));
                }
            }
            if let Some(p) = map.get("parameters") {
                b = b.parameters(p.clone());
            }
            b.build()
        }
        _ => {
            return Err(ManifestError::new(
                join(path, "kind"),
                "unknown fact kind (known: unique, not_null, inclusion, functional_dependency, row_predicate, column_agreement, custom)",
            ))
        }
    };
    built.map_err(|e| ManifestError::new(path, e.to_string()))
}

fn matching(v: &Value, path: &str) -> Result<Matching, ManifestError> {
    word(v, path, &["sql", "null_safe"])
}

// ------------------------------------------------------------------------------- writing

fn write_contract(c: &Contract, path: &str) -> Result<Value, ManifestError> {
    let mut out = Map::new();
    if let Some(label) = &c.label {
        out.insert("id".into(), json!(label));
    }
    if c.origin != Origin::Declared {
        out.insert("origin".into(), to_word(&c.origin));
    }
    if c.enforcement != Enforcement::None {
        out.insert("enforcement".into(), to_word(&c.enforcement));
    }
    if c.disabled {
        out.insert("disabled".into(), json!(true));
    }
    if let Some(at) = c.expires_at {
        out.insert("expires_at".into(), json!(at.0));
    }
    if !c.observations.is_empty() {
        let list: Vec<Value> = c
            .observations
            .iter()
            .map(|o| {
                let mut m = Map::new();
                m.insert("result".into(), to_word(&o.result));
                m.insert("observed_at".into(), json!(o.observed_at.0));
                if let Some(s) = &o.snapshot {
                    m.insert("snapshot".into(), json!(s.as_str()));
                }
                if o.population != Population::Unknown {
                    m.insert("population".into(), to_word(&o.population));
                }
                if !is_unstated(&o.checked) {
                    m.insert("checked".into(), json!(o.checked.as_str()));
                }
                Value::Object(m)
            })
            .collect();
        out.insert("observations".into(), Value::Array(list));
    }
    out.insert("fact".into(), write_fact(&c.fact, &join(path, "fact"))?);
    Ok(Value::Object(out))
}

fn to_word<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn put_filter(m: &mut Map<String, Value>, filter: &Predicate) -> Result<(), ManifestError> {
    if !filter.is_always() {
        m.insert(
            "where".into(),
            serde_json::to_value(filter).map_err(|e| ManifestError::new("where", e.to_string()))?,
        );
    }
    Ok(())
}

fn side(
    scope: &Scope,
    columns: &[kumosql_facts::Column],
) -> Result<Map<String, Value>, ManifestError> {
    let mut m = Map::new();
    m.insert("relation".into(), json!(scope.relation.as_str()));
    m.insert(
        "columns".into(),
        json!(columns.iter().map(|c| c.as_str()).collect::<Vec<_>>()),
    );
    put_filter(&mut m, &scope.filter)?;
    Ok(m)
}

fn agreement_side(
    scope: &Scope,
    keys: &[kumosql_facts::Column],
    columns: &[kumosql_facts::Column],
) -> Result<Map<String, Value>, ManifestError> {
    let mut m = Map::new();
    m.insert("relation".into(), json!(scope.relation.as_str()));
    m.insert(
        "keys".into(),
        json!(keys.iter().map(|c| c.as_str()).collect::<Vec<_>>()),
    );
    m.insert(
        "columns".into(),
        json!(columns.iter().map(|c| c.as_str()).collect::<Vec<_>>()),
    );
    put_filter(&mut m, &scope.filter)?;
    Ok(m)
}

fn write_fact(f: &Fact, path: &str) -> Result<Value, ManifestError> {
    let mut m = Map::new();
    match f {
        Fact::Unique(u) => {
            m.insert("kind".into(), json!("unique"));
            m.insert("relation".into(), json!(u.scope.relation.as_str()));
            m.insert(
                "columns".into(),
                json!(u.columns.iter().map(|c| c.as_str()).collect::<Vec<_>>()),
            );
            put_filter(&mut m, &u.scope.filter)?;
            if u.matching != Matching::NullSafe {
                m.insert("matching".into(), to_word(&u.matching));
            }
        }
        Fact::NotNull(n) => {
            m.insert("kind".into(), json!("not_null"));
            m.insert("relation".into(), json!(n.scope.relation.as_str()));
            m.insert("column".into(), json!(n.column.as_str()));
            put_filter(&mut m, &n.scope.filter)?;
        }
        Fact::Inclusion(i) => {
            m.insert("kind".into(), json!("inclusion"));
            m.insert(
                "child".into(),
                Value::Object(side(&i.child, &i.child_columns)?),
            );
            m.insert(
                "parent".into(),
                Value::Object(side(&i.parent, &i.parent_columns)?),
            );
            if i.matching != Matching::Sql {
                m.insert("matching".into(), to_word(&i.matching));
            }
            if i.multiplicity != InclusionMultiplicity::Set {
                m.insert("multiplicity".into(), to_word(&i.multiplicity));
            }
        }
        Fact::ColumnAgreement(ca) => {
            m.insert("kind".into(), json!("column_agreement"));
            m.insert(
                "source".into(),
                Value::Object(agreement_side(
                    &ca.source,
                    &ca.source_keys,
                    &ca.source_columns,
                )?),
            );
            m.insert(
                "reference".into(),
                Value::Object(agreement_side(
                    &ca.reference,
                    &ca.reference_keys,
                    &ca.reference_columns,
                )?),
            );
            if ca.key_matching != Matching::Sql {
                m.insert("key_matching".into(), to_word(&ca.key_matching));
            }
        }
        Fact::FunctionalDependency(d) => {
            m.insert("kind".into(), json!("functional_dependency"));
            m.insert("relation".into(), json!(d.scope.relation.as_str()));
            m.insert(
                "determinant".into(),
                json!(d.determinant.iter().map(|c| c.as_str()).collect::<Vec<_>>()),
            );
            m.insert(
                "dependent".into(),
                json!(d.dependent.iter().map(|c| c.as_str()).collect::<Vec<_>>()),
            );
            put_filter(&mut m, &d.scope.filter)?;
            if d.determinant_matching != Matching::NullSafe {
                m.insert(
                    "determinant_matching".into(),
                    to_word(&d.determinant_matching),
                );
            }
        }
        Fact::RowPredicate(r) => {
            m.insert("kind".into(), json!("row_predicate"));
            m.insert("relation".into(), json!(r.scope.relation.as_str()));
            m.insert(
                "predicate".into(),
                serde_json::to_value(&r.predicate)
                    .map_err(|e| ManifestError::new(path, e.to_string()))?,
            );
            put_filter(&mut m, &r.scope.filter)?;
            if r.unknown != UnknownHandling::Violates {
                m.insert("unknown".into(), to_word(&r.unknown));
            }
        }
        Fact::Custom(c) => {
            m.insert("kind".into(), json!("custom"));
            m.insert("name".into(), json!(c.kind));
            let mut scopes = Vec::new();
            for s in &c.scopes {
                let mut sm = Map::new();
                sm.insert("relation".into(), json!(s.relation.as_str()));
                put_filter(&mut sm, &s.filter)?;
                scopes.push(Value::Object(sm));
            }
            if !scopes.is_empty() {
                m.insert("scopes".into(), Value::Array(scopes));
            }
            if !c.parameters.is_null() {
                m.insert("parameters".into(), c.parameters.clone());
            }
        }
        _ => {
            return Err(ManifestError::new(
                path,
                "this fact kind cannot be written in manifest v1",
            ))
        }
    }
    Ok(Value::Object(m))
}
