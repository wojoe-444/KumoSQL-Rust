//! Tags: KumoSQL's own labels on anything that lives inside a dataset.
//!
//! An *object* is a table, view, function, procedure, or a Dataform model or declaration, named
//! `project.dataset.name`. Tags come from two places, kept apart:
//!
//! * **manual tags**, added and removed by hand (section `tags` of `state.json`);
//! * **tag rules**, "objects matching <rule> get tag <X>" (section `tag_rules`), evaluated over the
//!   objects known right now: the loaded project and the *saved* BigQuery catalog listing. Nothing
//!   here calls BigQuery.
//!
//! Tags are metadata of this tool only; they are never written back to BigQuery. Matching ignores
//! case. A tag rule cannot use `tag` (its own output) nor `catalog` (a catalog rule can use tags).
//!
//! For inline analysis, pass [objects_sql] or [collect_objects] results to [ObjectRules::new].
//! Populate only the rules, manual tags, scopes or source tables you need. The same inputs
//! work with [crate::catalogs::evaluate_in] and [crate::catalogs::preview_in].

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Pipeline;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::data_sources::{JoinIndex, JoinedSources};
use crate::scopes::{self, Rule, ScopeLookup, ValueSource, OBJECT_FIELDS};
use crate::util::{fold, quoted};
use crate::workspace::Workspace;

pub const MANUAL_SECTION: &str = "tags";
pub const RULES_SECTION: &str = "tag_rules";
pub const MAX_TAG_LENGTH: usize = 60;
pub const MAX_RULES: usize = 200;
pub const MAX_TAGS_PER_OBJECT: usize = 50;
pub const MAX_KEYS_PER_REQUEST: usize = 5000;
pub const RESERVED_FIELDS: &[&str] = &["tag", "tags"];

/// A normalized object name.
pub fn norm(key: &str) -> String {
    fold(key.trim())
}

/// A tag name, tidied: control characters and runs of whitespace collapsed, 1 to 60 characters.
pub fn parse_tag(value: &Value) -> Result<String, String> {
    let Some(text) = value.as_str() else {
        return Err("a tag must be text".into());
    };
    let control = Regex::new(r"[\x00-\x1f\x7f]").expect("valid regex");
    let text = control
        .replace_all(text, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return Err("a tag cannot be empty".into());
    }
    if text.chars().count() > MAX_TAG_LENGTH {
        return Err(format!("a tag can be at most {MAX_TAG_LENGTH} characters"));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------------- objects

/// One object tags can apply to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Object {
    /// The display key (`project.dataset.name`).
    pub key: String,
    /// Other normalized names the object goes by (a Dataform model key without the project).
    pub aliases: BTreeSet<String>,
    /// Where the object is known from: `dataform`, `bigquery` or both.
    pub sources: Vec<String>,
    /// The rule fields (see [`OBJECT_FIELDS`]).
    pub fields: Map<String, Value>,
}

impl Object {
    /// The record rules are evaluated on.
    pub fn record(&self) -> Map<String, Value> {
        let mut record = self.fields.clone();
        record.insert("source".into(), json!(self.sources));
        record
    }
}

/// Objects by normalized `project.dataset.name`.
pub type Objects = BTreeMap<String, Object>;

/// One entry of the saved BigQuery catalog listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogTable {
    pub project: String,
    pub dataset: String,
    pub name: String,
    /// BigQuery's object type (`TABLE`, `VIEW`, `UDF`, ...).
    pub kind: String,
}

