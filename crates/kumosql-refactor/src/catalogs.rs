//! Catalogs: the tables, views, functions and procedures a team owns.
//!
//! A catalog is a name plus a rule, exactly like a scope or a tag rule, over the objects known right
//! now ([`crate::tags::collect_objects`]). The rule can use `tag` but not `catalog` (that is what it
//! produces). The built-in catalog `Dataform repository` holds every model of the loaded repository.
//! Catalogs are saved in the `catalogs` section; the *active* ones (`catalogs_active`, default the
//! built-in one) are what the graph, impact and cost pages treat as "ours".

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::Pipeline;
use serde_json::{json, Map, Value};

use crate::scopes::{self, Rule, ScopeLookup, ValueSource, OBJECT_FIELDS};
use crate::tags::{self, ObjectRules, Objects};
use crate::util::{fold, quoted};
use crate::workspace::Workspace;

pub const SECTION: &str = "catalogs";
pub const ACTIVE_SECTION: &str = "catalogs_active";
pub const DEFAULT: &str = "Dataform repository";
pub const MAX_CATALOGS: usize = 100;
pub const MAX_NAME: usize = 80;
pub const RESERVED_FIELDS: &[&str] = &["catalog", "catalogs"];

/// Models and tables the repository builds (declarations are tables it only reads).
pub fn default_rule() -> Rule {
    scopes::parse_rule(&json!({"all": [
        {"field": "source", "op": "eq", "value": "dataform"},
        {"field": "type", "op": "ne", "value": "DECLARATION"},
    ]}))
    .expect("the built-in rule parses")
}

/// One catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog {
    pub name: String,
    pub rule: Rule,
    pub builtin: bool,
}

impl Catalog {
    /// The built-in catalog of models, including inline SQL models.
    pub fn builtin() -> Self {
        Self {
            name: DEFAULT.into(),
            rule: default_rule(),
            builtin: true,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "rule": self.rule.to_json()})
    }

    pub fn describe(&self) -> String {
        self.rule.describe()
    }
}

/// Validate one `{"name", "rule"}` pair.
pub fn parse_catalog(data: &Value) -> Result<Catalog, String> {
    let Some(map) = data.as_object() else {
        return Err("a catalog must be an object".into());
    };
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .map(|n| n.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|n| !n.is_empty())
        .ok_or("a catalog needs a name")?;
    if name.chars().count() > MAX_NAME {
        return Err(format!(
            "a catalog name can be at most {MAX_NAME} characters"
        ));
    }
    let rule =
        scopes::parse_rule(map.get("rule").unwrap_or(&Value::Null)).map_err(|e| e.to_string())?;
    Ok(Catalog {
        name,
        rule,
        builtin: false,
    })
}

/// The rule with scopes inlined, after checking it can run on objects.
pub fn check_rule(ws: &Workspace, rule: &Rule, lookup: &ScopeLookup) -> Result<Rule, String> {
    check_rule_with(rule, lookup, &crate::data_sources::tag_fields(ws))
}

/// Expand references and validate a catalog rule against built-in and joined fields.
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
            "a catalog rule cannot use {}: catalogs are what the rule produces",
            quoted(banned)
        ));
    }
    let fields: Vec<String> = OBJECT_FIELDS
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once("tag".to_string()))
        .chain(extra_fields.iter().cloned())
        .collect();
    let known: BTreeSet<String> = fields.iter().map(|f| fold(f)).collect();
    if let Some(missing) = used
        .iter()
        .find(|n| !known.contains(&fold(n)) && !known.contains(&head(n)))
    {
        return Err(format!(
            "objects have no field {}. Fields a catalog rule can use: {}",
            quoted(missing),
            fields.join(", ")
        ));
    }
    Ok(expanded)
}

