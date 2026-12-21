//! Resolving the table names a contract writes to the keys of a project.
//!
//! Contracts name tables as `table`, `dataset.table` or `project.dataset.table`, as the team reads
//! them. A Dataform project keys its models by the names it compiles: its default project and
//! dataset fill in what a config leaves out, and its naming settings (`datasetSuffix` /
//! `schemaSuffix`, `projectSuffix` / `databaseSuffix`, `namePrefix` / `tablePrefix` in
//! `workflow_settings.yaml` or `dataform.json`) rename every action. A contract that says
//! `sales.orders` therefore names the model the project keys as `p.sales_dev.dev_orders`.
//!
//! [`ContractTableResolver::resolve`] tries, in order, and stops at the first step that finds
//! anything:
//!
//! 1. **logical names** the caller supplies (a semantic layer's source names, `orders` ->
//!    `sales.orders`), whose table is then resolved by the steps below;
//! 2. **the project's own resolution** ([`Pipeline::resolve`]): the exact key, the key with the
//!    project's defaults, or a unique match on trailing parts;
//! 3. **Dataform naming**: the models whose target *before* the naming settings
//!    ([`kumosql_pipeline::TargetOrigin::logical`]) matches every part the contract writes;
//! 4. **the unqualified name**: the models and declared sources whose table name (or table name
//!    before the prefix) is the contract's last part.
//!
//! A step that finds several keys reports the name as ambiguous with its candidates; a name no
//! step finds is unresolved. Nothing is guessed. Resolution reads only the loaded pipeline.
//!
//! Step 4 may match a table in another dataset than the one written. Checks report that
//! (`method: unqualified`); a rewrite should not rest on it, so
//! [`ContractTableResolver::strict`] leaves step 4 out for qualified names.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Pipeline;
use serde::{Deserialize, Serialize};

/// How a contract table name was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionMethod {
    /// The project's own resolution: exact key, project defaults, or unique trailing parts.
    Project,
    /// The target a model had before the project's Dataform naming settings.
    DataformNaming,
    /// The unique model or source with that table name.
    Unqualified,
}

impl ResolutionMethod {
    /// Snake-case label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::DataformNaming => "dataform_naming",
            Self::Unqualified => "unqualified",
        }
    }
}

/// Whether a name resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionStatus {
    /// One key.
    Resolved,
    /// Several keys match; see `candidates`.
    Ambiguous,
    /// No model or declared source matches.
    Unresolved,
}

impl ResolutionStatus {
    /// Snake-case label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Ambiguous => "ambiguous",
            Self::Unresolved => "unresolved",
        }
    }
}

/// What one contract table name resolved to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableResolution {
    /// The name as the contract writes it.
    pub name: String,
    pub status: ResolutionStatus,
    /// The project key, when resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// How it was resolved (or, when ambiguous, the step that found several keys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<ResolutionMethod>,
    /// The table a caller-supplied logical name stands for, when the name is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_table: Option<String>,
    /// The keys an ambiguous name matches, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
}

impl TableResolution {
    /// The project key, when resolved.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// A one-line account for reports.
    pub fn describe(&self) -> String {
        let via = self
            .logical_table
            .as_deref()
            .map(|t| format!(" (logical name for {t})"))
            .unwrap_or_default();
        match self.status {
            ResolutionStatus::Resolved => format!(
                "{}{via} resolved to {} ({})",
                self.name,
                self.key.as_deref().unwrap_or(""),
                self.method.map(ResolutionMethod::as_str).unwrap_or("")
            ),
            ResolutionStatus::Ambiguous => format!(
                "{}{via} is ambiguous: it matches {}",
                self.name,
                self.candidates.join(", ")
            ),
            ResolutionStatus::Unresolved => format!(
                "{}{via} matches no model or declared source of the project",
                self.name
            ),
        }
    }
}

/// Resolves contract table names against one pipeline (see the module docs).
#[derive(Debug, Clone)]
pub struct ContractTableResolver<'a> {
    pipeline: &'a Pipeline,
    logical: BTreeMap<String, String>,
    strict: bool,
}

fn clean(name: &str) -> String {
    name.replace('`', "").trim().to_owned()
}

impl<'a> ContractTableResolver<'a> {
    /// A resolver over `pipeline` without logical names.
    pub fn new(pipeline: &'a Pipeline) -> Self {
        Self {
            pipeline,
            logical: BTreeMap::new(),
            strict: false,
        }
    }

    /// Leave out the unqualified-name step for names that write a dataset or project: a
    /// qualified name then resolves only to a table in the dataset it writes (directly, through
    /// the project defaults, or through the Dataform naming settings).
    pub fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    /// Add logical names (lower-cased): `name -> table`, such as a semantic layer's source names.
    pub fn with_logical_names(mut self, names: impl IntoIterator<Item = (String, String)>) -> Self {
        for (name, table) in names {
            self.logical
                .insert(clean(&name).to_ascii_lowercase(), clean(&table));
        }
        self
    }