/// The tables and routines the saved catalog cache holds for the chosen projects. Read from the
/// cache only (no request is made).
pub fn saved_catalog_tables(ws: &Workspace, catalog: &kumosql_bq::Catalog) -> Vec<CatalogTable> {
    let mut out = Vec::new();
    for project in kumosql_bq::catalog::selected_projects(ws.state()) {
        let Some(datasets) = catalog.peek(&kumosql_bq::catalog::datasets_key(&project)) else {
            continue;
        };
        for dataset in datasets
            .data
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = dataset.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(tables) = catalog.peek(&kumosql_bq::catalog::tables_key(&project, id)) else {
                continue;
            };
            for item in tables
                .data
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = item.get("id").and_then(Value::as_str) {
                    out.push(CatalogTable {
                        project: project.clone(),
                        dataset: id.to_string(),
                        name: name.to_string(),
                        kind: item
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("TABLE")
                            .to_string(),
                    });
                }
            }
        }
    }
    out
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(".")
}

fn base_record(project: &str, dataset: &str, name: &str) -> Map<String, Value> {
    let mut record = Map::new();
    record.insert("project".into(), json!(project));
    record.insert("dataset".into(), json!(dataset));
    record.insert("schema".into(), json!(dataset));
    record.insert("name".into(), json!(name));
    record.insert("table".into(), json!(name));
    record.insert("full_name".into(), json!(join(&[project, dataset, name])));
    record
}

fn add(
    objects: &mut Objects,
    key: &str,
    record: Map<String, Value>,
    source: &str,
    from_bigquery: bool,
    aliases: &[&str],
) {
    let slot = objects.entry(norm(key)).or_insert_with(|| Object {
        key: key.to_string(),
        ..Object::default()
    });
    if !slot.sources.iter().any(|s| s == source) {
        slot.sources.push(source.to_string());
    }
    for (field, value) in record {
        let blank = value.is_null() || value.as_str() == Some("");
        if !blank && (!slot.fields.contains_key(&field) || (field == "type" && from_bigquery)) {
            slot.fields.insert(field, value);
        }
    }
    for alias in aliases {
        if !alias.is_empty() && norm(alias) != norm(key) {
            slot.aliases.insert(norm(alias));
        }
    }
}

/// Collect model objects directly from inline (name, SQL) pairs.
pub fn objects_sql(
    queries: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
) -> Objects {
    collect_objects(Some(&Pipeline::from_queries(queries, None)), &[])
}

/// Every object tags can apply to: the models and declarations of `pipeline` and the saved catalog
/// listing. An object named without its project (a Dataform model) is folded into the one BigQuery
/// object it must be, only when exactly one matches.
pub fn collect_objects(pipeline: Option<&Pipeline>, catalog: &[CatalogTable]) -> Objects {
    let mut objects = Objects::new();
    if let Some(pipeline) = pipeline {
        let dp = pipeline.default_project.as_str();
        let dd = pipeline.default_dataset.as_str();
        for (key, model) in &pipeline.models {
            let target = &model.target;
            let project = if target.database.is_empty() {
                dp
            } else {
                &target.database
            };
            let dataset = if target.schema.is_empty() {
                dd
            } else {
                &target.schema
            };
            let mut record = base_record(project, dataset, &target.name);
            record.insert("kind".into(), json!(model.kind.as_str()));
            record.insert("path".into(), json!(model.path));
            record.insert("model".into(), json!(key));
            record.insert("type".into(), json!(model.kind.as_str().to_uppercase()));
            add(
                &mut objects,
                &join(&[project, dataset, &target.name]),
                record,
                "dataform",
                false,
                &[key],
            );
        }
        for (key, target) in &pipeline.sources {
            let project = if target.database.is_empty() {
                dp
            } else {
                &target.database
            };
            let dataset = if target.schema.is_empty() {
                dd
            } else {
                &target.schema
            };
            let mut record = base_record(project, dataset, &target.name);
            record.insert("kind".into(), json!("declaration"));
            record.insert("type".into(), json!("DECLARATION"));
            add(
                &mut objects,
                &join(&[project, dataset, &target.name]),
                record,
                "dataform",
                false,
                &[key],
            );
        }
    }
    for item in catalog {
        let mut record = base_record(&item.project, &item.dataset, &item.name);
        record.insert("type".into(), json!(item.kind));
        add(
            &mut objects,
            &join(&[&item.project, &item.dataset, &item.name]),
            record,
            "bigquery",
            true,
            &[],
        );
    }
    merge_partial_names(objects)
}

