//! Local OpenMetadata importer: OpenMetadata entity documents (JSON or YAML) into a
//! `kumosql/catalog/v1` [`SemanticCatalog`].
//!
//! Reads only the files or text the caller passes; nothing is fetched over the network. A document
//! may hold one entity, a list of entities, an API list response (`{"data": [...]}`), several YAML
//! documents, or a bundle written by [`crate::openmetadata_export::export_openmetadata`]
//! (`{"domains": [...], "tables": [...], ...}`). A directory is read recursively (`.json`,
//! `.yaml`, `.yml`) in sorted POSIX relative path order.
//!
//! Mapped: `name` / `fullyQualifiedName` (the catalog name is the fully qualified name),
//! `displayName`, `description`, `domain` / `domains[]`, `owners[]`, `tags[]`,
//! `certification.tagLabel.tagFQN`, table `columns[].description` (as `column_descriptions`),
//! metric `metricExpression` (code and language, kept as opaque text), glossary `synonyms` and
//! `relatedTerms`, data product `assets[]`, dashboard data models and table-to-dashboard lineage,
//! and the custom properties the exporter writes (`extension.sourceRef`, `tier`, `group`,
//! `synonyms`, `outputSpecs`, `schedule`, `produces`, and `kumosqlExtensions`).
//!
//! Nothing is dropped silently. Fields with no catalog counterpart go to the entity's
//! `extensions`. Server-managed bookkeeping fields (ids, versions, timestamps, change history,
//! followers, votes, usage, profiles, sample data) are left out and counted in
//! [`OpenMetadataImport::ignored_fields`]; entities that cannot be imported are listed in
//! [`OpenMetadataImport::skipped`] with a reason.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::openmetadata_export::KUMOSQL_EXTENSIONS_KEY;
use crate::semantic_catalog::{
    CatalogDashboard, CatalogDataProduct, CatalogDomain, CatalogError, CatalogFinding,
    CatalogMetric, CatalogPipeline, CatalogTable, CatalogTier, ColumnDescription, Extensions,
    GlossaryTerm, MetricExpression, SemanticCatalog,
};

/// Largest file the importer reads, in bytes.
pub const MAX_OPENMETADATA_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Bookkeeping fields the OpenMetadata server manages; they are not imported, only counted.
const SERVER_FIELDS: [&str; 14] = [
    "id",
    "href",
    "version",
    "updatedAt",
    "updatedBy",
    "changeDescription",
    "incrementalChangeDescription",
    "deleted",
    "followers",
    "votes",
    "usageSummary",
    "lifeCycle",
    "profile",
    "sampleData",
];

/// Server-managed fields of a column.
const COLUMN_SERVER_FIELDS: [&str; 2] = ["fullyQualifiedName", "profile"];

/// The OpenMetadata entity types the importer reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Domain,
    GlossaryTerm,
    Metric,
    Table,
    Dashboard,
    DashboardDataModel,
    DataProduct,
    Pipeline,
    Lineage,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Domain => "domain",
            Kind::GlossaryTerm => "glossaryTerm",
            Kind::Metric => "metric",
            Kind::Table => "table",
            Kind::Dashboard => "dashboard",
            Kind::DashboardDataModel => "dashboardDataModel",
            Kind::DataProduct => "dataProduct",
            Kind::Pipeline => "pipeline",
            Kind::Lineage => "lineage",
        }
    }

    fn from_type(text: &str) -> Option<Self> {
        Some(match text.to_ascii_lowercase().as_str() {
            "domain" => Kind::Domain,
            "glossaryterm" => Kind::GlossaryTerm,
            "metric" => Kind::Metric,
            "table" => Kind::Table,
            "dashboard" => Kind::Dashboard,
            "dashboarddatamodel" => Kind::DashboardDataModel,
            "dataproduct" => Kind::DataProduct,
            "pipeline" => Kind::Pipeline,
            _ => return None,
        })
    }

    /// The entity type of a bundle key written by the exporter (or its camelCase spelling).
    fn from_bundle_key(key: &str) -> Option<Self> {
        Some(match key {
            "domains" => Kind::Domain,
            "glossary_terms" | "glossaryTerms" => Kind::GlossaryTerm,
            "metrics" => Kind::Metric,
            "tables" => Kind::Table,
            "dashboards" => Kind::Dashboard,
            "data_models" => Kind::DashboardDataModel,
            "data_products" | "dataProducts" => Kind::DataProduct,
            "pipelines" => Kind::Pipeline,
            "lineage" => Kind::Lineage,
            _ => return None,
        })
    }

    /// Guess the type of an entity without a `type` field from the fields only it has.
    fn infer(obj: &Map<String, Value>) -> Option<Self> {
        let has = |key: &str| obj.contains_key(key);
        if has("metricExpression") || has("metricType") || has("unitOfMeasurement") {
            Some(Kind::Metric)
        } else if has("glossary") {
            Some(Kind::GlossaryTerm)
        } else if has("domainType") {
            Some(Kind::Domain)
        } else if has("assets") {
            Some(Kind::DataProduct)
        } else if has("dataModelType") {
            Some(Kind::DashboardDataModel)
        } else if has("charts") || has("dataModels") || has("dashboardType") {
            Some(Kind::Dashboard)
        } else if has("tasks") || has("pipelineStatus") || has("scheduleInterval") {
            Some(Kind::Pipeline)
        } else if has("columns") || has("tableType") || has("databaseSchema") {
            Some(Kind::Table)
        } else {
            None
        }
    }
}

