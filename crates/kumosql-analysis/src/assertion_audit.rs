//! Does the project declare the assertions its documentation and contracts say it should?
//!
//! Three questions about a loaded project, answered from files it already has and nothing else:
//!
//! 1. **Documented keys.** Table keys are written in documentation (see [`parse_documented_keys`]).
//!    Each must have a `uniqueKey` and a `nonNull` for every key column on the model, mined as facts
//!    that run. [`KeyStatus`] says which part is missing.
//! 2. **Round trip.** The checks KumoSQL would generate for the documented keys, and for the facts
//!    of an optional contracts manifest, are compared with the facts the declared assertions mine
//!    to: [`DiffStatus::Matched`], [`Missing`](DiffStatus::Missing), [`Extra`](DiffStatus::Extra)
//!    or [`Weaker`](DiffStatus::Weaker). A check is a function of its fact, so the comparison is
//!    between facts: what a generated check would assert is exactly what mining it gives back.
//! 3. **Unmined assertions.** Every declared assertion, with the facts it gave or a reason code
//!    (see [`AssertionEntry`]).
//!
//! # What "weaker" means
//!
//! An assertion is reported `weaker` than an expected check only when it is **provably** implied by
//! it and does not imply it, from the two facts alone: the same key on a superset of columns,
//! the same check restricted to a filtered scope, a null-safe key declared with SQL matching on
//! a column that may be `NULL`, a row condition that lets `UNKNOWN` through where the expected one
//! does not. Anything else that differs is `missing` plus `extra`, never a guess.
//!
//! `extra` is limited to relations the documented keys or the contracts mention: an assertion on
//! a table nothing expects anything of is not drift.
//!
//! Only enabled assertions count. A disabled one, or one whose `disabled` is computed, checks
//! nothing, so it neither satisfies an expectation nor is extra; the expectation it would have met
//! says so in its `note`.
//!
//! Nothing here reads a file or the network: the caller passes the text of the documents.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_facts::{Fact, FactId, Matching, Predicate, UnknownHandling};
use kumosql_pipeline::{DisabledState, Pipeline};
use serde::{Deserialize, Serialize};

use crate::assertion_facts::{AssertionEntry, EntryStatus, MiningReport};

/// The most keys read from one document.
pub const MAX_KEYS_PER_DOC: usize = 10_000;

/// A table key written in documentation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DocumentedKey {
    /// The table as written (`shop.orders`).
    pub table: String,
    /// The key columns, lower-cased, in the order written.
    pub columns: Vec<String>,
    /// The document it was read from, as the caller named it.
    pub doc: String,
}

/// Why a document's keys could not be read. Names the document and the table, never text.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KeysError {
    #[error("the front matter or YAML of {doc} is not valid YAML")]
    Yaml { doc: String },
    #[error("`keys` of {doc} is not a mapping of table names to keys")]
    NotAMapping { doc: String },
    #[error("the keys of table `{table}` in {doc} are not a column name or a list of them")]
    BadKey { doc: String, table: String },
    #[error("{doc} lists more than {MAX_KEYS_PER_DOC} keys")]
    TooMany { doc: String },
}