fn merge_partial_names(mut objects: Objects) -> Objects {
    let full: Vec<String> = objects
        .keys()
        .filter(|k| k.matches('.').count() >= 2)
        .cloned()
        .collect();
    let mut tails: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in &full {
        let parts: Vec<&str> = key.split('.').collect();
        for size in [1usize, 2] {
            if parts.len() >= size {
                tails
                    .entry(parts[parts.len() - size..].join("."))
                    .or_default()
                    .push(key.clone());
            }
        }
    }
    let partial: Vec<String> = objects
        .keys()
        .filter(|k| k.matches('.').count() < 2)
        .cloned()
        .collect();
    for key in partial {
        let matches: Vec<String> = tails
            .get(&key)
            .into_iter()
            .flatten()
            .filter(|m| objects[*m].sources.iter().any(|s| s == "bigquery"))
            .cloned()
            .collect();
        if matches.len() != 1 {
            continue;
        }
        let Some(part) = objects.remove(&key) else {
            continue;
        };
        let target = objects.get_mut(&matches[0]).expect("a matched object");
        for source in part.sources {
            if !target.sources.contains(&source) {
                target.sources.push(source);
            }
        }
        target.aliases.extend(part.aliases);
        for (field, value) in part.fields {
            let blank = value.is_null() || value.as_str() == Some("");
            if field != "type" && !blank {
                target.fields.entry(field).or_insert(value);
            }
        }
        target.aliases.insert(key);
    }
    objects
}

/// Rule records of `objects`, joined to the rows of data sources with a `full_name` column.
pub fn rule_records(ws: &Workspace, objects: &Objects) -> BTreeMap<String, Map<String, Value>> {
    rule_records_from(objects, &crate::data_sources::join_index(ws))
}

/// Join the supplied source rows to object records.
pub fn rule_records_from(
    objects: &Objects,
    index: &JoinIndex,
) -> BTreeMap<String, Map<String, Value>> {
    objects
        .iter()
        .map(|(key, object)| {
            let mut record = object.record();
            if !index.is_empty() {
                let full = record
                    .get(crate::data_sources::JOIN_FIELD)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| key.clone());
                let extra = crate::data_sources::extra_fields(index, &full, &record);
                record.extend(extra);
            }
            (key.clone(), record)
        })
        .collect()
}

// ---------------------------------------------------------------------------------- rules

/// A tag rule: a tag and the rule that assigns it.
#[derive(Debug, Clone, PartialEq)]
pub struct TagRule {
    pub tag: String,
    pub rule: Rule,
}

impl TagRule {
    pub fn to_json(&self) -> Value {
        json!({"tag": self.tag, "rule": self.rule.to_json()})
    }

    pub fn describe(&self) -> String {
        self.rule.describe()
    }
}

/// Validate one `{"tag", "rule"}` pair.
pub fn parse_tag_rule(data: &Value) -> Result<TagRule, String> {
    let Some(map) = data.as_object() else {
        return Err("a tag rule must be an object".into());
    };
    let tag = parse_tag(map.get("tag").unwrap_or(&Value::Null))?;
    let rule =
        scopes::parse_rule(map.get("rule").unwrap_or(&Value::Null)).map_err(|e| e.to_string())?;
    Ok(TagRule { tag, rule })
}

/// The rule with scopes inlined, after checking it can run on objects.
pub fn check_rule(ws: &Workspace, rule: &Rule, lookup: &ScopeLookup) -> Result<Rule, String> {
    check_rule_with(rule, lookup, &crate::data_sources::tag_fields(ws))
}