/// An entity that was read but not imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedEntity {
    /// The file it was read from, relative to the path given.
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub reason: String,
}

/// A server-managed field left out of the catalog, with how many entities had it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoredField {
    pub entity_type: String,
    pub field: String,
    pub count: usize,
}

/// The result of an import: the catalog and what was not carried into it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenMetadataImport {
    /// Files read.
    pub files: usize,
    /// Imported entities per OpenMetadata entity type.
    pub entities: BTreeMap<String, usize>,
    /// The imported `kumosql/catalog/v1` document, entries sorted by name.
    pub catalog: SemanticCatalog,
    /// [`SemanticCatalog::validate`] findings of the imported catalog (for example a metric with
    /// neither a `sourceRef` nor an expression). Empty when the catalog is valid.
    pub findings: Vec<CatalogFinding>,
    /// Entities read but not imported, with the reason.
    pub skipped: Vec<SkippedEntity>,
    /// Server-managed fields left out, per entity type and field.
    pub ignored_fields: Vec<IgnoredField>,
}

/// One OpenMetadata document already parsed, with the label of the file it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenMetadataDocument {
    pub file: String,
    pub value: Value,
}

/// Parse OpenMetadata text as JSON (when it starts with `{` or `[`) or as YAML (one or more
/// documents). Parse errors name a line and column only, never the content.
pub fn parse_openmetadata_text(file: &str, text: &str) -> Result<Vec<Value>, CatalogError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        parse_json(file, text)
    } else {
        parse_yaml(file, text)
    }
}

fn parse_json(file: &str, text: &str) -> Result<Vec<Value>, CatalogError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str::<Value>(text)
        .map(|value| vec![value])
        .map_err(|err| CatalogError::Parse {
            format: "JSON",
            message: format!(
                "{file} is not valid JSON (line {}, column {})",
                err.line(),
                err.column()
            ),
        })
}

fn parse_yaml(file: &str, text: &str) -> Result<Vec<Value>, CatalogError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = Vec::new();
    for document in serde_yaml::Deserializer::from_str(text) {
        let value = Value::deserialize(document).map_err(|err| {
            let at = err
                .location()
                .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
                .unwrap_or_default();
            CatalogError::Parse {
                format: "YAML",
                message: format!("{file} is not valid YAML{at}"),
            }
        })?;
        if !value.is_null() {
            out.push(value);
        }
    }
    Ok(out)
}

/// Read OpenMetadata entity files and folders and import them into a catalog.
///
/// Each path is a `.json`, `.yaml` or `.yml` file, or a folder read recursively. File labels in
/// the result are the file name for a file argument and the POSIX path relative to the folder for
/// files found in a folder.
pub fn import_openmetadata_paths(paths: &[PathBuf]) -> Result<OpenMetadataImport, CatalogError> {
    let mut documents = Vec::new();
    let mut files = 0usize;
    for path in paths {
        let mut found = Vec::new();
        if path.is_dir() {
            collect_files(path, path, &mut found)?;
            found.sort_by(|(a, _), (b, _)| a.cmp(b));
        } else {
            let ext = extension(path);
            if !matches!(ext.as_deref(), Some("json" | "yaml" | "yml")) {
                return Err(CatalogError::UnsupportedExtension {
                    path: label_of(path),
                });
            }
            found.push((label_of(path), path.clone()));
        }
        for (label, file) in found {
            files += 1;
            for value in read_file(&label, &file)? {
                documents.push(OpenMetadataDocument {
                    file: label.clone(),
                    value,
                });
            }
        }
    }
    let mut import = import_openmetadata_documents(&documents);
    import.files = files;
    Ok(import)
}