/// The saved catalogs in order, after the built-in one (when `builtin`).
pub fn list_catalogs(ws: &Workspace, builtin: bool) -> Vec<Catalog> {
    let mut found: Vec<Catalog> = ws
        .section(SECTION, json!([]))
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| parse_catalog(item).ok())
        .filter(|c| fold(&c.name) != fold(DEFAULT))
        .collect();
    if builtin {
        found.insert(0, Catalog::builtin());
    }
    found
}

fn stored_active(ws: &Workspace) -> Vec<String> {
    match ws.state().get_section(ACTIVE_SECTION) {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => vec![DEFAULT.to_string()],
    }
}

/// Replace the saved catalogs (the built-in one is never stored); returns the list as listed.
pub fn save_catalogs(ws: &Workspace, items: &Value) -> Result<Vec<Catalog>, String> {
    let Some(items) = items.as_array() else {
        return Err("catalogs must be a list".into());
    };
    if items.len() > MAX_CATALOGS {
        return Err(format!("at most {MAX_CATALOGS} catalogs can be saved"));
    }
    let parsed = items
        .iter()
        .map(parse_catalog)
        .collect::<Result<Vec<_>, _>>()?;
    let names: Vec<String> = parsed.iter().map(|c| fold(&c.name)).collect();
    if names.contains(&fold(DEFAULT)) {
        return Err(format!("“{DEFAULT}” is built in and cannot be redefined"));
    }
    if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return Err("catalog names must be unique".into());
    }
    let lookup = scopes::saved_lookup(ws);
    for item in &parsed {
        check_rule(ws, &item.rule, &lookup)
            .map_err(|e| format!("catalog {}: {e}", quoted(&item.name)))?;
    }
    ws.set_section(
        SECTION,
        Value::Array(parsed.iter().map(Catalog::to_json).collect()),
    )?;
    let before = stored_active(ws);
    let keep: Vec<String> = before
        .iter()
        .filter(|n| names.contains(&fold(n)) || fold(n) == fold(DEFAULT))
        .cloned()
        .collect();
    if keep != before {
        ws.set_section(ACTIVE_SECTION, json!(keep))?;
    }
    Ok(list_catalogs(ws, true))
}

/// Names of the active catalogs in listed order; the built-in one when none was chosen.
pub fn active_names(ws: &Workspace) -> Vec<String> {
    let wanted: BTreeSet<String> = stored_active(ws).iter().map(|n| fold(n)).collect();
    let names: Vec<String> = list_catalogs(ws, true)
        .into_iter()
        .filter(|c| wanted.contains(&fold(&c.name)))
        .map(|c| c.name)
        .collect();
    if names.is_empty() {
        vec![DEFAULT.to_string()]
    } else {
        names
    }
}

pub fn set_active(ws: &Workspace, names: &Value) -> Result<Vec<String>, String> {
    let Some(items) = names.as_array().filter(|a| a.iter().all(Value::is_string)) else {
        return Err("active catalogs must be a list of names".into());
    };
    let known: BTreeMap<String, String> = list_catalogs(ws, true)
        .into_iter()
        .map(|c| (fold(&c.name), c.name))
        .collect();
    let wanted: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
    if let Some(missing) = wanted.iter().find(|n| !known.contains_key(&fold(n))) {
        return Err(format!("no catalog named {}", quoted(missing)));
    }
    if wanted.is_empty() {
        return Err("at least one catalog must be active".into());
    }
    ws.set_section(
        ACTIVE_SECTION,
        json!(wanted
            .iter()
            .map(|n| known[&fold(n)].clone())
            .collect::<Vec<_>>()),
    )?;
    Ok(active_names(ws))
}

// ---------------------------------------------------------------------------------- evaluation

/// Members of one catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Members {
    pub name: String,
    pub keys: BTreeSet<String>,
    pub error: Option<String>,
}