/// The keys documented in one file.
///
/// # Format
///
/// A file ending in `.md` or `.markdown` holds its keys in YAML front matter (a block between a
/// first line `---` and the next line `---`). Any other file is read as YAML whole. Either way the
/// keys are the `keys` mapping; a file without one documents no keys and is not an error.
///
/// ```yaml
/// ---
/// keys:
///   shop.orders: [order_id]                  # one key: a single column
///   shop.order_items: [[order_id, line_no]]  # one key of two columns
///   shop.customers: [customer_id, [email]]   # two keys
/// ---
/// ```
///
/// The value of a table is a list; each item is a column name (a key of one column) or a list of
/// column names (a key of several). A bare string stands for a list of one such item. `table` is
/// resolved like a table reference in SQL (`dataset.table`, or a full `project.dataset.table`).
///
/// # Errors
/// [`KeysError`] for invalid YAML or a `keys` entry of another shape.
pub fn parse_documented_keys(doc: &str, text: &str) -> Result<Vec<DocumentedKey>, KeysError> {
    let text = text.replace("\r\n", "\n");
    let lower = doc.to_ascii_lowercase();
    let yaml = if lower.ends_with(".md") || lower.ends_with(".markdown") {
        match front_matter(&text) {
            Some(block) => block,
            None => return Ok(Vec::new()),
        }
    } else {
        text.as_str()
    };
    let value: serde_yaml::Value = serde_yaml::from_str(yaml).map_err(|_| KeysError::Yaml {
        doc: doc.to_string(),
    })?;
    let Some(keys) = value.get("keys") else {
        return Ok(Vec::new());
    };
    let Some(map) = keys.as_mapping() else {
        return Err(KeysError::NotAMapping {
            doc: doc.to_string(),
        });
    };
    let mut out = Vec::new();
    for (table, value) in map {
        let Some(table) = table.as_str() else {
            return Err(KeysError::NotAMapping {
                doc: doc.to_string(),
            });
        };
        let bad = || KeysError::BadKey {
            doc: doc.to_string(),
            table: table.to_string(),
        };
        let items: Vec<&serde_yaml::Value> = match value {
            serde_yaml::Value::String(_) => vec![value],
            serde_yaml::Value::Sequence(items) => items.iter().collect(),
            _ => return Err(bad()),
        };
        for item in items {
            let columns: Vec<String> = match item {
                serde_yaml::Value::String(c) => vec![c.clone()],
                serde_yaml::Value::Sequence(cols) => cols
                    .iter()
                    .map(|c| c.as_str().map(str::to_string))
                    .collect::<Option<_>>()
                    .ok_or_else(bad)?,
                _ => return Err(bad()),
            };
            let mut columns: Vec<String> = columns
                .iter()
                .map(|c| c.trim().to_lowercase())
                .filter(|c| !c.is_empty())
                .collect();
            let mut seen = BTreeSet::new();
            columns.retain(|c| seen.insert(c.clone()));
            if columns.is_empty() {
                return Err(bad());
            }
            out.push(DocumentedKey {
                table: table.trim().to_string(),
                columns,
                doc: doc.to_string(),
            });
            if out.len() > MAX_KEYS_PER_DOC {
                return Err(KeysError::TooMany {
                    doc: doc.to_string(),
                });
            }
        }
    }
    Ok(out)
}

/// A table description written in documentation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DocumentedDescription {
    /// The table as written (`shop.orders`).
    pub table: String,
    pub text: String,
    /// The document it was read from, as the caller named it.
    pub doc: String,
}

/// The table descriptions documented in one file: the `descriptions` mapping of table names to
/// text, in the same places and under the same rules as the `keys` of [`parse_documented_keys`].
/// A file without one documents no descriptions and is not an error.
///
/// ```yaml
/// ---
/// descriptions:
///   shop.orders: One row per placed order.
/// ---
/// ```
///
/// # Errors
/// [`KeysError`] for invalid YAML or a `descriptions` entry that is not a table name with text.
pub fn parse_documented_descriptions(
    doc: &str,
    text: &str,
) -> Result<Vec<DocumentedDescription>, KeysError> {
    let text = text.replace("\r\n", "\n");
    let lower = doc.to_ascii_lowercase();
    let yaml = if lower.ends_with(".md") || lower.ends_with(".markdown") {
        match front_matter(&text) {
            Some(block) => block,
            None => return Ok(Vec::new()),
        }
    } else {
        text.as_str()
    };
    let value: serde_yaml::Value = serde_yaml::from_str(yaml).map_err(|_| KeysError::Yaml {
        doc: doc.to_string(),
    })?;
    let Some(descriptions) = value.get("descriptions") else {
        return Ok(Vec::new());
    };
    let not_a_mapping = || KeysError::NotAMapping {
        doc: doc.to_string(),
    };
    let map = descriptions.as_mapping().ok_or_else(not_a_mapping)?;
    let mut out = Vec::new();
    for (table, value) in map {
        let (Some(table), Some(body)) = (table.as_str(), value.as_str()) else {
            return Err(not_a_mapping());
        };
        if body.trim().is_empty() {
            continue;
        }
        out.push(DocumentedDescription {
            table: table.trim().to_string(),
            text: body.trim().to_string(),
            doc: doc.to_string(),
        });
        if out.len() > MAX_KEYS_PER_DOC {
            return Err(KeysError::TooMany {
                doc: doc.to_string(),
            });
        }
    }
    Ok(out)
}

/// The YAML between the first line `---` and the next `---` (or `...`) line, when the text starts
/// with one.
fn front_matter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---\n")?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end();
        if trimmed == "---" || trimmed == "..." {
            return Some(&rest[..offset]);
        }
        offset += line.len();
    }
    None
}