/// Expand references and validate a tag rule against built-in and joined fields.
pub fn check_rule_with(
    rule: &Rule,
    lookup: &ScopeLookup,
    extra_fields: &[String],
) -> Result<Rule, String> {
    let expanded = scopes::expand_rule(rule, lookup, &[]).map_err(|e| e.to_string())?;
    let used = expanded.fields();
    let head = |name: &str| fold(name.split('.').next().unwrap_or(name));
    if let Some(banned) = used
        .iter()
        .find(|n| RESERVED_FIELDS.contains(&head(n).as_str()))
    {
        return Err(format!(
            "a tag rule cannot use {}: tags are what the rule produces",
            quoted(banned)
        ));
    }
    if used.iter().any(|n| head(n) == "catalog") {
        return Err("a tag rule cannot use 'catalog': a catalog rule can use tags".into());
    }
    let fields: Vec<String> = OBJECT_FIELDS
        .iter()
        .map(|s| s.to_string())
        .chain(extra_fields.iter().cloned())
        .collect();
    let known: BTreeSet<String> = fields.iter().map(|f| fold(f)).collect();
    if let Some(missing) = used.iter().find(|n| !known.contains(&fold(n))) {
        return Err(format!(
            "objects have no field {}. Fields a tag rule can use: {}",
            quoted(missing),
            fields.join(", ")
        ));
    }
    for name in rule.references() {
        if let Some(target) = lookup.get(&fold(&name)) {
            if !target.applies_to_domain("bigquery") {
                return Err(format!(
                    "scope {} does not apply to BigQuery tables",
                    quoted(&target.name)
                ));
            }
        }
    }
    Ok(expanded)
}

/// The saved tag rules in order (a stored rule that no longer parses is skipped).
pub fn list_rules(ws: &Workspace) -> Vec<TagRule> {
    ws.section(RULES_SECTION, json!([]))
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| parse_tag_rule(item).ok())
        .collect()
}

/// Replace the saved tag rules; each must be able to run on objects.
pub fn save_rules(ws: &Workspace, items: &Value) -> Result<Vec<TagRule>, String> {
    let Some(items) = items.as_array() else {
        return Err("tag rules must be a list".into());
    };
    if items.len() > MAX_RULES {
        return Err(format!("at most {MAX_RULES} tag rules can be saved"));
    }
    let rules = items
        .iter()
        .map(parse_tag_rule)
        .collect::<Result<Vec<_>, _>>()?;
    let lookup = scopes::saved_lookup(ws);
    for (index, item) in rules.iter().enumerate() {
        check_rule(ws, &item.rule, &lookup)
            .map_err(|e| format!("rule {} (tag {}): {e}", index + 1, quoted(&item.tag)))?;
    }
    ws.set_section(
        RULES_SECTION,
        Value::Array(rules.iter().map(TagRule::to_json).collect()),
    )?;
    Ok(rules)
}

/// Normalized keys of the objects a tag rule matches.
pub fn evaluate_rule(
    ws: &Workspace,
    rule: &TagRule,
    records: &BTreeMap<String, Map<String, Value>>,
    lookup: &ScopeLookup,
    values: &dyn ValueSource,
) -> Result<Vec<String>, String> {
    evaluate_rule_with(
        rule,
        records,
        lookup,
        values,
        &crate::data_sources::tag_fields(ws),
    )
}