    /// Resolve `name` (see the module docs).
    pub fn resolve(&self, name: &str) -> TableResolution {
        let cleaned = clean(name);
        if let Some(table) = self.logical.get(&cleaned.to_ascii_lowercase()) {
            let mut found = self.resolve_table(table);
            found.name = cleaned;
            found.logical_table = Some(table.clone());
            return found;
        }
        self.resolve_table(&cleaned)
    }

    fn resolve_table(&self, cleaned: &str) -> TableResolution {
        let mut out = TableResolution {
            name: cleaned.to_owned(),
            status: ResolutionStatus::Unresolved,
            key: None,
            method: None,
            logical_table: None,
            candidates: Vec::new(),
        };
        if cleaned.is_empty() {
            return out;
        }
        if let Some(key) = self.pipeline.resolve(cleaned) {
            out.status = ResolutionStatus::Resolved;
            out.key = Some(key);
            out.method = Some(ResolutionMethod::Project);
            return out;
        }
        let parts: Vec<String> = cleaned.split('.').map(|p| p.to_ascii_lowercase()).collect();
        let unqualified = if self.strict && parts.len() > 1 {
            BTreeSet::new()
        } else {
            self.by_name(&parts)
        };
        for (method, found) in [
            (ResolutionMethod::DataformNaming, self.by_naming(&parts)),
            (ResolutionMethod::Unqualified, unqualified),
        ] {
            match found.len() {
                0 => continue,
                1 => {
                    out.status = ResolutionStatus::Resolved;
                    out.key = found.into_iter().next();
                }
                _ => {
                    out.status = ResolutionStatus::Ambiguous;
                    out.candidates = found.into_iter().collect();
                }
            }
            out.method = Some(method);
            return out;
        }
        out
    }

    /// The models whose target before the naming settings matches every part written.
    fn by_naming(&self, parts: &[String]) -> BTreeSet<String> {
        self.pipeline
            .models
            .iter()
            .filter(|(_, model)| {
                let Some(origin) = &model.target_origin else {
                    return false;
                };
                let logical = &origin.logical;
                let have = [&logical.database, &logical.schema, &logical.name];
                let n = parts.len();
                n <= 3
                    && parts
                        .iter()
                        .zip(&have[3 - n..])
                        .all(|(p, h)| !h.is_empty() && p.eq_ignore_ascii_case(h))
            })
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// The models and sources whose table name is the last part written.
    fn by_name(&self, parts: &[String]) -> BTreeSet<String> {
        let Some(last) = parts.last() else {
            return BTreeSet::new();
        };
        let mut out: BTreeSet<String> = BTreeSet::new();
        for (key, model) in &self.pipeline.models {
            let logical_name = model
                .target_origin
                .as_ref()
                .map(|o| o.logical.name.as_str())
                .unwrap_or("");
            if model.target.name.eq_ignore_ascii_case(last)
                || logical_name.eq_ignore_ascii_case(last)
            {
                out.insert(key.clone());
            }
        }
        for (key, target) in &self.pipeline.sources {
            if target.name.eq_ignore_ascii_case(last) {
                out.insert(key.clone());
            }
        }
        out
    }
}

/// Resolve `name` against `pipeline` without logical names.
pub fn resolve_contract_table(pipeline: &Pipeline, name: &str) -> TableResolution {
    ContractTableResolver::new(pipeline).resolve(name)
}

/// Read logical table names from semantic source documents: each JSON or YAML document is a
/// mapping with `source` (the logical name) and `table`, or a plain mapping of logical name to
/// table. Documents of other shapes are skipped. Returns `(name, table)` pairs in order.
pub fn logical_names_from_documents(documents: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for doc in documents {
        let trimmed = doc.strip_prefix('\u{feff}').unwrap_or(doc).trim_start();
        let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(trimmed) else {
            continue;
        };
        let Some(map) = value.as_mapping() else {
            continue;
        };
        let get = |k: &str| {
            map.get(serde_yaml::Value::String(k.into()))
                .and_then(|v| v.as_str())
        };
        if let (Some(source), Some(table)) = (get("source"), get("table")) {
            out.push((source.to_owned(), table.to_owned()));
            continue;
        }
        if map.values().all(|v| v.as_str().is_some()) {
            for (k, v) in map {
                if let (Some(k), Some(v)) = (k.as_str(), v.as_str()) {
                    out.push((k.to_owned(), v.to_owned()));
                }
            }
        }
    }
    out
}