/// How a documented key stands against the declared assertions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyStatus {
    /// A unique key on exactly its columns and a `nonNull` on each, all enabled and mined.
    Declared,
    /// No enabled, mined unique key on exactly these columns.
    MissingUnique,
    /// The unique key is declared, but a key column has no enabled, mined `nonNull`.
    MissingNonNull,
    /// The table is not a model of the project (or names several).
    ModelNotFound,
}

/// A documented key and its status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentedKeyStatus {
    pub table: String,
    pub columns: Vec<String>,
    pub doc: String,
    pub status: KeyStatus,
    /// The key of the model the table resolved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What is missing or why, naming tables and columns only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The outcome of comparing one expected check with the declared assertions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffStatus {
    /// Expected and declared, the same fact.
    Matched,
    /// Expected and not declared.
    Missing,
    /// Declared and not expected, on a relation that has expectations.
    Extra,
    /// Declared, but provably weaker than the expected check.
    Weaker,
}

/// Where an expected check came from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
pub enum ExpectedFrom {
    /// A documented key (the document).
    DocumentedKey { doc: String },
    /// A contract of the manifest (its label, when it has one).
    Contract {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

/// A fact some check should assert, with where the expectation came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Expected {
    pub fact: Fact,
    pub from: ExpectedFrom,
}

/// One line of the comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffItem {
    pub status: DiffStatus,
    pub relation: String,
    /// The fact kind (`unique`, `not_null`, `row_predicate`).
    pub kind: String,
    /// The expected fact, as text; absent for `extra`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// Where the expectation came from; absent for `extra`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_from: Option<ExpectedFrom>,
    /// The declared fact, as text; absent for `missing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared: Option<String>,
    /// For `weaker`: the fact ids. For others: the id of the fact the line is about.
    pub fact: FactId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Counts of [`DiffStatus`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffCounts {
    pub matched: usize,
    pub missing: usize,
    pub extra: usize,
    pub weaker: usize,
}

/// The comparison of expected checks with declared assertions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoundTrip {
    pub counts: DiffCounts,
    pub items: Vec<DiffItem>,
    /// Contracts left out: disabled ones and facts of a kind this comparison does not cover.
    pub contracts_not_compared: usize,
}

/// What [`audit`] returns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub documented_keys: Vec<DocumentedKeyStatus>,
    pub round_trip: RoundTrip,
}

/// What to compare.
pub struct AuditInput<'a> {
    pub pipeline: &'a Pipeline,
    pub mined: &'a MiningReport,
    pub entries: &'a [AssertionEntry],
    pub documented: &'a [DocumentedKey],
    /// Facts of a contracts manifest (enabled ones), with their labels.
    pub contracts: &'a [Expected],
    /// How many contracts the caller left out (disabled or of another kind).
    pub contracts_not_compared: usize,
}

fn relation_of(fact: &Fact) -> Option<String> {
    match fact {
        Fact::Unique(f) => Some(f.scope.relation.as_str().to_string()),
        Fact::NotNull(f) => Some(f.scope.relation.as_str().to_string()),
        Fact::RowPredicate(f) => Some(f.scope.relation.as_str().to_string()),
        _ => None,
    }
}

/// Whether a fact kind is one this comparison covers.
pub fn is_comparable(fact: &Fact) -> bool {
    relation_of(fact).is_some()
}

struct Declared<'a> {
    fact: &'a Fact,
    id: &'a FactId,
    relation: String,
    running: bool,
}