/// Evaluate a tag rule against caller-supplied records and joined field names.
pub fn evaluate_rule_with(
    rule: &TagRule,
    records: &BTreeMap<String, Map<String, Value>>,
    lookup: &ScopeLookup,
    values: &dyn ValueSource,
    extra_fields: &[String],
) -> Result<Vec<String>, String> {
    let expanded = check_rule_with(&rule.rule, lookup, extra_fields)?;
    let mut out = Vec::new();
    for (key, record) in records {
        if scopes::evaluate_rule(&expanded, record, values).map_err(|e| e.to_string())? {
            out.push(key.clone());
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------- manual

/// Manual tag names by normalized object key.
pub type ManualTags = BTreeMap<String, Vec<String>>;

fn manual(ws: &Workspace) -> ManualTags {
    let stored = ws.section(MANUAL_SECTION, json!({}));
    let mut out = BTreeMap::new();
    for (key, names) in stored.as_object().into_iter().flatten() {
        if let Some(names) = names.as_array() {
            out.insert(
                key.clone(),
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            );
        }
    }
    out
}

/// Casing already in use for each tag (rules first, then manual), so `retired` reuses `Retired`.
fn canonical(rules: &[TagRule], manual: &ManualTags, names: &[String]) -> BTreeMap<String, String> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for item in rules {
        seen.entry(fold(&item.tag))
            .or_insert_with(|| item.tag.clone());
    }
    for tags in manual.values() {
        for name in tags {
            seen.entry(fold(name)).or_insert_with(|| name.clone());
        }
    }
    for name in names {
        seen.entry(fold(name)).or_insert_with(|| name.clone());
    }
    seen
}

/// Normalize requested object names, mapping aliases (a short model key) to the full name.
pub fn resolve_keys(keys: &[Value], objects: &Objects) -> Result<Vec<String>, String> {
    let aliases: BTreeMap<&String, &String> = objects
        .iter()
        .flat_map(|(key, object)| object.aliases.iter().map(move |a| (a, key)))
        .collect();
    let mut resolved: Vec<String> = Vec::new();
    for key in keys {
        let text = match key.as_str() {
            Some(text) if !text.trim().is_empty() && text.chars().count() <= 1024 => text,
            _ => return Err("every object needs a name".into()),
        };
        let mut name = norm(text);
        if !objects.contains_key(&name) {
            if let Some(full) = aliases.get(&name) {
                name = (*full).clone();
            }
        }
        crate::util::push_unique(&mut resolved, name);
    }
    if resolved.is_empty() {
        return Err("choose at least one object".into());
    }
    if resolved.len() > MAX_KEYS_PER_REQUEST {
        return Err(format!(
            "tag at most {MAX_KEYS_PER_REQUEST} objects at once"
        ));
    }
    Ok(resolved)
}

/// Add and remove manual tags on several objects at once.
pub fn change_manual(
    ws: &Workspace,
    keys: &[Value],
    add_tags: &[Value],
    remove_tags: &[Value],
    objects: &Objects,
) -> Result<(), String> {
    let saved = changed_manual(
        manual(ws),
        &list_rules(ws),
        keys,
        add_tags,
        remove_tags,
        objects,
    )?;
    ws.set_section(MANUAL_SECTION, json!(saved))
}

/// Apply edits to an in-memory set of manual tags, resolving aliases and preserving tag casing.
pub fn changed_manual(
    mut saved: ManualTags,
    rules: &[TagRule],
    keys: &[Value],
    add_tags: &[Value],
    remove_tags: &[Value],
    objects: &Objects,
) -> Result<ManualTags, String> {
    let added = add_tags
        .iter()
        .map(parse_tag)
        .collect::<Result<Vec<_>, _>>()?;
    let removed: BTreeSet<String> = remove_tags
        .iter()
        .map(|t| parse_tag(t).map(|t| fold(&t)))
        .collect::<Result<_, _>>()?;
    if added.is_empty() && removed.is_empty() {
        return Err("name a tag to add or remove".into());
    }
    let targets = resolve_keys(keys, objects)?;
    let names = canonical(rules, &saved, &added);
    for key in targets {
        let mut current: Vec<String> = saved
            .get(&key)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|n| !removed.contains(&fold(n)))
            .collect();
        for name in &added {
            let canonical = names
                .get(&fold(name))
                .cloned()
                .unwrap_or_else(|| name.clone());
            if !current.iter().any(|c| fold(c) == fold(&canonical)) {
                current.push(canonical);
            }
        }
        if current.len() > MAX_TAGS_PER_OBJECT {
            return Err(format!(
                "an object can have at most {MAX_TAGS_PER_OBJECT} tags"
            ));
        }
        if current.is_empty() {
            saved.remove(&key);
        } else {
            saved.insert(key, current);
        }
    }
    Ok(saved)
}

// ---------------------------------------------------------------------------------- results

/// Manual and rule tags of one object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Assigned {
    pub manual: Vec<String>,
    pub rules: Vec<String>,
}