fn label_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| crate::fsutil::posix(path))
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

fn read_file(label: &str, path: &Path) -> Result<Vec<Value>, CatalogError> {
    let io = |source| CatalogError::Io {
        path: label.to_string(),
        source,
    };
    let size = fs::metadata(path).map_err(io)?.len();
    if size > MAX_OPENMETADATA_FILE_BYTES {
        return Err(CatalogError::Parse {
            format: "OpenMetadata",
            message: format!(
                "{label} is larger than {MAX_OPENMETADATA_FILE_BYTES} bytes and was not read"
            ),
        });
    }
    let text = fs::read_to_string(path).map_err(io)?;
    match extension(path).as_deref() {
        Some("json") => parse_json(label, &text),
        _ => parse_yaml(label, &text),
    }
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), CatalogError> {
    let io = |source| CatalogError::Io {
        path: crate::fsutil::posix(dir.strip_prefix(root).unwrap_or(dir)),
        source,
    };
    for entry in fs::read_dir(dir).map_err(io)? {
        let path = entry.map_err(io)?.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else if path.is_file()
            && matches!(extension(&path).as_deref(), Some("json" | "yaml" | "yml"))
        {
            let rel = path
                .strip_prefix(root)
                .map(crate::fsutil::posix)
                .unwrap_or_else(|_| label_of(&path));
            out.push((rel, path));
        }
    }
    Ok(())
}

/// A dashboard data model: its file, column names, and fields.
type DataModel = (String, Vec<String>, Map<String, Value>);

/// An entity found in a document, before conversion.
struct Raw {
    file: String,
    kind: Kind,
    obj: Map<String, Value>,
}

struct Collector {
    entities: Vec<Raw>,
    skipped: Vec<SkippedEntity>,
}

impl Collector {
    fn collect(&mut self, file: &str, value: &Value, hint: Option<Kind>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    self.collect(file, item, hint);
                }
            }
            Value::Object(obj) => self.collect_object(file, obj, hint),
            Value::Null => {}
            _ => self.skipped.push(SkippedEntity {
                file: file.to_string(),
                entity_type: None,
                name: None,
                reason: "not an entity object".into(),
            }),
        }
    }

    fn collect_object(&mut self, file: &str, obj: &Map<String, Value>, hint: Option<Kind>) {
        let named = obj.contains_key("name") || obj.contains_key("fullyQualifiedName");
        if !named {
            if let Some(Value::Array(items)) = obj.get("data") {
                for item in items {
                    self.collect(file, item, hint);
                }
                return;
            }
            if obj.contains_key("entity")
                && (obj.contains_key("nodes")
                    || obj.contains_key("upstreamEdges")
                    || obj.contains_key("downstreamEdges"))
            {
                self.entities.push(Raw {
                    file: file.to_string(),
                    kind: Kind::Lineage,
                    obj: obj.clone(),
                });
                return;
            }
            let bundle: Vec<(&String, Kind)> = obj
                .keys()
                .filter_map(|k| Kind::from_bundle_key(k).map(|kind| (k, kind)))
                .collect();
            if !bundle.is_empty() && bundle.iter().all(|(k, _)| obj[*k].is_array()) {
                for (key, kind) in bundle {
                    self.collect(file, &obj[key], Some(kind));
                }
                return;
            }
        }
        let declared = obj
            .get("type")
            .or_else(|| obj.get("entityType"))
            .and_then(Value::as_str);
        let kind = match declared {
            Some(text) => Kind::from_type(text),
            None => hint.or_else(|| Kind::infer(obj)),
        };
        let name = identity(obj);
        match kind {
            Some(kind) => self.entities.push(Raw {
                file: file.to_string(),
                kind,
                obj: obj.clone(),
            }),
            None => self.skipped.push(SkippedEntity {
                file: file.to_string(),
                entity_type: declared.map(str::to_string),
                name,
                reason: match declared {
                    Some(_) => "entity type is not imported into the catalog".into(),
                    None => "entity type could not be determined".into(),
                },
            }),
        }
    }
}