/// Compares the project's declared assertions with its documented keys and contracts.
pub fn audit(input: &AuditInput<'_>) -> AuditReport {
    // The declared facts of the covered kinds, one per id; running when any source of it runs.
    let mut declared: BTreeMap<FactId, Declared<'_>> = BTreeMap::new();
    for m in &input.mined.mined {
        let Some(relation) = relation_of(&m.fact) else {
            continue;
        };
        let running = m.status == DisabledState::Enabled;
        declared
            .entry(m.id.clone())
            .and_modify(|d| d.running |= running)
            .or_insert(Declared {
                fact: &m.fact,
                id: &m.id,
                relation,
                running,
            });
    }

    let mut keys: Vec<DocumentedKeyStatus> = Vec::new();
    let mut expected: Vec<Expected> = Vec::new();
    for key in input.documented {
        let status = key_status(input.pipeline, &declared, key);
        if let Some(model) = &status.model {
            if let Ok(unique) = Fact::unique(model.as_str())
                .columns(key.columns.iter().map(String::as_str))
                .matching(Matching::NullSafe)
                .build()
            {
                expected.push(Expected {
                    fact: unique,
                    from: ExpectedFrom::DocumentedKey {
                        doc: key.doc.clone(),
                    },
                });
            }
            for c in &key.columns {
                if let Ok(not_null) = Fact::not_null(model.as_str(), c.as_str()).build() {
                    expected.push(Expected {
                        fact: not_null,
                        from: ExpectedFrom::DocumentedKey {
                            doc: key.doc.clone(),
                        },
                    });
                }
            }
        }
        keys.push(status);
    }
    keys.sort_by(|a, b| (&a.table, &a.columns, &a.doc).cmp(&(&b.table, &b.columns, &b.doc)));
    keys.dedup();
    expected.extend(input.contracts.iter().cloned());

    let mut round_trip = diff(&declared, expected, input.entries);
    round_trip.contracts_not_compared = input.contracts_not_compared;
    AuditReport {
        documented_keys: keys,
        round_trip,
    }
}

fn key_status(
    pipeline: &Pipeline,
    declared: &BTreeMap<FactId, Declared<'_>>,
    key: &DocumentedKey,
) -> DocumentedKeyStatus {
    let base = |status, model: Option<String>, detail: Option<String>| DocumentedKeyStatus {
        table: key.table.clone(),
        columns: key.columns.clone(),
        doc: key.doc.clone(),
        status,
        model,
        detail,
    };
    if pipeline.is_ambiguous(&key.table) {
        return base(
            KeyStatus::ModelNotFound,
            None,
            Some("the table name matches several tables of the project".into()),
        );
    }
    let model = pipeline.resolve(&key.table).and_then(|k| {
        let k = k.to_lowercase();
        pipeline
            .models
            .values()
            .any(|m| m.target.canonical_key() == k)
            .then_some(k)
    });
    let Some(model) = model else {
        return base(
            KeyStatus::ModelNotFound,
            None,
            Some("no model of the project has this name".into()),
        );
    };
    let want: BTreeSet<&str> = key.columns.iter().map(String::as_str).collect();
    let mut unique_running = false;
    let mut unique_off = false;
    let mut non_null: BTreeSet<String> = BTreeSet::new();
    let mut non_null_off: BTreeSet<String> = BTreeSet::new();
    for d in declared.values().filter(|d| d.relation == model) {
        match d.fact {
            Fact::Unique(u)
                if u.scope.filter.is_always()
                    && u.columns
                        .iter()
                        .map(|c| c.as_str())
                        .collect::<BTreeSet<_>>()
                        == want =>
            {
                if d.running {
                    unique_running = true;
                } else {
                    unique_off = true;
                }
            }
            Fact::NotNull(n) if n.scope.filter.is_always() => {
                let c = n.column.as_str().to_string();
                if d.running {
                    non_null.insert(c);
                } else {
                    non_null_off.insert(c);
                }
            }
            _ => {}
        }
    }
    if !unique_running {
        let detail = if unique_off {
            "a unique key on these columns is declared but disabled"
        } else {
            "no enabled uniqueKey on exactly these columns"
        };
        return base(
            KeyStatus::MissingUnique,
            Some(model),
            Some(detail.to_string()),
        );
    }
    let missing: Vec<&str> = key
        .columns
        .iter()
        .map(String::as_str)
        .filter(|c| !non_null.contains(*c))
        .collect();
    if !missing.is_empty() {
        let off = missing.iter().any(|c| non_null_off.contains(*c));
        let detail = format!(
            "no enabled nonNull for: {}{}",
            missing.join(", "),
            if off { " (a disabled one exists)" } else { "" }
        );
        return base(KeyStatus::MissingNonNull, Some(model), Some(detail));
    }
    base(KeyStatus::Declared, Some(model), None)
}