fn records(inputs: &ObjectRules<'_>) -> BTreeMap<String, Map<String, Value>> {
    let mut records = tags::rule_records_from(inputs.objects, &inputs.sources.index);
    let (assigned, _) = inputs.assign_to(&records);
    for (key, record) in &mut records {
        record.insert(
            "tag".into(),
            json!(assigned
                .get(key)
                .map(tags::Assigned::all)
                .unwrap_or_default()),
        );
    }
    records
}

/// Members of every catalog; a catalog whose rule cannot run has no keys and says why.
pub fn evaluate(ws: &Workspace, objects: &Objects, values: &dyn ValueSource) -> Vec<Members> {
    evaluate_in(
        &ObjectRules::saved(ws, objects, values),
        &list_catalogs(ws, true),
    )
}

/// Evaluate exactly the supplied catalogs, in order. Include [Catalog::builtin] if desired.
/// A failed rule reports an error and never returns partial membership.
pub fn evaluate_in(inputs: &ObjectRules<'_>, catalogs: &[Catalog]) -> Vec<Members> {
    let records = records(inputs);
    let fields = inputs.sources.tag_fields();
    catalogs
        .iter()
        .map(|catalog| {
            let mut row = Members {
                name: catalog.name.clone(),
                keys: BTreeSet::new(),
                error: None,
            };
            match check_rule_with(&catalog.rule, &inputs.lookup, &fields) {
                Ok(expanded) => {
                    for (key, record) in &records {
                        match scopes::evaluate_rule(&expanded, record, inputs.values) {
                            Ok(true) => {
                                row.keys.insert(key.clone());
                            }
                            Ok(false) => {}
                            Err(e) => {
                                row.keys.clear();
                                row.error = Some(e.to_string());
                                break;
                            }
                        }
                    }
                }
                Err(e) => row.error = Some(e),
            }
            row
        })
        .collect()
}

/// Normalized names of every object in any of the catalogs `names`.
pub fn members(
    ws: &Workspace,
    names: &[String],
    objects: &Objects,
    values: &dyn ValueSource,
) -> Result<BTreeSet<String>, String> {
    members_from(&evaluate(ws, objects, values), names)
}

/// Union selected catalogs from a previous evaluation, reporting missing or failed catalogs.
pub fn members_from(rows: &[Members], names: &[String]) -> Result<BTreeSet<String>, String> {
    let mut found = BTreeSet::new();
    for name in names {
        let row = rows
            .iter()
            .find(|r| fold(&r.name) == fold(name))
            .ok_or_else(|| format!("no catalog named {}", quoted(name)))?;
        if let Some(error) = &row.error {
            return Err(error.clone());
        }
        found.extend(row.keys.iter().cloned());
    }
    Ok(found)
}

/// What the active catalogs own, looked up by any name an object goes by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owned {
    pub names: BTreeSet<String>,
    pub catalogs: Vec<String>,
    pub everything: bool,
}