/// The fully qualified name of an entity or reference, else its name.
fn identity(obj: &Map<String, Value>) -> Option<String> {
    ["fullyQualifiedName", "name"]
        .iter()
        .filter_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn ref_name(value: &Value) -> Option<String> {
    match value {
        Value::Object(obj) => identity(obj).or_else(|| {
            obj.get("displayName")
                .and_then(Value::as_str)
                .map(str::to_string)
        }),
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn ref_id(value: &Value) -> Option<&str> {
    value.get("id").and_then(Value::as_str)
}

fn ref_type(value: &Value) -> Option<String> {
    value
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
}

fn non_empty_string(value: Option<Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s),
        _ => None,
    }
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn sorted_unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    items
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// One entity being converted: fields are taken out as they are mapped, and what is left at the
/// end becomes `extensions`.
struct Fields {
    kind: Kind,
    obj: Map<String, Value>,
    /// Custom properties (`extension`) not yet mapped.
    custom: Map<String, Value>,
    /// `extension.kumosqlExtensions` written by the exporter.
    carried: Extensions,
}

impl Fields {
    fn new(kind: Kind, mut obj: Map<String, Value>) -> Self {
        let mut custom = match obj.remove("extension") {
            Some(Value::Object(map)) => map,
            Some(other) => {
                obj.insert("extension".into(), other);
                Map::new()
            }
            None => Map::new(),
        };
        let carried = match custom.remove(KUMOSQL_EXTENSIONS_KEY) {
            Some(Value::Object(map)) => map.into_iter().collect(),
            Some(other) => {
                custom.insert(KUMOSQL_EXTENSIONS_KEY.into(), other);
                Extensions::new()
            }
            None => Extensions::new(),
        };
        obj.remove("type");
        obj.remove("entityType");
        Fields {
            kind,
            obj,
            custom,
            carried,
        }
    }

    fn take(&mut self, key: &str) -> Option<Value> {
        self.obj.remove(key)
    }

    fn text(&mut self, key: &str) -> Option<String> {
        match self.obj.remove(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s),
            Some(Value::String(_)) | None => None,
            Some(other) => {
                self.obj.insert(key.into(), other);
                None
            }
        }
    }

    fn custom_text(&mut self, key: &str) -> Option<String> {
        match self.custom.remove(key) {
            Some(Value::String(s)) => Some(s),
            Some(other) => {
                self.custom.insert(key.into(), other);
                None
            }
            None => None,
        }
    }

    fn custom_list(&mut self, key: &str) -> Option<Vec<String>> {
        let value = self.custom.remove(key)?;
        match string_list(&value) {
            Some(list) => Some(list),
            None => {
                self.custom.insert(key.into(), value);
                None
            }
        }
    }

    fn tier(&mut self) -> Option<CatalogTier> {
        let value = self.custom.remove("tier")?;
        match serde_json::from_value::<CatalogTier>(value.clone()) {
            Ok(tier) => Some(tier),
            Err(_) => {
                self.custom.insert("tier".into(), value);
                None
            }
        }
    }

    /// The entity's name: its fully qualified name, else its name.
    fn name(&mut self) -> Option<String> {
        let name = identity(&self.obj);
        self.obj.remove("fullyQualifiedName");
        self.obj.remove("name");
        name
    }

    /// First owner; any others are kept in `extensions.additional_owners`.
    fn owner(&mut self) -> Option<String> {
        let owners = self.owners();
        let mut owners = owners.into_iter();
        let first = owners.next();
        let rest: Vec<String> = owners.collect();
        if !rest.is_empty() {
            self.carried
                .entry("additional_owners".into())
                .or_insert_with(|| Value::from(rest));
        }
        first
    }

    fn owners(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(value) = self.take("owners") {
            match value {
                Value::Array(items) => {
                    for item in &items {
                        if let Some(name) = ref_name(item) {
                            if !out.contains(&name) {
                                out.push(name);
                            }
                        }
                    }
                }
                other => {
                    if let Some(name) = ref_name(&other) {
                        out.push(name);
                    }
                }
            }
        }
        // Before OpenMetadata 1.4 an entity had a single `owner`.
        if let Some(value) = self.take("owner") {
            if let Some(name) = ref_name(&value) {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// First domain of `domain` / `domains[]`; any others are kept in
    /// `extensions.additional_domains`.
    fn domain(&mut self, referenced: &mut BTreeMap<String, Option<String>>) -> Option<String> {
        let mut domains: Vec<(String, Option<String>)> = Vec::new();
        let push = |value: &Value, domains: &mut Vec<(String, Option<String>)>| {
            if let Some(name) = ref_name(value) {
                if !domains.iter().any(|(n, _)| *n == name) {
                    let display = value
                        .get("displayName")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    domains.push((name, display));
                }
            }
        };
        if let Some(value) = self.take("domain") {
            push(&value, &mut domains);
        }
        if let Some(Value::Array(items)) = self.take("domains") {
            for item in &items {
                push(item, &mut domains);
            }
        }
        for (name, display) in &domains {
            let slot = referenced.entry(name.clone()).or_default();
            if slot.is_none() {
                slot.clone_from(display);
            }
        }
        let mut names = domains.into_iter().map(|(n, _)| n);
        let first = names.next();
        let rest: Vec<String> = names.collect();
        if !rest.is_empty() {
            self.carried
                .entry("additional_domains".into())
                .or_insert_with(|| Value::from(rest));
        }
        first
    }

    /// Tag FQNs, split into classification tags and glossary terms.
    fn tags(&mut self) -> (Vec<String>, Vec<String>) {
        let mut tags = Vec::new();
        let mut terms = Vec::new();
        if let Some(Value::Array(items)) = self.take("tags") {
            for item in items {
                let Some(fqn) = item
                    .get("tagFQN")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                else {
                    continue;
                };
                if item.get("source").and_then(Value::as_str) == Some("Glossary") {
                    terms.push(fqn);
                } else {
                    tags.push(fqn);
                }
            }
        }
        (sorted_unique(tags), sorted_unique(terms))
    }

    /// The certification tag (`certification.tagLabel.tagFQN`).
    fn certification(&mut self) -> Option<String> {
        let value = self.take("certification")?;
        let tag = value
            .get("tagLabel")
            .and_then(|t| t.get("tagFQN"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if tag.is_none() && !value.is_null() {
            self.obj.insert("certification".into(), value);
        }
        tag
    }

    /// Everything not mapped: carried extensions, then unmapped custom properties under
    /// `extension`, then the remaining fields. Server-managed fields are counted in `ignored`.
    fn finish(mut self, ignored: &mut BTreeMap<(String, String), usize>) -> Extensions {
        let mut out = std::mem::take(&mut self.carried);
        if !self.custom.is_empty() {
            match out.get_mut("extension") {
                Some(Value::Object(existing)) => {
                    for (k, v) in std::mem::take(&mut self.custom) {
                        existing.entry(k).or_insert(v);
                    }
                }
                _ => {
                    out.insert(
                        "extension".into(),
                        Value::Object(std::mem::take(&mut self.custom)),
                    );
                }
            }
        }
        for (key, value) in self.obj {
            if SERVER_FIELDS.contains(&key.as_str()) {
                *ignored
                    .entry((self.kind.as_str().to_string(), key))
                    .or_default() += 1;
            } else {
                out.entry(key).or_insert(value);
            }
        }
        out
    }
}

/// Import already-parsed OpenMetadata documents. `files` in the result is the number of distinct
/// file labels.
pub fn import_openmetadata_documents(documents: &[OpenMetadataDocument]) -> OpenMetadataImport {
    let mut collector = Collector {
        entities: Vec::new(),
        skipped: Vec::new(),
    };
    for doc in documents {
        collector.collect(&doc.file, &doc.value, None);
    }
    let files = documents
        .iter()
        .map(|d| d.file.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let Collector {
        entities,
        mut skipped,
    } = collector;

    let mut ignored: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut referenced_domains: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut seen: BTreeSet<(Kind, String)> = BTreeSet::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut catalog = SemanticCatalog::new();

    // Data models and lineage feed dashboards; index them first.
    let mut data_models: BTreeMap<String, DataModel> = BTreeMap::new();
    let mut dashboard_tables: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut ordinary = Vec::new();
    for raw in entities {
        if is_deleted(&raw.obj) {
            skipped.push(skip(&raw, "deleted in OpenMetadata"));
            continue;
        }
        match raw.kind {
            Kind::DashboardDataModel => match identity(&raw.obj) {
                Some(name) => {
                    let columns = raw
                        .obj
                        .get("columns")
                        .and_then(Value::as_array)
                        .map(|cols| {
                            cols.iter()
                                .filter_map(|c| c.get("name").and_then(Value::as_str))
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    data_models
                        .entry(name)
                        .or_insert((raw.file.clone(), columns, raw.obj));
                }
                None => skipped.push(skip(&raw, "entity has no name")),
            },
            Kind::Lineage => read_lineage(&raw.obj, &mut dashboard_tables),
            _ => ordinary.push(raw),
        }
    }
    let mut used_models: BTreeSet<String> = BTreeSet::new();

    for raw in ordinary {
        let Some(name) = identity(&raw.obj) else {
            skipped.push(skip(&raw, "entity has no name"));
            continue;
        };
        if !seen.insert((raw.kind, name.clone())) {
            skipped.push(SkippedEntity {
                file: raw.file.clone(),
                entity_type: Some(raw.kind.as_str().into()),
                name: Some(name),
                reason: "duplicate of an entity imported earlier".into(),
            });
            continue;
        }
        *counts.entry(raw.kind.as_str().to_string()).or_default() += 1;
        let mut f = Fields::new(raw.kind, raw.obj);
        f.name();
        match raw.kind {
            Kind::Domain => {
                let display_name = f.text("displayName");
                let description = f.text("description");
                let owner = f.owner();
                let certification = f.certification();
                catalog.domains.push(CatalogDomain {
                    name,
                    display_name,
                    description,
                    owner,
                    certification,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::GlossaryTerm => {
                let description = f.text("description").unwrap_or_default();
                let domain = f.domain(&mut referenced_domains);
                let owner = f.owner();
                let synonyms = f
                    .take("synonyms")
                    .and_then(|v| string_list(&v))
                    .map(sorted_unique)
                    .unwrap_or_default();
                let related_terms = f
                    .take("relatedTerms")
                    .and_then(|v| v.as_array().cloned())
                    .map(|items| {
                        sorted_unique(items.iter().filter_map(|item| {
                            // 2.x sends `{relationType, term}`; older servers plain references.
                            ref_name(item.get("term").unwrap_or(item))
                        }))
                    })
                    .unwrap_or_default();
                // A glossary term has no display name in the catalog; keep it.
                if let Some(display) = f.text("displayName") {
                    f.carried
                        .entry("display_name".into())
                        .or_insert(Value::String(display));
                }
                catalog.glossary.push(GlossaryTerm {
                    name,
                    description,
                    domain,
                    owner,
                    synonyms,
                    related_terms,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::Metric => {
                let display_name = f.text("displayName");
                let description = f.text("description");
                let domain = f.domain(&mut referenced_domains);
                let owner = f.owner();
                let (mut tags, terms) = f.tags();
                tags.extend(terms);
                let tags = sorted_unique(tags);
                let certification = f.certification();
                let expression = match f.take("metricExpression") {
                    Some(Value::Object(mut expr)) => match non_empty_string(expr.remove("code")) {
                        Some(code) => {
                            let language = non_empty_string(expr.remove("language"));
                            if !expr.is_empty() {
                                f.carried
                                    .entry("metricExpression".into())
                                    .or_insert(Value::Object(expr));
                            }
                            Some(MetricExpression { code, language })
                        }
                        None => {
                            f.obj.insert("metricExpression".into(), Value::Object(expr));
                            None
                        }
                    },
                    Some(other) => {
                        f.obj.insert("metricExpression".into(), other);
                        None
                    }
                    None => None,
                };
                let source_ref = f.custom_text("sourceRef").unwrap_or_default();
                let tier = f.tier();
                let group = f.custom_text("group");
                let synonyms = f
                    .custom_list("synonyms")
                    .map(sorted_unique)
                    .unwrap_or_default();
                catalog.metrics.push(CatalogMetric {
                    name,
                    display_name,
                    description,
                    domain,
                    owner,
                    tier,
                    group,
                    source_ref,
                    tags,
                    synonyms,
                    certification,
                    expression,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::Table => {
                let display_name = f.text("displayName");
                let description = f.text("description");
                let domain = f.domain(&mut referenced_domains);
                let owner = f.owner();
                let (tags, glossary_terms) = f.tags();
                let certification = f.certification();
                let tier = f.tier();
                if let Some(Value::Array(columns)) = f.take("columns") {
                    let mut residual = Vec::new();
                    read_columns(
                        &name,
                        "",
                        &columns,
                        &mut catalog.column_descriptions,
                        &mut residual,
                        &mut ignored,
                    );
                    if !residual.is_empty() {
                        f.carried
                            .entry("columns".into())
                            .or_insert(Value::Array(residual));
                    }
                }
                catalog.tables.push(CatalogTable {
                    name,
                    display_name,
                    description,
                    domain,
                    owner,
                    tier,
                    tags,
                    glossary_terms,
                    certification,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::Dashboard => {
                let display_name = f.text("displayName");
                let description = f.text("description");
                let domain = f.domain(&mut referenced_domains);
                let owner = f.owner();
                let (mut tags, terms) = f.tags();
                tags.extend(terms);
                let tags = sorted_unique(tags);
                let mut metrics = Vec::new();
                if let Some(Value::Array(models)) = f.take("dataModels") {
                    let mut unresolved = Vec::new();
                    for model in models {
                        match ref_name(&model).and_then(|n| data_models.get(&n).map(|m| (n, m))) {
                            Some((model_name, (_, columns, _))) => {
                                metrics.extend(columns.iter().cloned());
                                used_models.insert(model_name);
                            }
                            None => unresolved.push(model),
                        }
                    }
                    if !unresolved.is_empty() {
                        f.carried
                            .entry("dataModels".into())
                            .or_insert(Value::Array(unresolved));
                    }
                }
                let tables = dashboard_tables
                    .get(&name)
                    .map(|t| t.iter().cloned().collect())
                    .unwrap_or_default();
                catalog.dashboards.push(CatalogDashboard {
                    name,
                    display_name,
                    description,
                    domain,
                    owner,
                    tables,
                    metrics: sorted_unique(metrics),
                    tags,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::DataProduct => {
                let display_name = f.text("displayName");
                let description = f.text("description");
                let domain = f.domain(&mut referenced_domains);
                let owners = f.owners();
                let (mut tags, terms) = f.tags();
                tags.extend(terms);
                let tags = sorted_unique(tags);
                let certification = f.certification();
                let mut tables = Vec::new();
                let mut metrics = Vec::new();
                if let Some(Value::Array(assets)) = f.take("assets") {
                    let mut other = Vec::new();
                    for asset in assets {
                        match (ref_type(&asset).as_deref(), ref_name(&asset)) {
                            (Some("table"), Some(name)) => tables.push(name),
                            (Some("metric"), Some(name)) => metrics.push(name),
                            _ => other.push(asset),
                        }
                    }
                    if !other.is_empty() {
                        f.carried
                            .entry("assets".into())
                            .or_insert(Value::Array(other));
                    }
                }
                let output_specs = f
                    .custom_list("outputSpecs")
                    .map(sorted_unique)
                    .unwrap_or_default();
                catalog.data_products.push(CatalogDataProduct {
                    name,
                    display_name,
                    description,
                    domain,
                    owners,
                    certification,
                    tables: sorted_unique(tables),
                    metrics: sorted_unique(metrics),
                    output_specs,
                    tags,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::Pipeline => {
                let display_name = f.text("displayName");
                let description = f.text("description");
                let domain = f.domain(&mut referenced_domains);
                let owner = f.owner();
                let schedule = f
                    .custom_text("schedule")
                    .or_else(|| f.text("scheduleInterval"));
                let produces = f
                    .custom_list("produces")
                    .map(sorted_unique)
                    .unwrap_or_default();
                catalog.pipelines.push(CatalogPipeline {
                    name,
                    display_name,
                    description,
                    domain,
                    owner,
                    schedule,
                    produces,
                    extensions: f.finish(&mut ignored),
                });
            }
            Kind::DashboardDataModel | Kind::Lineage => unreachable!("indexed above"),
        }
    }

    for (name, (file, _, obj)) in &data_models {
        if used_models.contains(name) {
            for key in obj.keys() {
                if !matches!(key.as_str(), "columns" | "name" | "fullyQualifiedName") {
                    *ignored
                        .entry(("dashboardDataModel".to_string(), key.clone()))
                        .or_default() += 1;
                }
            }
        } else {
            skipped.push(SkippedEntity {
                file: file.clone(),
                entity_type: Some("dashboardDataModel".into()),
                name: Some(name.clone()),
                reason: "data model is not referenced by an imported dashboard".into(),
            });
        }
    }

    // Domains referenced by an entity but not imported become plain domain entries.
    let known: BTreeSet<String> = catalog.domains.iter().map(|d| d.name.clone()).collect();
    for (name, display_name) in referenced_domains {
        if !known.contains(&name) {
            catalog.domains.push(CatalogDomain {
                name,
                display_name,
                description: None,
                owner: None,
                certification: None,
                extensions: Extensions::new(),
            });
        }
    }

    catalog.domains.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.glossary.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.metrics.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.tables.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.dashboards.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.data_products.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.pipelines.sort_by(|a, b| a.name.cmp(&b.name));
    catalog.column_descriptions.sort_by(|a, b| {
        (a.table.as_deref(), a.column.as_str()).cmp(&(b.table.as_deref(), b.column.as_str()))
    });

    let findings = catalog.validate();
    OpenMetadataImport {
        files,
        entities: counts,
        catalog,
        findings,
        skipped,
        ignored_fields: ignored
            .into_iter()
            .map(|((entity_type, field), count)| IgnoredField {
                entity_type,
                field,
                count,
            })
            .collect(),
    }
}

fn is_deleted(obj: &Map<String, Value>) -> bool {
    obj.get("deleted").and_then(Value::as_bool) == Some(true)
}

fn skip(raw: &Raw, reason: &str) -> SkippedEntity {
    SkippedEntity {
        file: raw.file.clone(),
        entity_type: Some(raw.kind.as_str().into()),
        name: identity(&raw.obj),
        reason: reason.into(),
    }
}

/// Column descriptions of `table`, recursing into `children` with dotted paths. Column fields
/// other than the name, description, and children are kept in `residual` (one object per column
/// that has any), except the exporter's placeholder `dataType: UNKNOWN` and server-managed fields.
fn read_columns(
    table: &str,
    prefix: &str,
    columns: &[Value],
    out: &mut Vec<ColumnDescription>,
    residual: &mut Vec<Value>,
    ignored: &mut BTreeMap<(String, String), usize>,
) {
    for column in columns {
        let Some(obj) = column.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            residual.push(column.clone());
            continue;
        };
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}.{name}")
        };
        if let Some(description) = obj
            .get("description")
            .and_then(Value::as_str)
            .filter(|d| !d.trim().is_empty())
        {
            out.push(ColumnDescription {
                table: Some(table.to_string()),
                column: path.clone(),
                description: description.to_string(),
            });
        }
        let mut rest = Map::new();
        for (key, value) in obj {
            match key.as_str() {
                "name" | "description" | "children" => {}
                "dataType" if value.as_str() == Some("UNKNOWN") => {}
                k if COLUMN_SERVER_FIELDS.contains(&k) => {
                    *ignored
                        .entry(("column".to_string(), key.clone()))
                        .or_default() += 1;
                }
                _ => {
                    rest.insert(key.clone(), value.clone());
                }
            }
        }
        if !rest.is_empty() {
            rest.insert("name".into(), Value::String(path.clone()));
            residual.push(Value::Object(rest));
        }
        if let Some(Value::Array(children)) = obj.get("children") {
            read_columns(table, &path, children, out, residual, ignored);
        }
    }
}

/// Table-to-dashboard edges of one lineage document. A dashboard reads the tables of the data
/// models it reads, too.
fn read_lineage(obj: &Map<String, Value>, out: &mut BTreeMap<String, BTreeSet<String>>) {
    let mut nodes: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut add = |value: &Value| {
        if let (Some(id), Some(kind), Some(name)) =
            (ref_id(value), ref_type(value), ref_name(value))
        {
            nodes.insert(id.to_string(), (kind, name));
        }
    };
    if let Some(entity) = obj.get("entity") {
        add(entity);
    }
    if let Some(Value::Array(items)) = obj.get("nodes") {
        for item in items {
            add(item);
        }
    }
    let mut sources: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for key in ["upstreamEdges", "downstreamEdges"] {
        let Some(Value::Array(edges)) = obj.get(key) else {
            continue;
        };
        for edge in edges {
            let end = |key: &str| edge.get(key).and_then(Value::as_str);
            if let (Some(from), Some(to)) = (end("fromEntity"), end("toEntity")) {
                sources.entry(to).or_default().insert(from);
            }
        }
    }
    for (id, (kind, dashboard)) in &nodes {
        if kind != "dashboard" {
            continue;
        }
        let mut open = vec![id.as_str()];
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        while let Some(at) = open.pop() {
            for from in sources.get(at).into_iter().flatten() {
                match nodes.get(*from) {
                    Some((kind, table)) if kind == "table" => {
                        out.entry(dashboard.clone())
                            .or_default()
                            .insert(table.clone());
                    }
                    Some((kind, _)) if kind == "dashboarddatamodel" && seen.insert(from) => {
                        open.push(from);
                    }
                    _ => {}
                }
            }
        }
    }
}