fn diff(
    declared: &BTreeMap<FactId, Declared<'_>>,
    expected: Vec<Expected>,
    entries: &[AssertionEntry],
) -> RoundTrip {
    // One expectation per fact id; the first source that states it names it.
    let mut wanted: BTreeMap<FactId, Expected> = BTreeMap::new();
    for e in expected {
        if relation_of(&e.fact).is_none() {
            continue;
        }
        wanted.entry(e.fact.id()).or_insert(e);
    }
    let relations: BTreeSet<String> = wanted
        .values()
        .filter_map(|e| relation_of(&e.fact))
        .collect();
    let running: Vec<&Declared<'_>> = declared
        .values()
        .filter(|d| d.running && relations.contains(&d.relation))
        .collect();
    // Columns known non-null by an unscoped, running `nonNull`, per relation.
    let mut known_non_null: BTreeSet<(String, String)> = BTreeSet::new();
    for d in declared.values().filter(|d| d.running) {
        if let Fact::NotNull(n) = d.fact {
            if n.scope.filter.is_always() {
                known_non_null.insert((d.relation.clone(), n.column.as_str().to_string()));
            }
        }
    }
    let disabled_ids: BTreeSet<&FactId> = entries
        .iter()
        .filter(|e| e.not_running() && e.status != EntryStatus::Unmined)
        .flat_map(|e| e.facts.iter())
        .collect();

    let mut used: BTreeSet<&FactId> = BTreeSet::new();
    let mut items: Vec<DiffItem> = Vec::new();
    let mut counts = DiffCounts::default();
    for (id, e) in &wanted {
        let relation = relation_of(&e.fact).unwrap_or_default();
        let item = |status, declared_fact: Option<&Fact>, note: Option<String>| DiffItem {
            status,
            relation: relation.clone(),
            kind: e.fact.kind_name().to_string(),
            expected: Some(e.fact.to_string()),
            expected_from: Some(e.from.clone()),
            declared: declared_fact.map(|f| f.to_string()),
            fact: id.clone(),
            note,
        };
        if let Some(d) = running.iter().find(|d| d.id == id) {
            used.insert(d.id);
            counts.matched += 1;
            items.push(item(DiffStatus::Matched, Some(d.fact), None));
            continue;
        }
        let weaker = running
            .iter()
            .filter(|d| !used.contains(d.id) && !wanted.contains_key(d.id))
            .find(|d| weaker_than(d.fact, &e.fact, &known_non_null));
        if let Some(d) = weaker {
            used.insert(d.id);
            counts.weaker += 1;
            items.push(item(
                DiffStatus::Weaker,
                Some(d.fact),
                Some(
                    "the declared assertion is implied by the expected one and does not imply it"
                        .into(),
                ),
            ));
            continue;
        }
        counts.missing += 1;
        let note = disabled_ids
            .contains(id)
            .then(|| "an assertion for it is declared but disabled".to_string());
        items.push(item(DiffStatus::Missing, None, note));
    }
    for d in &running {
        if used.contains(d.id) || wanted.contains_key(d.id) {
            continue;
        }
        counts.extra += 1;
        items.push(DiffItem {
            status: DiffStatus::Extra,
            relation: d.relation.clone(),
            kind: d.fact.kind_name().to_string(),
            expected: None,
            expected_from: None,
            declared: Some(d.fact.to_string()),
            fact: d.id.clone(),
            note: None,
        });
    }
    items.sort_by(|a, b| {
        (&a.relation, a.status, &a.kind, &a.fact).cmp(&(&b.relation, b.status, &b.kind, &b.fact))
    });
    RoundTrip {
        counts,
        items,
        contracts_not_compared: 0,
    }
}

fn same_filter(a: &Predicate, b: &Predicate) -> bool {
    a.normalized() == b.normalized()
}