impl Assigned {
    pub fn all(&self) -> Vec<String> {
        crate::util::dedup_keep_order(self.manual.iter().chain(&self.rules).cloned())
    }
}

/// Inputs for tag and catalog rules. Start with [ObjectRules::new] and supply only
/// what your rules use. No query runs unless you explicitly set a value source.
pub struct ObjectRules<'a> {
    pub objects: &'a Objects,
    pub rules: Vec<TagRule>,
    pub manual: ManualTags,
    pub lookup: ScopeLookup,
    pub sources: JoinedSources,
    pub values: &'a dyn ValueSource,
}

impl<'a> ObjectRules<'a> {
    pub fn new(objects: &'a Objects) -> Self {
        Self {
            objects,
            rules: Vec::new(),
            manual: ManualTags::new(),
            lookup: ScopeLookup::new(),
            sources: JoinedSources::default(),
            values: &scopes::NoQueries,
        }
    }

    pub(crate) fn saved(ws: &Workspace, objects: &'a Objects, values: &'a dyn ValueSource) -> Self {
        Self {
            objects,
            rules: list_rules(ws),
            manual: manual(ws),
            lookup: scopes::saved_lookup(ws),
            sources: JoinedSources::saved(ws),
            values,
        }
    }
}

/// Tags per object and one status row per saved rule.
pub fn assign(
    ws: &Workspace,
    objects: &Objects,
    values: &dyn ValueSource,
) -> (BTreeMap<String, Assigned>, Vec<Value>) {
    ObjectRules::saved(ws, objects, values).assign()
}

/// Everything the pages need: tags per object, the tags in use, and how each rule did.
pub fn snapshot(ws: &Workspace, objects: &Objects, values: &dyn ValueSource) -> Value {
    ObjectRules::saved(ws, objects, values).snapshot()
}

/// Every tag (manual and from rules) by normalized object name and alias, for the scope field `tag`.
pub fn tag_lookup(
    ws: &Workspace,
    objects: &Objects,
    values: &dyn ValueSource,
) -> BTreeMap<String, Vec<String>> {
    ObjectRules::saved(ws, objects, values).tag_lookup()
}

/// Every tag of each object in `objects`, by normalized object name.
pub fn tags_by_object(
    ws: &Workspace,
    objects: &Objects,
    values: &dyn ValueSource,
) -> BTreeMap<String, Vec<String>> {
    ObjectRules::saved(ws, objects, values).tags_by_object()
}

/// How many objects a rule would tag right now, with a few examples; nothing is saved.
pub fn preview_rule(
    ws: &Workspace,
    data: &Value,
    objects: &Objects,
    values: &dyn ValueSource,
    limit: usize,
) -> Result<Value, String> {
    let item = parse_tag_rule(data)?;
    ObjectRules::saved(ws, objects, values).preview_rule(&item, limit)
}