impl Owned {
    /// Owns every object (no catalog filtering).
    pub fn everything() -> Self {
        Owned {
            names: BTreeSet::new(),
            catalogs: Vec::new(),
            everything: true,
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.everything || self.names.contains(&tags::norm(name))
    }
}

/// The objects the active catalogs own, with their aliases (so a model key matches too).
pub fn owned(ws: &Workspace, objects: &Objects, values: &dyn ValueSource) -> Owned {
    owned_from(&evaluate(ws, objects, values), &active_names(ws), objects)
}

/// Resolve ownership for selected catalogs, including aliases. As with [owned], a failed
/// catalog contributes no keys. Use [members_from] to check errors explicitly.
pub fn owned_from(rows: &[Members], catalogs: &[String], objects: &Objects) -> Owned {
    let active: BTreeSet<String> = catalogs.iter().map(|n| fold(n)).collect();
    let mut names = BTreeSet::new();
    for row in rows.iter().filter(|r| active.contains(&fold(&r.name))) {
        for key in &row.keys {
            names.insert(key.clone());
            if let Some(object) = objects.get(key) {
                names.extend(object.aliases.iter().cloned());
            }
        }
    }
    Owned {
        names,
        catalogs: catalogs.to_vec(),
        everything: false,
    }
}

/// Keys of the models the active catalogs own, or `None` when that is every model.
pub fn model_keys(
    ws: &Workspace,
    pipeline: &Pipeline,
    objects: &Objects,
    values: &dyn ValueSource,
) -> Option<BTreeSet<String>> {
    owned(ws, objects, values).model_keys(pipeline)
}

impl Owned {
    /// Return the owned model keys, or None if every model is owned.
    pub fn model_keys(&self, pipeline: &Pipeline) -> Option<BTreeSet<String>> {
        let keys: BTreeSet<String> = pipeline
            .models
            .keys()
            .filter(|k| self.contains(k))
            .cloned()
            .collect();
        (keys.len() != pipeline.models.len()).then_some(keys)
    }
}

/// Catalog names by normalized object name and alias, for the scope field `catalog`.
pub fn lookup(
    ws: &Workspace,
    objects: &Objects,
    values: &dyn ValueSource,
) -> BTreeMap<String, Vec<String>> {
    lookup_from(&evaluate(ws, objects, values), objects)
}

/// Index previously evaluated catalogs by object name and alias.
pub fn lookup_from(rows: &[Members], objects: &Objects) -> BTreeMap<String, Vec<String>> {
    let mut result: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        for key in &row.keys {
            let aliases = objects
                .get(key)
                .map(|o| o.aliases.clone())
                .unwrap_or_default();
            for name in std::iter::once(key.clone()).chain(aliases) {
                let slot = result.entry(name).or_default();
                crate::util::push_unique(slot, row.name.clone());
            }
        }
    }
    result
}

/// Each catalog with its rule, size and error, and which are active.
pub fn snapshot(ws: &Workspace, objects: &Objects, values: &dyn ValueSource) -> Value {
    snapshot_in(
        &ObjectRules::saved(ws, objects, values),
        &list_catalogs(ws, true),
        &active_names(ws),
    )
}

/// Describe the supplied catalogs, their results and the active selection.
pub fn snapshot_in(inputs: &ObjectRules<'_>, catalogs: &[Catalog], names: &[String]) -> Value {
    let rows = evaluate_in(inputs, catalogs);
    let active: BTreeSet<String> = names.iter().map(|n| fold(n)).collect();
    json!({
        "catalogs": rows.iter().zip(catalogs).map(|(row, catalog)| {
            json!({"name": row.name, "rule": catalog.rule.to_json(), "description": catalog.describe(),
                   "builtin": catalog.builtin, "matched": row.keys.len(), "error": row.error,
                   "active": active.contains(&fold(&row.name))})
        }).collect::<Vec<_>>(),
        "active": names,
        "known_objects": inputs.objects.len(),
    })
}

/// How many objects a catalog rule would own right now, with examples; nothing is saved.
pub fn preview(
    ws: &Workspace,
    data: &Value,
    objects: &Objects,
    values: &dyn ValueSource,
    limit: usize,
) -> Result<Value, String> {
    let item = parse_catalog(data)?;
    preview_in(&ObjectRules::saved(ws, objects, values), &item, limit)
}

/// Preview a single catalog on the supplied objects, tags and source rows.
pub fn preview_in(inputs: &ObjectRules<'_>, item: &Catalog, limit: usize) -> Result<Value, String> {
    let objects = inputs.objects;
    let expanded = check_rule_with(&item.rule, &inputs.lookup, &inputs.sources.tag_fields())?;
    let mut keys = Vec::new();
    for (key, record) in records(inputs) {
        if scopes::evaluate_rule(&expanded, &record, inputs.values).map_err(|e| e.to_string())? {
            keys.push(key);
        }
    }
    Ok(json!({
        "matched": keys.len(), "of": objects.len(),
        "examples": keys.iter().take(limit).map(|k| objects[k].key.clone()).collect::<Vec<_>>(),
    }))
}