/// Whether `declared` is provably weaker than `expected`: `expected` implies it, and it does not
/// imply `expected`, from the two facts alone. See the module notes.
fn weaker_than(declared: &Fact, expected: &Fact, non_null: &BTreeSet<(String, String)>) -> bool {
    match (declared, expected) {
        (Fact::Unique(d), Fact::Unique(e)) => {
            if d.scope.relation != e.scope.relation {
                return false;
            }
            let same = same_filter(&d.scope.filter, &e.scope.filter);
            let narrower = e.scope.filter.is_always() && !d.scope.filter.is_always();
            if !same && !narrower {
                return false;
            }
            let dc: BTreeSet<&str> = d.columns.iter().map(|c| c.as_str()).collect();
            let ec: BTreeSet<&str> = e.columns.iter().map(|c| c.as_str()).collect();
            if !dc.is_superset(&ec) {
                return false;
            }
            let matching_ok = d.matching == e.matching
                || (d.matching == Matching::Sql && e.matching == Matching::NullSafe);
            if !matching_ok {
                return false;
            }
            let keys_non_null = ec.iter().all(|c| {
                non_null.contains(&(e.scope.relation.as_str().to_string(), (*c).to_string()))
            });
            let matching_strict =
                d.matching == Matching::Sql && e.matching == Matching::NullSafe && !keys_non_null;
            narrower || dc.len() > ec.len() || matching_strict
        }
        (Fact::NotNull(d), Fact::NotNull(e)) => {
            d.scope.relation == e.scope.relation
                && d.column == e.column
                && e.scope.filter.is_always()
                && !d.scope.filter.is_always()
        }
        (Fact::RowPredicate(d), Fact::RowPredicate(e)) => {
            if d.scope.relation != e.scope.relation
                || d.predicate.normalized() != e.predicate.normalized()
            {
                return false;
            }
            let same = same_filter(&d.scope.filter, &e.scope.filter);
            let narrower = e.scope.filter.is_always() && !d.scope.filter.is_always();
            if !same && !narrower {
                return false;
            }
            let unknown_ok = d.unknown == e.unknown
                || (d.unknown == UnknownHandling::Permitted
                    && e.unknown == UnknownHandling::Violates);
            let unknown_strict =
                d.unknown == UnknownHandling::Permitted && e.unknown == UnknownHandling::Violates;
            unknown_ok && (narrower || unknown_strict)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_keys_of_every_shape() {
        let md = "---\nkeys:\n  shop.orders: [order_id]\n  shop.order_items: [[order_id, Line_No]]\n  shop.customers: [customer_id, [email]]\n  shop.stores: store_id\n---\n# Title\n";
        let keys = parse_documented_keys("docs/tables.md", md).unwrap();
        let shape: Vec<(&str, Vec<&str>)> = keys
            .iter()
            .map(|k| {
                (
                    k.table.as_str(),
                    k.columns.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                ("shop.orders", vec!["order_id"]),
                ("shop.order_items", vec!["order_id", "line_no"]),
                ("shop.customers", vec!["customer_id"]),
                ("shop.customers", vec!["email"]),
                ("shop.stores", vec!["store_id"]),
            ]
        );
    }

    #[test]
    fn front_matter_descriptions() {
        let md = "---\nkeys:\n  shop.orders: [id]\ndescriptions:\n  shop.orders: One row per order.\n  shop.items: \"  \"\n---\n";
        let found = parse_documented_descriptions("docs/tables.md", md).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].table, "shop.orders");
        assert_eq!(found[0].text, "One row per order.");
        assert_eq!(found[0].doc, "docs/tables.md");
        assert!(parse_documented_descriptions("a.md", "# no front matter\n")
            .unwrap()
            .is_empty());
        assert!(parse_documented_descriptions("a.yaml", "keys: {}\n")
            .unwrap()
            .is_empty());
        assert!(parse_documented_descriptions("a.yaml", "descriptions: [a]\n").is_err());
        assert!(parse_documented_descriptions("a.yaml", "descriptions: {t: [a]}\n").is_err());
    }

    #[test]
    fn plain_yaml_and_markdown_without_keys() {
        let yaml = "keys:\n  shop.orders: [order_id]\n";
        assert_eq!(parse_documented_keys("keys.yaml", yaml).unwrap().len(), 1);
        assert!(parse_documented_keys("a.md", "# no front matter\n")
            .unwrap()
            .is_empty());
        assert!(parse_documented_keys("a.md", "---\ntitle: x\n---\n")
            .unwrap()
            .is_empty());
        assert!(parse_documented_keys("a.yaml", "title: x\n")
            .unwrap()
            .is_empty());
        // An unterminated block is not front matter.
        assert!(parse_documented_keys("a.md", "---\nkeys: {}\n")
            .unwrap()
            .is_empty());
        // CRLF is read as LF.
        let crlf = "---\r\nkeys:\r\n  t: [a]\r\n---\r\n";
        assert_eq!(parse_documented_keys("a.md", crlf).unwrap().len(), 1);
    }

    #[test]
    fn malformed_keys_are_errors_that_name_no_content() {
        let cases = [
            ("a.yaml", "keys: [a]\n"),
            ("a.yaml", "keys:\n  t: 5\n"),
            ("a.yaml", "keys:\n  t: [[]]\n"),
            ("a.yaml", "keys:\n  t: [[a, 1]]\n"),
            ("a.yaml", "keys: {\n"),
        ];
        for (doc, text) in cases {
            let err = parse_documented_keys(doc, text).unwrap_err();
            assert!(!err.to_string().contains("5"), "{err}");
        }
    }
}