impl ObjectRules<'_> {
    /// Manual and computed tags per object and one status row per rule.
    pub fn assign(&self) -> (BTreeMap<String, Assigned>, Vec<Value>) {
        self.assign_to(&rule_records_from(self.objects, &self.sources.index))
    }

    pub(crate) fn assign_to(
        &self,
        records: &BTreeMap<String, Map<String, Value>>,
    ) -> (BTreeMap<String, Assigned>, Vec<Value>) {
        let names = canonical(&self.rules, &self.manual, &[]);
        let mut assigned: BTreeMap<String, Assigned> = BTreeMap::new();
        for (key, tags) in &self.manual {
            assigned.insert(
                key.clone(),
                Assigned {
                    manual: tags
                        .iter()
                        .map(|t| names.get(&fold(t)).cloned().unwrap_or_else(|| t.clone()))
                        .collect(),
                    rules: Vec::new(),
                },
            );
        }
        let fields = self.sources.tag_fields();
        let mut status = Vec::new();
        for (index, item) in self.rules.iter().enumerate() {
            let (matches, error) =
                match evaluate_rule_with(item, records, &self.lookup, self.values, &fields) {
                    Ok(m) => (m, None),
                    Err(e) => (Vec::new(), Some(e)),
                };
            for key in &matches {
                let slot = assigned.entry(key.clone()).or_default();
                crate::util::push_unique(&mut slot.rules, item.tag.clone());
            }
            status.push(json!({
                "index": index, "tag": item.tag, "description": item.describe(),
                "matched": matches.len(), "error": error,
            }));
        }
        (assigned, status)
    }

    /// Per-object tags, counts, aliases, and rule results.
    pub fn snapshot(&self) -> Value {
        let objects = self.objects;
        let (assigned, status) = self.assign();
        let mut counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
        for slot in assigned.values() {
            for name in slot.all() {
                counts.entry(fold(&name)).or_insert((name, 0)).1 += 1;
            }
        }
        for item in &self.rules {
            counts
                .entry(fold(&item.tag))
                .or_insert_with(|| (item.tag.clone(), 0));
        }
        let mut tags: Vec<(String, usize)> = counts.into_values().collect();
        tags.sort_by_key(|(t, _)| fold(t));
        let aliases: BTreeMap<&String, &String> = objects
            .iter()
            .flat_map(|(key, o)| o.aliases.iter().map(move |a| (a, key)))
            .collect();
        json!({
            "objects": assigned.iter()
                .filter(|(_, s)| !s.manual.is_empty() || !s.rules.is_empty())
                .map(|(k, s)| (k.clone(), json!({"manual": s.manual, "rules": s.rules})))
                .collect::<Map<String, Value>>(),
            "aliases": aliases,
            "tags": tags.into_iter().map(|(t, c)| json!({"tag": t, "count": c})).collect::<Vec<_>>(),
            "rules": status,
            "known_objects": objects.len(),
        })
    }

    /// Tags by normalized object name and alias, for use in a scope record.
    pub fn tag_lookup(&self) -> BTreeMap<String, Vec<String>> {
        let objects = self.objects;
        let (assigned, _) = self.assign();
        let mut result = BTreeMap::new();
        for (key, slot) in assigned {
            let tags = slot.all();
            if tags.is_empty() {
                continue;
            }
            if let Some(object) = objects.get(&key) {
                for alias in &object.aliases {
                    result.insert(alias.clone(), tags.clone());
                }
            }
            result.insert(key, tags);
        }
        result
    }

    /// Tags by normalized object name, without aliases.
    pub fn tags_by_object(&self) -> BTreeMap<String, Vec<String>> {
        self.assign()
            .0
            .into_iter()
            .map(|(k, s)| (k, s.all()))
            .collect()
    }

    /// Preview a tag rule without adding it to the set.
    pub fn preview_rule(&self, item: &TagRule, limit: usize) -> Result<Value, String> {
        let objects = self.objects;
        let records = rule_records_from(objects, &self.sources.index);
        let matches = evaluate_rule_with(
            item,
            &records,
            &self.lookup,
            self.values,
            &self.sources.tag_fields(),
        )?;
        Ok(json!({
            "matched": matches.len(), "of": objects.len(),
            "examples": matches.iter().take(limit).map(|k| objects[k].key.clone()).collect::<Vec<_>>(),
        }))
    }
}
