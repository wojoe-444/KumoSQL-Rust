//! The whole-pipeline analysis behind every [`Pipeline`] question.
//!
//! Mirrors `kumosql.pipeline._Analysis.run`:
//!
//! 1. every model's SQL is read as a BigQuery script ([`kumosql_sql::scripts`]): its final query
//!    (temporary tables spliced in as CTEs, `INSERT`/`MERGE` turned into the values they write),
//!    the tables every statement reads and writes, and what could not be read;
//! 2. parents come from declared dependencies, every read table and the tables pre/post
//!    operations read; a script writing another known table feeds that table;
//! 3. models are ordered (a cycle never loops: its members come together, after what they read,
//!    each with a `cycle` diagnostic that names its class and edges, see [`crate::cycles`]; models
//!    that only read a cycle are not on it);
//! 4. in that order every query is traced ([`crate::lineage`]) against a schema that grows as each
//!    model's output columns become known, within [`crate::LineageLimits`];
//! 5. what could not be seen becomes a diagnostic: unknown reads, external tables, unresolved
//!    templates, ambiguous names, unexpanded stars, skipped lineage.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Instant;

use indexmap::IndexMap;
use kumosql_sql::ast::{
    walk_query, CopyKind, InsertSource, Query, SelectItem, SetExpr, Statement, TableFactor,
    TableName, Visitor,
};
use kumosql_sql::scripts::{
    analyse_script_with, collect_procedures, collect_table_functions, column_words, Disposition,
    Procedure, ScriptAnalysis, TableFunction,
};
use kumosql_sql::udf::{inline_query, UdfExpansion, UdfRegistry};
use regex::Regex;

use crate::analysis_cache::ScriptContext;
use crate::lineage::{
    is_template_token, trace_query, Catalog, LineageLimits, TraceError, TracedQuery, MISSING_TABLE,
};
use crate::lineage_filters::{extract_model_filters, ModelFilters};
use crate::pipeline::Pipeline;
use crate::types::*;
use crate::warehouse_schema::{ExpansionKind, SchemaExpansion, SchemaOrigin};

/// What the analysis found (see the module docs).
#[derive(Debug, Clone, Default)]
pub(crate) struct Analysis {
    pub upstream: BTreeMap<String, BTreeSet<String>>,
    pub order: Vec<String>,
    /// Models whose query was traced.
    pub parsed: BTreeSet<String>,
    pub outputs: BTreeMap<String, Vec<String>>,
    pub lineage: BTreeMap<ColumnRef, BTreeSet<ColumnRef>>,
    pub records: BTreeMap<ColumnRef, ColumnLineage>,
    pub reverse: BTreeMap<ColumnRef, BTreeSet<ColumnRef>>,
    pub consumed: BTreeMap<String, BTreeSet<ColumnRef>>,
    pub conditions: BTreeMap<String, BTreeSet<ColumnRef>>,
    /// Tables some reader uses at table level only: every column of them counts as used.
    pub opaque_readers_of: BTreeSet<String>,
    /// Some model's reads are unknown entirely: no column can be called dead.
    pub blind: bool,
    pub diagnostics: Vec<PipelineDiagnostic>,
    pub statements_total: usize,
    pub statements_matched: usize,
    pub statements_by_model: BTreeMap<String, (usize, usize)>,
    pub external_reads: BTreeMap<String, BTreeSet<String>>,
    pub statement_reads: BTreeMap<String, BTreeSet<String>>,
    pub statement_writes: BTreeMap<String, BTreeSet<String>>,
    /// Tables each model's statements name, as spelled (for parsed graph edges).
    pub parsed_tables: BTreeMap<String, Vec<String>>,
    /// Tables other models' scripts write, with what those scripts read.
    pub written_into: BTreeMap<String, BTreeSet<String>>,
    /// Tables a masked template may read columns of, though their columns are unknown.
    pub template_reads: BTreeMap<String, BTreeSet<String>>,
    /// Tables other statements of a model read, with the words they may use as columns (`None`: any).
    pub script_reads: BTreeMap<String, BTreeMap<String, Option<BTreeSet<String>>>>,
    pub star_branch_tables: BTreeMap<String, BTreeSet<String>>,
    pub filters: BTreeMap<String, Option<ModelFilters>>,
    /// Models whose column tracing hit the time limit.
    pub skipped: BTreeSet<String>,
    /// Models whose queries were column-traced (every model, unless the pipeline has a
    /// [`crate::targeted::TraceScope`]).
    pub traced: BTreeSet<String>,
    /// With a trace scope: the models of the requested neighborhood (the rest of `traced` is
    /// only there so the neighborhood's columns resolve).
    pub shown: Option<BTreeSet<String>>,
    /// Each model's own traced query (final statement, temporary tables spliced in).
    pub queries: BTreeMap<String, Query>,
    /// Each model's unresolved column references.
    pub unresolved: BTreeMap<String, BTreeSet<String>>,
    /// Models whose lineage query calls a registered scalar SQL function: what was modeled and
    /// what was left as written (see [`crate::udf_model`]).
    pub udfs: BTreeMap<String, UdfExpansion>,
    /// Columns computed by a call that reads tables through its body (`udf_reads_tables`): the
    /// columns of those tables are not among their sources.
    pub body_columns: BTreeSet<ColumnRef>,
    /// Tables with loaded job writers ([`Pipeline::job_writers`]): each traced writer's own
    /// records, by writer index and column name.
    pub writer_records: BTreeMap<String, BTreeMap<usize, BTreeMap<String, ColumnLineage>>>,
    /// The row-scope conditions of each job writer as filters, by table and writer index.
    pub writer_scope: BTreeMap<String, BTreeMap<usize, Vec<ColumnFilter>>>,
    /// Per model: each `*` expanded and `INSERT` mapped with a known column list, and where
    /// that list came from.
    pub schema_expansions: BTreeMap<String, Vec<SchemaExpansion>>,
    /// Per model: tables it reads that the warehouse schema shows do not exist.
    pub missing_tables: BTreeMap<String, BTreeSet<String>>,
    /// Models whose own query leaves columns unknown but whose columns the schema lists, with
    /// those columns (lower case): lineage ends at them, as at the columns of a base table.
    pub listed_columns: BTreeMap<String, BTreeSet<String>>,
}

impl Analysis {
    /// Why a column with no lineage record is unknown, or `None` for a source column.
    pub fn untraced_reason(
        &self,
        column: &ColumnRef,
        models: &BTreeMap<String, Model>,
    ) -> Option<String> {
        if self.ends_at(&column.table, &column.column) {
            return None;
        }
        if let Some(outputs) = self.outputs.get(&column.table) {
            return Some(if outputs.iter().any(|o| o == "*") {
                // a star the model could not expand may say why (a missing table, a temporary
                // table whose query could not be followed)
                self.records
                    .get(&ColumnRef::new(column.table.clone(), "*"))
                    .and_then(|r| r.reason.clone())
                    .filter(|r| {
                        [MISSING_TABLE, "temporary_table", NOT_STATED].contains(&r.as_str())
                    })
                    .unwrap_or_else(|| "unexpanded_star".to_string())
            } else {
                "unknown_column".to_string()
            });
        }
        if models.contains_key(&column.table) {
            return Some("unparsed_model".to_string());
        }
        None
    }

    /// Whether the caller stated the lineage of some columns of this table, and nothing says which
    /// others it has.
    pub(crate) fn partly_stated(&self, table: &str) -> bool {
        self.records
            .get(&ColumnRef::new(table.to_string(), "*"))
            .is_some_and(|star| star.reason.as_deref() == Some(NOT_STATED))
    }

    /// Whether lineage ends at this column of a model because only the schema lists it.
    pub(crate) fn ends_at(&self, model: &str, column: &str) -> bool {
        self.listed_columns
            .get(model)
            .is_some_and(|columns| columns.contains(&column.to_lowercase()))
    }
}

#[derive(Debug, Clone)]
enum Naming {
    Own,
    Columns(Vec<String>),
    Positional,
}

#[derive(Debug, Clone)]
struct Prepared {
    query: Query,
    naming: Naming,
    /// Only the columns a MERGE or INSERT VALUES writes are known, not the whole table.
    partial: bool,
    /// An `INSERT` or `MERGE`: it fills a table that already exists, so the table's columns
    /// are the ones it was created with, not only the ones this statement writes.
    into_existing: bool,
}

struct Unit {
    writer: String,
    prepared: Prepared,
    /// The job writer it is ([`Pipeline::job_writers`]), by index.
    job: Option<usize>,
    /// The opaque temporary tables of a job writer's own script.
    hidden: Option<BTreeSet<String>>,
}

impl Unit {
    /// The table's own query: its outputs and filters are the model's.
    fn primary(&self, key: &str) -> bool {
        self.writer == key && self.job.unwrap_or(0) == 0
    }
}

pub(crate) struct SchemaCatalog<'a> {
    pub(crate) pipeline: &'a Pipeline,
    pub(crate) schema: &'a HashMap<String, Vec<String>>,
}

/// The reason and diagnostic code of an `INSERT` without a column list that selects a different
/// number of columns than its target's known column list.
pub(crate) const INSERT_COUNT_MISMATCH: &str = "insert_column_count_mismatch";

/// Every known table's columns after the analysis: declared sources and model outputs.
pub(crate) fn known_schema(pipeline: &Pipeline) -> HashMap<String, Vec<String>> {
    let mut schema: HashMap<String, Vec<String>> = HashMap::new();
    for (name, columns) in &pipeline.source_schema {
        let key = pipeline.resolve(name).unwrap_or_else(|| name.clone());
        let cols: Vec<String> = columns.keys().cloned().collect();
        schema.insert(key.to_lowercase(), cols.clone());
        schema.insert(name.to_lowercase(), cols);
    }
    for (key, outputs) in &pipeline.analysis().outputs {
        remember_outputs(&mut schema, key, outputs);
    }
    schema
}

/// The columns the warehouse schema snapshot lists for a table key or name, in order.
pub(crate) fn warehouse_columns(pipeline: &Pipeline, key: &str) -> Option<Vec<String>> {
    let snapshot = pipeline.warehouse_schema.as_ref()?;
    snapshot
        .columns(key, &pipeline.default_project, &pipeline.default_dataset)
        .map(|columns| columns.keys().cloned().collect::<Vec<_>>())
        .filter(|columns| !columns.is_empty())
}

/// Whether a table whose columns are unknown is known not to exist: no loaded model writes it,
/// no column list is known for it, and the warehouse schema snapshot covers its dataset without
/// listing it.
fn table_missing(pipeline: &Pipeline, schema: &HashMap<String, Vec<String>>, key: &str) -> bool {
    let Some(snapshot) = pipeline.warehouse_schema.as_ref() else {
        return false;
    };
    !schema.contains_key(&key.to_lowercase())
        && !pipeline.models.keys().any(|m| m.eq_ignore_ascii_case(key))
        && snapshot.is_missing(key, &pipeline.default_project, &pipeline.default_dataset)
}

/// Where the column list `schema` holds for a table came from (`origins` records the lists not
/// written by a model), or the snapshot when `schema` has none.
fn origin_of(
    schema: &HashMap<String, Vec<String>>,
    origins: &HashMap<String, SchemaOrigin>,
    key: &str,
) -> SchemaOrigin {
    let lower = key.to_lowercase();
    if schema.contains_key(&lower) {
        origins.get(&lower).copied().unwrap_or(SchemaOrigin::Model)
    } else {
        SchemaOrigin::Snapshot
    }
}

fn expansion(
    pipeline: &Pipeline,
    table: &str,
    kind: ExpansionKind,
    columns: Vec<String>,
    origin: SchemaOrigin,
) -> SchemaExpansion {
    let captured_at = (origin == SchemaOrigin::Snapshot)
        .then(|| {
            pipeline
                .warehouse_schema
                .as_ref()
                .and_then(|s| s.captured_at().map(str::to_string))
        })
        .flatten();
    SchemaExpansion {
        table: table.to_string(),
        kind,
        columns,
        origin,
        captured_at,
    }
}

fn remember_outputs(schema: &mut HashMap<String, Vec<String>>, key: &str, names: &[String]) {
    if names.iter().all(|name| name == "*") {
        return;
    }
    let key = key.to_lowercase();
    if names.iter().any(|name| name == "*") {
        // Preserve declared schemas when analysis only establishes some of a model's outputs.
        schema.entry(key).or_insert_with(|| names.to_vec());
    } else {
        schema.insert(key, names.to_vec());
    }
}

impl Catalog for SchemaCatalog<'_> {
    fn resolve(&self, table: &TableName) -> Option<String> {
        let name = table.dotted();
        if is_template_token(&table.name) {
            return None;
        }
        self.pipeline
            .resolve(&name)
            .or_else(|| self.pipeline.schema_table(&name).map(|t| t.name))
    }

    /// Known columns (loaded SQL, declared sources), then the warehouse schema snapshot.
    fn columns(&self, key: &str) -> Option<Vec<String>> {
        let hit = if key.bytes().any(|b| b.is_ascii_uppercase()) || !key.is_ascii() {
            self.schema.get(&key.to_lowercase())
        } else {
            self.schema.get(key)
        };
        hit.cloned()
            .or_else(|| {
                let found = self.pipeline.schema_table(key)?;
                self.schema.get(&found.key.to_lowercase()).cloned()
            })
            .or_else(|| warehouse_columns(self.pipeline, key))
    }

    fn missing(&self, key: &str) -> bool {
        table_missing(self.pipeline, self.schema, key)
    }

    /// Declared source columns, then the warehouse schema snapshot's for a table it alone knows:
    /// model outputs have no declared types here.
    fn column_type(&self, key: &str, column: &str) -> Option<String> {
        let owned_key = if key.bytes().any(|b| b.is_ascii_uppercase()) || !key.is_ascii() {
            key.to_lowercase()
        } else {
            key.to_string()
        };
        if !self.schema.contains_key(&owned_key) {
            let snapshot = self.pipeline.warehouse_schema.as_ref()?;
            let columns = snapshot.columns(
                key,
                &self.pipeline.default_project,
                &self.pipeline.default_dataset,
            )?;
            return columns
                .iter()
                .find(|(c, _)| c.eq_ignore_ascii_case(column))
                .map(|(_, t)| t.clone())
                .filter(|t| !t.is_empty());
        }
        let key = key.to_lowercase();
        let mut found = None;
        for (name, columns) in &self.pipeline.source_schema {
            let resolved = self
                .pipeline
                .resolve(name)
                .unwrap_or_else(|| name.clone())
                .to_lowercase();
            if resolved != key && name.to_lowercase() != key {
                continue;
            }
            let hits: Vec<&String> = columns
                .iter()
                .filter(|(c, _)| c.eq_ignore_ascii_case(column))
                .map(|(_, t)| t)
                .collect();
            // Two declarations of one column must agree, or the type is uncertain.
            match (hits.as_slice(), &found) {
                ([one], None) => found = Some((*one).clone()),
                ([one], Some(prev)) if prev == *one => {}
                _ => return None,
            }
        }
        found
    }
}

/// The query a model text resolves to, read as a model's own query is (final statement, temporary
/// tables spliced in), without the project's procedures and table functions. `None` when the
/// text gives no traceable query.
pub(crate) fn query_of_text(text: &str) -> Option<Query> {
    let sa = analyse_script_with(text, &IndexMap::new(), &IndexMap::new());
    prepare(&sa).map(|p| p.query)
}

/// `prepared` with the calls of `udfs` in its query modeled (see [`kumosql_sql::udf`]).
fn modeled(mut prepared: Prepared, udfs: &UdfRegistry, expansion: &mut UdfExpansion) -> Prepared {
    if !udfs.is_empty() {
        expansion.merge(inline_query(&mut prepared.query, udfs));
    }
    prepared
}

fn prepare(analysis: &ScriptAnalysis) -> Option<Prepared> {
    let statement = analysis.final_statement()?;
    let query = analysis.final_query_with_temps()?;
    let (naming, partial) = match statement {
        Statement::Insert(insert) => match &insert.source {
            InsertSource::Values(_) => (Naming::Own, true),
            InsertSource::Query(_) if !insert.columns.is_empty() => (
                Naming::Columns(insert.columns.iter().map(|c| c.value.clone()).collect()),
                false,
            ),
            InsertSource::Query(_) => (Naming::Positional, false),
        },
        Statement::Merge(_) => (Naming::Own, true),
        Statement::CreateView(view) if !view.columns.is_empty() => (
            Naming::Columns(view.columns.iter().map(|c| c.name.value.clone()).collect()),
            false,
        ),
        Statement::CreateTable(create) if create.query.is_some() && !create.columns.is_empty() => (
            Naming::Columns(
                create
                    .columns
                    .iter()
                    .map(|c| c.name.value.clone())
                    .collect(),
            ),
            false,
        ),
        _ => (Naming::Own, false),
    };
    let into_existing = matches!(statement, Statement::Insert(_) | Statement::Merge(_));
    Some(Prepared {
        query,
        naming,
        partial,
        into_existing,
    })
}

/// Give `key` the columns its `CREATE TABLE` declares: every declared column is an output (in
/// declared order, spelled as the statements that write it spell it, then any other column a
/// statement writes), a declared column no statement here writes is `unknown` with
/// `not_written`, and readers see the whole list, so a `SELECT *` over the table expands.
fn apply_declared(
    a: &mut Analysis,
    schema: &mut HashMap<String, Vec<String>>,
    key: &str,
    declared: &[String],
) {
    let star = ColumnRef::new(key.to_string(), "*");
    a.records.remove(&star);
    a.lineage.remove(&star);
    let mut written: Vec<String> = a
        .outputs
        .get(key)
        .into_iter()
        .flatten()
        .filter(|n| n.as_str() != "*")
        .cloned()
        .collect();
    for r in a.records.keys() {
        if r.table == key && r.path.is_empty() && !written.contains(&r.column) {
            written.push(r.column.clone());
        }
    }
    let mut names: Vec<String> = Vec::with_capacity(declared.len());
    for column in declared {
        let name = written
            .iter()
            .find(|w| w.eq_ignore_ascii_case(column))
            .cloned()
            .unwrap_or_else(|| column.clone());
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    for name in written {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    for name in &names {
        let r = ColumnRef::new(key.to_string(), name.clone());
        if !a.records.contains_key(&r) {
            a.records.insert(
                r.clone(),
                ColumnLineage::new(
                    r.clone(),
                    BTreeSet::new(),
                    LineageStatus::Unknown,
                    Transform::Unknown,
                    Some("not_written".into()),
                    None,
                ),
            );
            a.lineage.insert(r, BTreeSet::new());
        }
    }
    schema.insert(key.to_lowercase(), names.clone());
    a.outputs.insert(key.to_string(), names);
}

fn apply_naming(traced: &mut TracedQuery, names: &[String]) -> Option<Vec<(String, String)>> {
    if traced.opaque.is_some() || traced.columns.len() != names.len() || names.is_empty() {
        return None;
    }
    let mut renamed = Vec::new();
    for (column, name) in traced.columns.iter_mut().zip(names) {
        if !column.name.eq_ignore_ascii_case(name) && column.transform == Transform::Passthrough {
            column.transform = Transform::Rename;
        }
        renamed.push((column.name.to_lowercase(), name.to_lowercase()));
        column.name = name.clone();
    }
    Some(renamed)
}

fn degraded_message(analysis: &ScriptAnalysis, index: usize) -> String {
    let statement = &analysis.statements[index];
    let total = analysis.statements.len();
    let place = if total > 1 {
        format!("statement {} of {total}", statement.index + 1)
    } else {
        "statement".to_string()
    };
    let kept = if statement.degraded {
        "its tables are read from its tokens and its columns are unknown"
    } else {
        "its tables are unknown"
    };
    let detail = if statement.error.is_empty() {
        String::new()
    } else {
        format!(": {}", statement.error)
    };
    format!(
        "{place} (line {}) could not be parsed{detail}; {kept}",
        statement.line
    )
}

fn skip_message(analysis: &ScriptAnalysis) -> String {
    let kinds = analysis
        .untraced_kinds()
        .iter()
        .map(|(k, n)| format!("{k} x{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let skipped = analysis.untraced_kept() + analysis.unknown().len();
    format!(
        "{} statements; {} traced, {skipped} not traced (kinds: {kinds})",
        analysis.considered(),
        analysis.traced()
    )
}

fn parse_failure(sql: &str) -> Option<String> {
    match kumosql_sql::parse_statements(sql) {
        Ok(_) => None,
        Err(e) => Some(
            e.to_string()
                .lines()
                .next()
                .unwrap_or("parse error")
                .to_string(),
        ),
    }
}

fn located(analysis: &ScriptAnalysis) -> Option<usize> {
    analysis
        .statements
        .iter()
        .position(|s| s.disposition == Disposition::Unknown && (!s.error.is_empty() || s.degraded))
}

fn last_part(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).to_lowercase()
}

fn word_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("valid regex"))
}

fn string_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"'([^'\\]*(?:\\.[^'\\]*)*)'|"([^"\\]*(?:\\.[^"\\]*)*)"|`([^`]*)`"#)
            .expect("valid regex")
    })
}

/// Identifiers inside the string literals of masked JavaScript: SQL text a template may add.
fn masked_sql_words(texts: &[String]) -> BTreeSet<String> {
    let strings = string_re();
    let words = word_re();
    let mut out = BTreeSet::new();
    for text in texts {
        for caps in strings.captures_iter(text) {
            let inner = (1..=3).find_map(|i| caps.get(i)).map_or("", |m| m.as_str());
            for w in words.find_iter(inner) {
                out.insert(w.as_str().to_lowercase());
            }
        }
    }
    out
}

/// The calls in a `FROM` of table functions that BigQuery does not define (`ML.PREDICT` and
/// `VECTOR_SEARCH` are its own) and no text read here does, by name as written.
fn undefined_table_functions(query: &Query) -> BTreeSet<String> {
    struct Calls(BTreeSet<String>);
    impl Visitor for Calls {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::TableFunction { function, .. } = factor {
                let parts = function.name.parts();
                let own = parts.len() == 2
                    && ["ML", "AI"]
                        .iter()
                        .any(|n| parts[0].eq_ignore_ascii_case(n));
                if parts.len() > 1 && !own {
                    self.0.insert(parts.join("."));
                }
            }
        }
    }
    let mut calls = Calls(BTreeSet::new());
    walk_query(query, &mut calls);
    calls.0
}

fn note_side_reads(
    pipeline: &Pipeline,
    key: &str,
    tables: &[TableName],
    words: Option<std::collections::HashSet<String>>,
    script_reads: &mut BTreeMap<String, BTreeMap<String, Option<BTreeSet<String>>>>,
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for table in tables {
        let Some(resolved) = pipeline.resolve(&table.dotted()) else {
            continue;
        };
        if resolved == key {
            continue;
        }
        found.insert(resolved.clone());
        let known = script_reads.entry(key.to_string()).or_default();
        let entry = known
            .entry(resolved)
            .or_insert_with(|| Some(BTreeSet::new()));
        match (&words, entry.as_mut()) {
            (Some(w), Some(set)) => set.extend(w.iter().cloned()),
            _ => *entry = None,
        }
    }
    found
}

/// One analysis out of the analyses of independent parts of a pipeline (see
/// [`crate::session`]): the parts share no model and no table name, so per-model entries are
/// disjoint and shared entries are unions. The order is recomputed over the merged graph exactly as
/// [`run`] computes it, and diagnostics are sorted (model, code, message) because the parts were
/// analysed separately.
pub(crate) fn merge(parts: &[std::sync::Arc<Analysis>]) -> Analysis {
    fn union<K: Ord + Clone, V: Ord + Clone>(
        into: &mut BTreeMap<K, BTreeSet<V>>,
        from: &BTreeMap<K, BTreeSet<V>>,
    ) {
        for (k, v) in from {
            into.entry(k.clone()).or_default().extend(v.iter().cloned());
        }
    }
    let mut out = Analysis::default();
    for part in parts {
        // Destructured so a new field cannot be forgotten here.
        let Analysis {
            upstream,
            order: _,
            parsed,
            outputs,
            lineage,
            records,
            reverse,
            consumed,
            conditions,
            opaque_readers_of,
            blind,
            diagnostics,
            statements_total,
            statements_matched,
            statements_by_model,
            external_reads,
            statement_reads,
            statement_writes,
            parsed_tables,
            written_into,
            template_reads,
            script_reads,
            star_branch_tables,
            filters,
            skipped,
            traced,
            shown: _,
            queries,
            unresolved,
            udfs,
            body_columns,
            writer_records,
            writer_scope,
            schema_expansions,
            missing_tables,
            listed_columns,
        } = part.as_ref();
        out.writer_records
            .extend(writer_records.iter().map(|(k, v)| (k.clone(), v.clone())));
        out.writer_scope
            .extend(writer_scope.iter().map(|(k, v)| (k.clone(), v.clone())));
        union(&mut out.upstream, upstream);
        out.parsed.extend(parsed.iter().cloned());
        out.outputs
            .extend(outputs.iter().map(|(k, v)| (k.clone(), v.clone())));
        union(&mut out.lineage, lineage);
        out.records
            .extend(records.iter().map(|(k, v)| (k.clone(), v.clone())));
        union(&mut out.reverse, reverse);
        union(&mut out.consumed, consumed);
        union(&mut out.conditions, conditions);
        out.opaque_readers_of
            .extend(opaque_readers_of.iter().cloned());
        out.blind |= *blind;
        out.diagnostics.extend(diagnostics.iter().cloned());
        out.statements_total += statements_total;
        out.statements_matched += statements_matched;
        out.statements_by_model
            .extend(statements_by_model.iter().map(|(k, v)| (k.clone(), *v)));
        union(&mut out.external_reads, external_reads);
        union(&mut out.statement_reads, statement_reads);
        union(&mut out.statement_writes, statement_writes);
        for (k, v) in parsed_tables {
            out.parsed_tables
                .entry(k.clone())
                .or_default()
                .extend(v.iter().cloned());
        }
        union(&mut out.written_into, written_into);
        union(&mut out.template_reads, template_reads);
        for (k, v) in script_reads {
            out.script_reads
                .entry(k.clone())
                .or_default()
                .extend(v.iter().map(|(t, w)| (t.clone(), w.clone())));
        }
        union(&mut out.star_branch_tables, star_branch_tables);
        out.filters
            .extend(filters.iter().map(|(k, v)| (k.clone(), v.clone())));
        out.skipped.extend(skipped.iter().cloned());
        out.traced.extend(traced.iter().cloned());
        out.queries
            .extend(queries.iter().map(|(k, v)| (k.clone(), v.clone())));
        union(&mut out.unresolved, unresolved);
        out.udfs
            .extend(udfs.iter().map(|(k, v)| (k.clone(), v.clone())));
        out.body_columns.extend(body_columns.iter().cloned());
        out.schema_expansions.extend(
            schema_expansions
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        union(&mut out.missing_tables, missing_tables);
        union(&mut out.listed_columns, listed_columns);
    }
    out.order = ordered(&out.upstream).0;
    out.diagnostics
        .sort_by(|a, b| (&a.model, &a.code, &a.message).cmp(&(&b.model, &b.code, &b.message)));
    out
}

/// Models in dependency order, and the cyclic components (see [`crate::cycles`]).
///
/// A cycle never loops: its members come together, by name, once everything they read is placed,
/// and the models that read the cycle come after it. Only the members of a cycle are cyclic; a
/// model that merely reads one, or is read by one, is ordered like any other. A cycle nothing
/// else waits on comes after every model outside cycles.
fn ordered(upstream: &BTreeMap<String, BTreeSet<String>>) -> (Vec<String>, Vec<Vec<String>>) {
    let components = crate::cycles::cyclic_components(upstream);
    let mut component_of: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, members) in components.iter().enumerate() {
        for m in members {
            component_of.insert(m.as_str(), i);
        }
    }
    let same_component = |a: &str, b: &str| matches!((component_of.get(a), component_of.get(b)), (Some(x), Some(y)) if x == y);
    // parents each model waits for; those inside its own component do not count
    let mut waiting: BTreeMap<&str, usize> = upstream
        .iter()
        .map(|(k, parents)| {
            let outside = parents
                .iter()
                .filter(|p| upstream.contains_key(*p) && !same_component(p, k))
                .count();
            (k.as_str(), outside)
        })
        .collect();
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, parents) in upstream {
        for parent in parents {
            if upstream.contains_key(parent) && !same_component(parent, key) {
                children
                    .entry(parent.as_str())
                    .or_default()
                    .push(key.as_str());
            }
        }
    }
    let mut component_waiting: Vec<usize> = components
        .iter()
        .map(|members| members.iter().map(|m| waiting[m.as_str()]).sum())
        .collect();
    let mut ready: VecDeque<&str> = waiting
        .iter()
        .filter(|(k, d)| **d == 0 && !component_of.contains_key(**k))
        .map(|(k, _)| *k)
        .collect();
    let mut released: BTreeSet<usize> = (0..components.len())
        .filter(|i| component_waiting[*i] == 0)
        .collect();
    let mut order: Vec<String> = Vec::new();
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    loop {
        let batch: Vec<&str> = if let Some(key) = ready.pop_front() {
            vec![key]
        } else if let Some(first) = released.pop_first() {
            components[first].iter().map(String::as_str).collect()
        } else {
            break;
        };
        for key in batch {
            order.push(key.to_string());
            placed.insert(key);
            let mut next = children.get(key).cloned().unwrap_or_default();
            next.sort();
            for child in next {
                if placed.contains(child) {
                    continue;
                }
                if let Some(d) = waiting.get_mut(child) {
                    *d = d.saturating_sub(1);
                }
                match component_of.get(child) {
                    Some(&c) => {
                        component_waiting[c] = component_waiting[c].saturating_sub(1);
                        if component_waiting[c] == 0 {
                            released.insert(c);
                        }
                    }
                    None => {
                        if waiting.get(child) == Some(&0) {
                            ready.push_back(child);
                        }
                    }
                }
            }
        }
    }
    (order, components)
}

fn merge_records(before: &ColumnLineage, after: ColumnLineage) -> ColumnLineage {
    let mut sources = before.sources.clone();
    sources.extend(after.sources.iter().cloned());
    let filters = match (&before.filters, &after.filters) {
        (Some(a), Some(b)) => {
            let mut merged = a.clone();
            merged.extend(b.iter().filter(|f| !a.contains(f)).cloned());
            Some(merged)
        }
        _ => None,
    };
    // The logic stands when both writers compute the column the same way; otherwise neither
    // expression is the column's.
    let same = before.same_logic(&after);
    let with_logic = |mut record: ColumnLineage| {
        if same {
            record.expression = after.expression.clone();
            record.aggregation_keys = after.aggregation_keys.clone();
            record.partition_keys = after.partition_keys.clone();
            record.steps = after.steps.clone();
        }
        record
    };
    if before.status == LineageStatus::Unknown || after.status == LineageStatus::Unknown {
        return with_logic(ColumnLineage::new(
            after.column.clone(),
            sources,
            LineageStatus::Unknown,
            Transform::Unknown,
            after.reason.clone().or_else(|| before.reason.clone()),
            filters,
        ));
    }
    let status = if before.status == LineageStatus::Traced || after.status == LineageStatus::Traced
    {
        LineageStatus::Traced
    } else {
        LineageStatus::Constant
    };
    let transform = if before.transform == after.transform {
        before.transform
    } else {
        Transform::Union
    };
    with_logic(ColumnLineage::new(
        after.column.clone(),
        sources,
        status,
        transform,
        None,
        filters,
    ))
}

/// Add `names` to the table's output columns (a job writer other than the model's own).
fn add_outputs(a: &mut Analysis, key: &str, names: &[String]) {
    let outputs = a.outputs.entry(key.to_string()).or_default();
    for name in names {
        if !outputs.iter().any(|o| o.eq_ignore_ascii_case(name)) {
            outputs.push(name.clone());
        }
    }
}

/// The row-scope statements of every job writer ([`crate::writers::RowScope`]) read as filters:
/// each probe query is traced for the columns its conditions read. `DELETE` conditions (and a
/// `MERGE`'s `THEN DELETE` clauses) remove rows: they are added to the writer's own records, to
/// the table's records and model filters, and, for a writer that only removes rows, to every
/// writer's records. A `MERGE`'s `ON` condition is already a filter of the columns it writes.
fn apply_row_scope(a: &mut Analysis, pipeline: &Pipeline, schema: &HashMap<String, Vec<String>>) {
    use crate::writers::RowScopeKind;
    for (key, writers) in &pipeline.job_writers {
        let mut removing: BTreeMap<usize, Vec<ColumnFilter>> = BTreeMap::new();
        for (index, writer) in writers.writers.iter().enumerate() {
            let mut found: Vec<ColumnFilter> = Vec::new();
            for scope in &writer.row_scope {
                let Some(query) = query_of_text(&scope.probe) else {
                    continue;
                };
                let catalog = SchemaCatalog { pipeline, schema };
                let Ok(traced) = trace_query(&query, &catalog, None) else {
                    continue;
                };
                let Some(filters) = extract_model_filters(&traced, &[]) else {
                    continue;
                };
                let what = match scope.kind {
                    RowScopeKind::Delete => "delete",
                    RowScopeKind::MergeDelete => "merge delete",
                    RowScopeKind::MergeMatch => "merge on",
                };
                for mut filter in filters.rows {
                    filter.effect = match scope.kind {
                        RowScopeKind::MergeMatch => FilterEffect::MatchesOnly,
                        _ => FilterEffect::ExcludesRows,
                    };
                    filter.scope =
                        format!("{}: {what} (statement {})", writer.label(), scope.statement);
                    filter.touches = FilterTouch::Unattributed;
                    if scope.kind != RowScopeKind::MergeMatch {
                        removing.entry(index).or_default().push(filter.clone());
                    }
                    if !found.contains(&filter) {
                        found.push(filter);
                    }
                }
            }
            if !found.is_empty() {
                a.writer_scope
                    .entry(key.clone())
                    .or_default()
                    .insert(index, found);
            }
        }
        if removing.is_empty() {
            continue;
        }
        let everywhere: Vec<ColumnFilter> = removing
            .iter()
            .filter(|(index, _)| !writers.writers[**index].writes_values())
            .flat_map(|(_, f)| f.iter().cloned())
            .collect();
        let add = |record: &mut ColumnLineage, filters: &[ColumnFilter]| {
            if let Some(list) = record.filters.as_mut() {
                for filter in filters {
                    let mut filter = filter.clone();
                    filter.touches = crate::lineage_filters::touches(&filter, &record.sources);
                    if !list.contains(&filter) {
                        list.push(filter);
                    }
                }
            }
        };
        if let Some(by_writer) = a.writer_records.get_mut(key) {
            for (index, records) in by_writer.iter_mut() {
                let mut filters = removing.get(index).cloned().unwrap_or_default();
                filters.extend(everywhere.iter().cloned());
                for record in records.values_mut() {
                    add(record, &filters);
                }
            }
        }
        let all: Vec<ColumnFilter> = removing.values().flatten().cloned().collect();
        let mut touched = false;
        for (column, record) in a.records.iter_mut() {
            if &column.table == key {
                add(record, &all);
                touched = true;
            }
        }
        if !touched {
            continue;
        }
        if let Some(Some(model_filters)) = a.filters.get_mut(key) {
            for filter in &all {
                if !model_filters.rows.contains(filter) {
                    model_filters.rows.push(filter.clone());
                }
            }
        }
        let read: Vec<ColumnRef> = all.iter().flat_map(|f| f.columns.iter().cloned()).collect();
        a.consumed
            .entry(key.clone())
            .or_default()
            .extend(read.iter().cloned());
        a.conditions.entry(key.clone()).or_default().extend(read);
    }
}

/// Why a column is unknown when the caller stated the lineage of others of its table.
pub(crate) const NOT_STATED: &str = "not_stated";

fn apply_manual_lineage(
    a: &mut Analysis,
    schema: &mut HashMap<String, Vec<String>>,
    pipeline: &Pipeline,
    key: &str,
    manual_records: &[ColumnLineage],
) {
    if manual_records.is_empty() {
        return;
    }
    let mut outputs = a.outputs.get(key).cloned().unwrap_or_default();
    if outputs.is_empty() && pipeline.partial_lineage.contains(key) {
        outputs.push("*".into());
        let star = ColumnRef::new(key.to_string(), "*");
        let unknown = ColumnLineage::new(
            star.clone(),
            BTreeSet::new(),
            LineageStatus::Unknown,
            Transform::Unknown,
            Some(NOT_STATED.into()),
            None,
        );
        a.records.insert(star, unknown);
    }
    let mut consumed = a.consumed.remove(key).unwrap_or_default();
    let had_conditions = a.conditions.contains_key(key);
    let mut conditions = a.conditions.remove(key).unwrap_or_default();
    let mut all_filters_known = !a.outputs.contains_key(key) || had_conditions;

    for record in manual_records {
        let sources: BTreeSet<ColumnRef> = record
            .sources
            .iter()
            .map(|s| {
                let table = pipeline
                    .resolve(&s.table)
                    .unwrap_or_else(|| s.table.clone());
                ColumnRef::with_path(table, s.column.clone(), s.path.clone())
            })
            .collect();
        let col_ref = ColumnRef::with_path(
            key.to_string(),
            record.column.column.clone(),
            record.column.path.clone(),
        );
        if col_ref.path.is_empty()
            && !outputs
                .iter()
                .any(|o| o.eq_ignore_ascii_case(&col_ref.column))
        {
            outputs.push(col_ref.column.clone());
        }
        consumed.extend(sources.iter().cloned());
        match &record.filters {
            Some(filters) => {
                for f in filters {
                    for fc in &f.columns {
                        let t = pipeline
                            .resolve(&fc.table)
                            .unwrap_or_else(|| fc.table.clone());
                        let resolved_fc =
                            ColumnRef::with_path(t, fc.column.clone(), fc.path.clone());
                        consumed.insert(resolved_fc.clone());
                        conditions.insert(resolved_fc);
                    }
                }
            }
            None => {
                all_filters_known = false;
            }
        }
        let mut normalized = record.clone();
        normalized.column = col_ref.clone();
        normalized.sources = sources.clone();
        a.lineage.insert(col_ref.clone(), sources);
        a.records.insert(col_ref, normalized);
    }

    a.consumed.insert(key.to_string(), consumed);
    if all_filters_known {
        a.conditions.insert(key.to_string(), conditions);
    }
    if !outputs.is_empty() {
        if !outputs.iter().any(|o| o == "*") {
            schema.insert(key.to_lowercase(), outputs.clone());
        }
        a.outputs.insert(key.to_string(), outputs);
    }
}

/// The columns the schema lists for each model, by model key.
fn listed_model_columns(pipeline: &Pipeline) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, columns) in &pipeline.source_schema {
        // the name must be the model's up to its project: a suffix match is not enough
        let Some(key) = pipeline.resolve(name).filter(|key| {
            pipeline.models.contains_key(key)
                && crate::schema_names::same_table(pipeline, name, key)
        }) else {
            continue;
        };
        let listed = out.entry(key).or_default();
        for column in columns.keys() {
            if !listed.iter().any(|c| c.eq_ignore_ascii_case(column)) {
                listed.push(column.clone());
            }
        }
    }
    out
}

/// Columns every `*` of the query drops by `EXCEPT`: the model does not output them, whatever the
/// schema says.
fn excepted_columns(query: Option<&Query>, listed: &[String]) -> BTreeSet<String> {
    let Some(select) = query.and_then(crate::sqlutil::first_select) else {
        return BTreeSet::new();
    };
    let stars: Vec<_> = select
        .projection
        .iter()
        .filter_map(|item| match item {
            SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard { options, .. } => {
                Some(options)
            }
            SelectItem::Expr { .. } => None,
        })
        .collect();
    listed
        .iter()
        .filter(|column| {
            !stars.is_empty()
                && stars.iter().all(|o| {
                    o.except
                        .iter()
                        .any(|e| e.value.eq_ignore_ascii_case(column))
                })
        })
        .map(|column| column.to_lowercase())
        .collect()
}

/// The columns some `SELECT` of the query (any branch of a set operation) names itself.
fn written_columns(query: Option<&Query>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut pending: Vec<&SetExpr> = query.iter().map(|q| &q.body).collect();
    while let Some(body) = pending.pop() {
        match body {
            SetExpr::Select(select) => {
                out.extend(select.projection.iter().filter_map(|item| match item {
                    SelectItem::Expr { .. } => item.output_name().map(|n| n.to_lowercase()),
                    _ => None,
                }))
            }
            SetExpr::Query(inner) => pending.push(&inner.body),
            SetExpr::SetOperation { left, right, .. } => pending.extend([&**left, &**right]),
            SetExpr::From(_) => {}
        }
    }
    out
}

/// A model whose own query leaves columns unknown (a `*` that cannot be expanded, or SQL that
/// cannot be read) but whose columns the schema lists is a base table for those columns: lineage
/// ends at it. A column the query computes keeps its own record; one the schema does not list
/// stays unknown.
fn end_at_listed_columns(
    a: &mut Analysis,
    schema: &mut HashMap<String, Vec<String>>,
    key: &str,
    listed: &[String],
) {
    if a.skipped.contains(key) {
        // a time limit, not the query: its columns have formulas that were not traced
        return;
    }
    let outputs = a.outputs.get(key).cloned().unwrap_or_default();
    let written_here = written_columns(a.queries.get(key));
    // a record the unexpanded star left unknown says no more than the schema does, unless the
    // query names the column itself
    let left_by_star = |column: &str| {
        !written_here.contains(&column.to_lowercase())
            && a.records
                .get(&ColumnRef::new(key.to_string(), column.to_string()))
                .is_some_and(|r| {
                    r.status == LineageStatus::Unknown
                        && r.reason.as_deref() == Some("unexpanded_star")
                })
    };
    if !outputs.is_empty()
        && !outputs.iter().any(|o| o == "*")
        && !outputs.iter().any(|o| left_by_star(o))
    {
        return;
    }
    let unexplained: BTreeSet<String> = listed
        .iter()
        .map(|column| {
            outputs
                .iter()
                .find(|o| o.eq_ignore_ascii_case(column))
                .unwrap_or(column)
        })
        .filter(|name| {
            let record = ColumnRef::new(key.to_string(), (*name).clone());
            !a.records.contains_key(&record) || left_by_star(name)
        })
        .map(|name| name.to_lowercase())
        .collect();
    let excepted = excepted_columns(a.queries.get(key), listed);
    let mut names: Vec<String> = Vec::new();
    let mut ended: BTreeSet<String> = BTreeSet::new();
    for column in listed {
        let written = outputs.iter().find(|o| o.eq_ignore_ascii_case(column));
        if written.is_none() && excepted.contains(&column.to_lowercase()) {
            continue;
        }
        let name = written.unwrap_or(column).clone();
        let record = ColumnRef::new(key.to_string(), name.clone());
        if unexplained.contains(&name.to_lowercase()) {
            a.records.remove(&record);
            a.lineage.remove(&record);
            ended.insert(name.to_lowercase());
        }
        names.push(name);
    }
    for output in outputs {
        if output != "*" && !names.iter().any(|n| n.eq_ignore_ascii_case(&output)) {
            names.push(output);
        }
    }
    let star = ColumnRef::new(key.to_string(), "*");
    a.records.remove(&star);
    a.lineage.remove(&star);
    for diagnostic in &mut a.diagnostics {
        if diagnostic.model == key && diagnostic.code == "unexpanded_star" {
            diagnostic.message = "SELECT * over a table with unknown columns; the schema lists this model's columns, so column lineage ends at this model".to_string();
        }
    }
    schema.insert(key.to_lowercase(), names.clone());
    a.outputs.insert(key.to_string(), names);
    a.listed_columns.insert(key.to_string(), ended);
}

/// Kinds of statements that write a table and give no column of it a value, and the kind of
/// those that could not be read (each is a `parse_error` already).
const WRITES_WITHOUT_COLUMNS: &[&str] = &["delete", "truncate", "drop", "opaque"];

/// Run the analysis of `pipeline`.
pub(crate) fn run(pipeline: &Pipeline) -> Analysis {
    let mut a = Analysis::default();
    let mut manual_by_key: BTreeMap<String, Vec<ColumnLineage>> = BTreeMap::new();
    for (table, records) in &pipeline.manual_lineage {
        if records.is_empty() {
            continue;
        }
        let target_key = pipeline.resolve(table).unwrap_or_else(|| table.clone());
        manual_by_key
            .entry(target_key)
            .or_default()
            .extend(records.iter().cloned());
    }
    fn has_word_icase(text: &str, needle: &[u8]) -> bool {
        let bytes = text.as_bytes();
        let n = needle.len();
        if bytes.len() < n {
            return false;
        }
        let mut i = 0;
        while i + n <= bytes.len() {
            let matches = bytes[i..i + n]
                .iter()
                .zip(needle.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b);
            if matches {
                let left_ok =
                    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                let right_ok = i + n == bytes.len()
                    || !(bytes[i + n].is_ascii_alphanumeric() || bytes[i + n] == b'_');
                if left_ok && right_ok {
                    return true;
                }
            }
            i += 1;
        }
        false
    }
    static FUNCTION_WORD: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let function_word =
        FUNCTION_WORD.get_or_init(|| Regex::new(r"(?i)\btable\s+function\b").expect("valid regex"));
    let texts: Vec<&str> = pipeline
        .models
        .values()
        .flat_map(|m| std::iter::once(m.sql.as_str()).chain(m.scripts().map(String::as_str)))
        .collect();
    let procedures: IndexMap<String, Procedure> = collect_procedures(
        texts
            .iter()
            .copied()
            .filter(|t| has_word_icase(t, b"procedure")),
    );
    let functions: IndexMap<String, TableFunction> = collect_table_functions(
        texts
            .iter()
            .copied()
            .chain(pipeline.function_definitions.iter().map(String::as_str))
            .filter(|t| has_word_icase(t, b"table") && function_word.is_match(t)),
    );
    let project_udfs = crate::udf_model::project_registry(pipeline, &texts);
    // The two expensive steps go through the cache when the pipeline has one (it never changes a
    // result: see crate::analysis_cache).
    let cache = pipeline.cache.as_deref();
    let script_context = cache.and_then(|_| ScriptContext::new(&procedures, &functions));
    let analyse = |text: &str| -> ScriptAnalysis {
        match cache {
            Some(cache) => cache.script(text, script_context.as_ref(), || {
                analyse_script_with(text, &procedures, &functions)
            }),
            None => analyse_script_with(text, &procedures, &functions),
        }
    };
    let trace = |query: &Query, catalog: &SchemaCatalog, deadline: Option<Instant>| match cache {
        Some(cache) => cache.trace(query, pipeline.limits, catalog, deadline),
        None => trace_query(query, catalog, deadline),
    };

    let resolve_or_spelled =
        |t: &TableName| pipeline.resolve(&t.dotted()).unwrap_or_else(|| t.dotted());
    let mut written: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut operation_readers: BTreeSet<String> = BTreeSet::new();
    let mut table_reading_functions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut prepared_by_key: BTreeMap<String, Prepared> = BTreeMap::new();
    let mut writes_into: BTreeMap<String, Vec<Unit>> = BTreeMap::new();
    let mut job_units: BTreeMap<String, Vec<Unit>> = BTreeMap::new();
    let mut script_opaque: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut unresolved_tables: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut ambiguous_tables: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut blind_models: Vec<String> = Vec::new();
    let mut incremental_prepared: BTreeMap<String, Prepared> = BTreeMap::new();
    // Columns a `CREATE TABLE t (a INT64, ...)` anywhere in the project gives a known table.
    let mut declared: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Column lists of `CREATE TABLE` statements in loaded job scripts (crate::job_sql), which a
    // job step's own SQL no longer holds.
    for (table, columns) in &pipeline.script_columns {
        let key = pipeline.resolve(table).unwrap_or_else(|| table.clone());
        declared.entry(key).or_insert_with(|| columns.clone());
    }
    let mut note_declared = |sa: &ScriptAnalysis| {
        for (table, columns) in &sa.declared_columns {
            // a table outside the pipeline keeps its name: readers of it see these columns
            let name = table.dotted();
            let key = pipeline.resolve(&name).unwrap_or(name);
            declared.entry(key).or_insert_with(|| columns.clone());
        }
    };

    struct PreAnalyzed {
        main: Option<ScriptAnalysis>,
        scripts: Vec<ScriptAnalysis>,
        incremental_query: Option<ScriptAnalysis>,
        jobs: Vec<(usize, ScriptAnalysis)>,
    }
    let model_entries: Vec<(&String, &Model)> = pipeline.models.iter().collect();
    let pre_analyzed: Vec<PreAnalyzed> = if cache.is_none() {
        kumosql_core::parallel::par_map_balanced(&model_entries, 16, |(key, model)| {
            let main = (!model.sql.trim().is_empty())
                .then(|| analyse_script_with(&model.sql, &procedures, &functions));
            let scripts: Vec<ScriptAnalysis> = model
                .scripts()
                .map(|s| analyse_script_with(s, &procedures, &functions))
                .collect();
            let incremental_query = model
                .incremental_query
                .as_deref()
                .map(|t| analyse_script_with(t, &procedures, &functions));
            let job_writers = pipeline
                .job_writers
                .get(*key)
                .filter(|_| model.job_id.is_some());
            let jobs: Vec<(usize, ScriptAnalysis)> = job_writers
                .into_iter()
                .flat_map(|w| w.writers.iter().enumerate().skip(1))
                .filter(|(_, w)| w.writes_values())
                .map(|(i, w)| (i, analyse_script_with(&w.sql, &procedures, &functions)))
                .collect();
            PreAnalyzed {
                main,
                scripts,
                incremental_query,
                jobs,
            }
        })
    } else {
        Vec::new()
    };
    let mut pre_iter = pre_analyzed.into_iter();

    for (key, model) in &pipeline.models {
        let mut pre = pre_iter.next();
        let has_manual = manual_by_key.contains_key(key);
        let udfs = crate::udf_model::model_registry(&project_udfs, model);
        let mut udf_expansion = UdfExpansion::default();
        let mut parents: BTreeSet<String> = model
            .dependencies
            .iter()
            .filter_map(|dep| pipeline.resolve(&dep.key()))
            .filter(|r| r != key)
            .collect();
        let mut analysis: Option<ScriptAnalysis> = None;
        let mut prepared: Option<Prepared> = None;
        // the table whose columns the SQL of an operation is traced into
        let mut traced_target: Option<String> = None;
        if !model.sql.trim().is_empty() {
            let sa = pre
                .as_mut()
                .and_then(|p| p.main.take())
                .unwrap_or_else(|| analyse(&model.sql));
            note_declared(&sa);
            if model.is_query() {
                prepared = prepare(&sa);
            } else if let (Some(found), Some(target)) = (prepare(&sa), sa.final_target()) {
                let is_write = match sa.final_statement() {
                    Some(Statement::Merge(_) | Statement::Insert(_)) => true,
                    Some(Statement::CreateTable(create)) => {
                        create.query.is_none()
                            && create
                                .copy
                                .as_ref()
                                .is_some_and(|copy| copy.kind == CopyKind::Copy)
                    }
                    _ => false,
                };
                if is_write {
                    traced_target = pipeline.resolve(&target.dotted());
                    match traced_target.clone() {
                        Some(resolved) if &resolved == key => prepared = Some(found),
                        Some(resolved) => writes_into.entry(resolved).or_default().push(Unit {
                            writer: key.clone(),
                            prepared: modeled(found, &udfs, &mut udf_expansion),
                            job: None,
                            hidden: None,
                        }),
                        None => {}
                    }
                }
            }
            analysis = Some(sa);
        }
        if let Some(sa) = &analysis {
            a.statement_reads
                .entry(key.clone())
                .or_default()
                .extend(sa.all_reads().iter().map(resolve_or_spelled));
            a.statement_writes
                .entry(key.clone())
                .or_default()
                .extend(sa.writes.iter().map(|w| resolve_or_spelled(&w.table)));
            let considered = if model.is_query() {
                sa.considered().max(1)
            } else {
                sa.considered()
            };
            let matched = if prepared.is_some() {
                sa.traced().min(considered)
            } else {
                0
            };
            let kept = sa.counts().get(&Disposition::Kept).copied().unwrap_or(0);
            let unknown = sa.unknown().len();
            if model.is_query() {
                a.statements_total += considered;
                a.statements_matched += matched;
                a.statements_by_model
                    .insert(key.clone(), (considered, matched));
                if prepared.is_none() && has_manual {
                    // Stub models with manual lineage carry no query of their own.
                } else if prepared.is_none() && kept > 0 && unknown == 0 && sa.untraced_kept() > 0 {
                    a.diagnostics.push(PipelineDiagnostic::new(
                        key.clone(),
                        "skipped_statements",
                        skip_message(sa),
                    ));
                } else if prepared.is_none() {
                    let failure = located(sa)
                        .map(|i| degraded_message(sa, i))
                        .or_else(|| parse_failure(&model.sql));
                    a.diagnostics.push(match failure {
                        Some(message) => {
                            PipelineDiagnostic::new(key.clone(), "parse_error", message)
                        }
                        None => PipelineDiagnostic::new(
                            key.clone(),
                            "no_query",
                            "model has no parseable query",
                        ),
                    });
                } else if sa.untraced_kept() > 0 || unknown > 0 {
                    a.diagnostics.push(PipelineDiagnostic::new(
                        key.clone(),
                        "skipped_statements",
                        skip_message(sa),
                    ));
                    if let Some(i) = located(sa) {
                        a.diagnostics.push(PipelineDiagnostic::new(
                            key.clone(),
                            "parse_error",
                            degraded_message(sa, i),
                        ));
                    }
                }
            } else if unknown > 0 {
                if let Some(i) = located(sa) {
                    a.diagnostics.push(PipelineDiagnostic::new(
                        key.clone(),
                        "parse_error",
                        degraded_message(sa, i),
                    ));
                }
                let unread: Vec<_> = sa
                    .unknown()
                    .into_iter()
                    .filter(|s| s.error.is_empty() && !s.degraded)
                    .collect();
                if !unread.is_empty() {
                    let inside = unread.iter().filter(|s| !s.nested.is_empty()).count();
                    let counted = unread.len() - inside;
                    let mut what = if counted > 0 {
                        format!("{counted} of {considered} {} statements", model.kind)
                    } else {
                        String::new()
                    };
                    if inside > 0 {
                        if !what.is_empty() {
                            what.push_str(" and ");
                        }
                        what.push_str(&format!("{inside} statements inside procedures they call"));
                    }
                    a.diagnostics.push(PipelineDiagnostic::new(
                        key.clone(),
                        "unparsed_operation",
                        format!("{what} could not be read; tables they read or write may have no edges here"),
                    ));
                }
            }
            if sa.counts().values().sum::<usize>() > 1 {
                a.diagnostics.push(PipelineDiagnostic::new(
                    key.clone(),
                    "script_summary",
                    sa.summary(),
                ));
            }
            let opaque: BTreeSet<String> =
                sa.opaque_temps.keys().map(|k| k.to_lowercase()).collect();
            let mut tables: Vec<TableName> = Vec::new();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            if let Some(p) = &prepared {
                for table in p.query.referenced_tables() {
                    if table.project.is_none()
                        && table.dataset.is_none()
                        && opaque.contains(&table.name.to_lowercase())
                    {
                        continue;
                    }
                    if seen.insert(table.key()) {
                        tables.push(table);
                    }
                }
                a.parsed.insert(key.clone());
                script_opaque.insert(key.clone(), opaque.clone());
            }
            for table in sa.all_reads() {
                if seen.insert(table.key()) {
                    tables.push(table);
                }
            }
            let spelled: Vec<String> = tables.iter().map(TableName::dotted).collect();
            a.parsed_tables
                .entry(key.clone())
                .or_default()
                .extend(spelled);
            for table in &tables {
                let name = table.dotted();
                match pipeline.resolve(&name) {
                    Some(resolved) if &resolved != key => {
                        parents.insert(resolved);
                    }
                    Some(_) => {}
                    None if !table.name.is_empty() => {
                        let bucket = if pipeline.is_ambiguous(&name) {
                            &mut ambiguous_tables
                        } else {
                            &mut unresolved_tables
                        };
                        bucket.entry(key.clone()).or_default().insert(name.clone());
                        let members: Vec<String> = pipeline
                            .wildcard_members(&name)
                            .into_iter()
                            .filter(|m| m != key)
                            .collect();
                        operation_readers.extend(members.iter().cloned());
                        parents.extend(members);
                    }
                    None => {}
                }
            }
            for write in &sa.writes {
                let Some(target) = pipeline.resolve(&write.table.dotted()) else {
                    continue;
                };
                if &target == key {
                    continue;
                }
                let feeds = written.entry(target.clone()).or_default();
                for source in &write.sources {
                    if let Some(r) = pipeline.resolve(&source.dotted()) {
                        if r != target {
                            feeds.insert(r);
                        }
                    }
                }
            }
        }
        let mut script_sas = pre
            .as_mut()
            .map(|p| std::mem::take(&mut p.scripts).into_iter());
        for (index, script) in model.scripts().enumerate() {
            let extra = script_sas
                .as_mut()
                .and_then(Iterator::next)
                .unwrap_or_else(|| analyse(script));
            note_declared(&extra);
            let reads = extra.all_reads();
            a.statement_reads
                .entry(key.clone())
                .or_default()
                .extend(reads.iter().map(resolve_or_spelled));
            a.statement_writes
                .entry(key.clone())
                .or_default()
                .extend(extra.writes.iter().map(|w| resolve_or_spelled(&w.table)));
            if !reads.is_empty() {
                a.parsed_tables
                    .entry(key.clone())
                    .or_default()
                    .extend(reads.iter().map(TableName::dotted));
                note_side_reads(
                    pipeline,
                    key,
                    &reads,
                    column_words(script),
                    &mut a.script_reads,
                );
            }
            for table in &reads {
                if let Some(resolved) = pipeline.resolve(&table.dotted()) {
                    if &resolved != key {
                        parents.insert(resolved.clone());
                        operation_readers.insert(resolved);
                    }
                }
            }
            for write in &extra.writes {
                let Some(target) = pipeline.resolve(&write.table.dotted()) else {
                    continue;
                };
                if &target == key {
                    continue;
                }
                let feeds = written.entry(target.clone()).or_default();
                for source in &write.sources {
                    if let Some(r) = pipeline.resolve(&source.dotted()) {
                        if r != target {
                            feeds.insert(r);
                        }
                    }
                }
            }
            if !extra.unknown().is_empty() {
                a.diagnostics.push(PipelineDiagnostic::new(
                    key.clone(),
                    "script_summary",
                    format!(
                        "pre/post operations: {} of {} statements could not be read",
                        extra.unknown().len(),
                        extra.considered()
                    ),
                ));
            }
            let incremental_index = model.pre_operations.len() + model.post_operations.len();
            // Only a compiled graph's incremental_sql can supply a query here.
            // SQLX incremental operations are side scripts even without a query variant.
            if index == incremental_index && !model.incremental_sql.is_empty() && model.is_query() {
                if let Some(p) = prepare(&extra) {
                    incremental_prepared.insert(key.clone(), modeled(p, &udfs, &mut udf_expansion));
                }
            }
        }
        if let Some(text) = &model.incremental_query {
            let extra = pre
                .as_mut()
                .and_then(|p| p.incremental_query.take())
                .unwrap_or_else(|| analyse(text));
            let reads = extra.all_reads();
            a.parsed_tables
                .entry(key.clone())
                .or_default()
                .extend(reads.iter().map(TableName::dotted));
            for table in &reads {
                if let Some(resolved) = pipeline.resolve(&table.dotted()) {
                    if &resolved != key {
                        parents.insert(resolved);
                    }
                }
            }
            if model.is_query() {
                if let Some(p) = prepare(&extra) {
                    incremental_prepared.insert(key.clone(), modeled(p, &udfs, &mut udf_expansion));
                }
            }
        }
        if let Some(sa) = &analysis {
            for table in sa.definition_reads.values() {
                if let Some(resolved) = pipeline.resolve(&table.dotted()) {
                    if &resolved != key {
                        operation_readers.insert(resolved);
                    }
                }
            }
            if !sa.side_reads.is_empty() {
                let side: Vec<TableName> = sa.side_reads.values().cloned().collect();
                operation_readers.extend(note_side_reads(
                    pipeline,
                    key,
                    &side,
                    column_words(&model.sql),
                    &mut a.script_reads,
                ));
            }
        }
        let untraced: Vec<&str> = analysis
            .iter()
            .filter(|_| !model.is_query())
            .flat_map(|sa| &sa.writes)
            .filter(|write| {
                !write.sources.is_empty() && !WRITES_WITHOUT_COLUMNS.contains(&write.kind.as_str())
            })
            .filter(|write| {
                pipeline
                    .resolve(&write.table.dotted())
                    .is_some_and(|table| {
                        traced_target.as_ref() != Some(&table)
                            && !manual_by_key.contains_key(&table)
                    })
            })
            .map(|write| write.kind.as_str())
            .collect();
        if !untraced.is_empty() {
            let kinds: BTreeSet<&str> = untraced.iter().copied().collect();
            a.diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "untraced_operation",
                format!(
                    "{} write(s) into tables of the project are not traced to columns ({}); lineage of those columns stops here",
                    untraced.len(),
                    kinds.into_iter().collect::<Vec<_>>().join(", ")
                ),
            ));
        }
        let kept = analysis.as_ref().map_or(0, |sa| {
            sa.counts().get(&Disposition::Kept).copied().unwrap_or(0)
        });
        let columns_known = analysis.as_ref().is_some_and(|sa| {
            sa.unknown().is_empty() && sa.untraced_kept() == 0 && (prepared.is_some() || kept == 0)
        });
        if !model.sql.trim().is_empty()
            && model.dependencies.is_empty()
            && !columns_known
            && !has_manual
        {
            let table_level = analysis
                .as_ref()
                .is_some_and(|sa| sa.unknown().is_empty() && (prepared.is_some() || kept > 0));
            if table_level {
                operation_readers.extend(parents.iter().cloned());
            } else {
                blind_models.push(key.clone());
            }
        }
        if let Some(p) = prepared {
            // `model_query` keeps the query as written; lineage reads the modeled one.
            a.queries.insert(key.clone(), p.query.clone());
            prepared_by_key.insert(key.clone(), modeled(p, &udfs, &mut udf_expansion));
        }
        // every other loaded job writer of the table is traced into it as well
        let job_writers = pipeline
            .job_writers
            .get(key)
            .filter(|_| model.job_id.is_some());
        let mut job_sas: HashMap<usize, ScriptAnalysis> = pre
            .as_mut()
            .map(|p| std::mem::take(&mut p.jobs).into_iter().collect())
            .unwrap_or_default();
        for (index, writer) in job_writers
            .into_iter()
            .flat_map(|w| w.writers.iter().enumerate().skip(1))
        {
            if !writer.writes_values() {
                continue;
            }
            let sa = job_sas
                .remove(&index)
                .unwrap_or_else(|| analyse(&writer.sql));
            note_declared(&sa);
            let mut reads = sa.all_reads();
            if let Some(found) = prepare(&sa) {
                reads.extend(found.query.referenced_tables());
                let hidden: BTreeSet<String> =
                    sa.opaque_temps.keys().map(|k| k.to_lowercase()).collect();
                let mut found = modeled(found, &udfs, &mut udf_expansion);
                found.partial = true;
                job_units.entry(key.clone()).or_default().push(Unit {
                    writer: key.clone(),
                    prepared: found,
                    job: Some(index),
                    hidden: Some(hidden),
                });
            }
            a.statement_reads
                .entry(key.clone())
                .or_default()
                .extend(reads.iter().map(resolve_or_spelled));
            let spelled: Vec<String> = reads.iter().map(TableName::dotted).collect();
            a.parsed_tables
                .entry(key.clone())
                .or_default()
                .extend(spelled);
            for table in &reads {
                if let Some(resolved) = pipeline.resolve(&table.dotted()) {
                    if &resolved != key {
                        parents.insert(resolved);
                    }
                }
            }
        }
        if !udf_expansion.is_empty() {
            // the tables a body reads are read by the model that calls the function
            let bodies = crate::udf_model::body_reads(&udfs, &udf_expansion);
            for found in bodies.values() {
                for table in &found.tables {
                    let name = table.dotted();
                    match pipeline.resolve(&name) {
                        Some(resolved) if &resolved != key => {
                            parents.insert(resolved);
                        }
                        Some(_) => {}
                        None if pipeline.is_ambiguous(&name) => {
                            ambiguous_tables
                                .entry(key.clone())
                                .or_default()
                                .insert(name);
                        }
                        None => {
                            unresolved_tables
                                .entry(key.clone())
                                .or_default()
                                .insert(name);
                        }
                    }
                }
                a.parsed_tables
                    .entry(key.clone())
                    .or_default()
                    .extend(found.tables.iter().map(TableName::dotted));
                operation_readers.extend(note_side_reads(
                    pipeline,
                    key,
                    &found.tables,
                    found.words.clone(),
                    &mut a.script_reads,
                ));
            }
            a.diagnostics.extend(crate::udf_model::gap_diagnostics(
                key,
                &udf_expansion,
                &bodies,
            ));
            if !bodies.is_empty() {
                table_reading_functions.insert(key.clone(), bodies.into_keys().collect());
            }
            a.udfs.insert(key.clone(), udf_expansion);
        }
        a.upstream.insert(key.clone(), parents);
    }
    for (target_key, records) in &manual_by_key {
        let parents = a.upstream.entry(target_key.clone()).or_default();
        for record in records {
            for src in &record.sources {
                let src_key = pipeline
                    .resolve(&src.table)
                    .unwrap_or_else(|| src.table.clone());
                if &src_key != target_key {
                    parents.insert(src_key);
                }
            }
        }
    }
    for (target, sources) in &written {
        let entry = a.upstream.entry(target.clone()).or_default();
        entry.extend(sources.iter().filter(|s| *s != target).cloned());
    }
    a.written_into = written
        .iter()
        .map(|(t, s)| {
            (
                t.clone(),
                s.iter()
                    .filter(|x| *x != t)
                    .cloned()
                    .collect::<BTreeSet<_>>(),
            )
        })
        .filter(|(_, s)| !s.is_empty())
        .collect();

    let mut diagnostics = std::mem::take(&mut a.diagnostics);
    let (order, cyclic) = ordered(&a.upstream);
    a.order = order;
    if !cyclic.is_empty() {
        let report = crate::cycles::build(pipeline, &a.upstream, &a.statement_reads);
        for member in cyclic.iter().flatten() {
            let found = report.for_model(member);
            let message = match found.first() {
                Some(cycle) => format!(
                    "dependency cycle between models ({}: {})",
                    cycle.class.code(),
                    crate::cycles::path_text(cycle)
                ),
                None => "dependency cycle between models".to_string(),
            };
            diagnostics.push(PipelineDiagnostic::new(member.clone(), "cycle", message));
        }
    }
    a.diagnostics = diagnostics;
    a.opaque_readers_of = operation_readers;

    // A targeted query (see `crate::targeted`) traces only the neighborhood it asks about and what
    // that neighborhood needs to resolve its columns; every other model is read for its table
    // edges above and left alone below.
    let scope = pipeline
        .trace_scope
        .as_ref()
        .map(|scope| scope.neighborhood(&a.upstream));
    a.shown = scope.as_ref().map(|(shown, _)| shown.clone());

    // the schema every query is traced against: declared sources, then each model's outputs
    // (the warehouse schema snapshot answers for tables none of these knows: SchemaCatalog)
    let mut schema: HashMap<String, Vec<String>> = HashMap::new();
    // where a list in `schema` came from, when not from a model's outputs
    let mut origins: HashMap<String, SchemaOrigin> = HashMap::new();
    let script_col_keys_lower: std::collections::HashSet<String> = pipeline
        .script_columns
        .keys()
        .map(|t| t.to_lowercase())
        .collect();
    for (name, columns) in &pipeline.source_schema {
        let key = pipeline.resolve(name).unwrap_or_else(|| name.clone());
        let cols: Vec<String> = columns.keys().cloned().collect();
        let key_lower = key.to_lowercase();
        let name_lower = name.to_lowercase();
        let origin = if script_col_keys_lower.contains(&name_lower)
            || script_col_keys_lower.contains(&key_lower)
        {
            SchemaOrigin::Script
        } else {
            SchemaOrigin::Declared
        };
        for lower in [key_lower, name_lower] {
            origins.insert(lower.clone(), origin);
            schema.insert(lower, cols.clone());
        }
    }
    // a script's own `CREATE TABLE` column list for a table no model writes
    for (key, columns) in &declared {
        let lower = key.to_lowercase();
        if !pipeline.models.contains_key(key) && !schema.contains_key(&lower) {
            origins.insert(lower.clone(), SchemaOrigin::Script);
            schema.insert(lower, columns.clone());
        }
    }

    let listed = listed_model_columns(pipeline);
    let limits: LineageLimits = pipeline.limits;
    let total_deadline = LineageLimits::duration(limits.total_secs).map(|d| Instant::now() + d);
    for (key, writers) in &pipeline.job_writers {
        if let Some(columns) = &writers.declared_columns {
            declared
                .entry(key.clone())
                .or_insert_with(|| columns.clone());
        }
    }
    let mut remaining_set: BTreeSet<String> = a
        .order
        .iter()
        .filter(|k| scope.as_ref().is_none_or(|(_, needed)| needed.contains(*k)))
        .cloned()
        .collect();
    struct PreTraced {
        traced: std::result::Result<TracedQuery, TraceError>,
        incremental: Option<TracedQuery>,
    }
    let mut pre_traced: HashMap<String, PreTraced> = HashMap::new();
    let order_snapshot = a.order.clone();
    let mut wave_check_pending = cache.is_none();

    for key in order_snapshot {
        if scope
            .as_ref()
            .is_some_and(|(_, needed)| !needed.contains(&key))
        {
            continue;
        }
        if cache.is_none() && (wave_check_pending || !pre_traced.contains_key(&key)) {
            wave_check_pending = false;
            let ready_keys: Vec<String> = remaining_set
                .iter()
                .filter(|cand| {
                    if pre_traced.contains_key(*cand)
                        || writes_into.contains_key(*cand)
                        || job_units.contains_key(*cand)
                        || declared.contains_key(*cand)
                        || manual_by_key.contains_key(*cand)
                    {
                        return false;
                    }
                    let Some(prep) = prepared_by_key.get(*cand) else {
                        return false;
                    };
                    if a.upstream.get(*cand).is_some_and(|ps| {
                        ps.iter().any(|p| p != *cand && remaining_set.contains(p))
                    }) {
                        return false;
                    }
                    // Ensure no referenced table is still pending in this or a later wave.
                    !prep.query.referenced_tables().iter().any(|t| {
                        pipeline
                            .resolve(&t.dotted())
                            .is_some_and(|r| r != **cand && remaining_set.contains(&r))
                    })
                })
                .cloned()
                .collect();
            if ready_keys.len() >= 2 {
                let catalog = SchemaCatalog {
                    pipeline,
                    schema: &schema,
                };
                let results = kumosql_core::parallel::par_map_balanced(&ready_keys, 2, |cand| {
                    let now = Instant::now();
                    let model_deadline =
                        LineageLimits::duration(limits.per_model_secs).map(|d| now + d);
                    let deadline = match (model_deadline, total_deadline) {
                        (Some(x), Some(y)) => Some(x.min(y)),
                        (x, y) => x.or(y),
                    };
                    let prep = &prepared_by_key[cand];
                    let traced = trace_query(&prep.query, &catalog, deadline);
                    let incremental = if traced.is_ok() {
                        incremental_prepared
                            .get(cand)
                            .and_then(|inc| trace_query(&inc.query, &catalog, deadline).ok())
                    } else {
                        None
                    };
                    PreTraced {
                        traced,
                        incremental,
                    }
                });
                for (cand, pt) in ready_keys.into_iter().zip(results) {
                    pre_traced.insert(cand, pt);
                }
            }
        }
        remaining_set.remove(&key);
        let mut model_pre_traced = pre_traced.remove(&key);
        a.traced.insert(key.clone());
        let mut units: Vec<Unit> = Vec::new();
        let job_model = pipeline
            .models
            .get(&key)
            .is_some_and(|m| m.job_id.is_some())
            && pipeline.job_writers.contains_key(&key);
        let own_prepared = prepared_by_key.remove(&key);
        let own_into_existing = own_prepared.as_ref().is_none_or(|p| p.into_existing);
        if let Some(p) = own_prepared {
            units.push(Unit {
                writer: key.clone(),
                prepared: p,
                job: job_model.then_some(0),
                hidden: None,
            });
        }
        units.extend(
            writes_into
                .remove(&key)
                .unwrap_or_default()
                .into_iter()
                .map(|mut u| {
                    u.prepared.partial = true;
                    u
                }),
        );
        units.extend(job_units.remove(&key).unwrap_or_default());
        // A table its CREATE TABLE gives columns to, filled by INSERT or MERGE (or not filled
        // here at all), has those columns whichever of them the statements here write.
        let shape: Option<Vec<String>> = declared.get(&key).filter(|_| own_into_existing).cloned();
        if let Some(columns) = &shape {
            schema.insert(key.to_lowercase(), columns.clone());
            origins.insert(key.to_lowercase(), SchemaOrigin::Script);
        }
        let manual_records = manual_by_key.get(&key);
        if units.is_empty() && manual_records.is_none() {
            let parents = a.upstream.get(&key).cloned().unwrap_or_default();
            a.opaque_readers_of.extend(parents);
            if let Some(columns) = &shape {
                apply_declared(&mut a, &mut schema, &key, columns);
            } else if let Some(columns) = listed.get(&key) {
                if !pipeline.job_writers.contains_key(&key) {
                    end_at_listed_columns(&mut a, &mut schema, &key, columns);
                }
            }
            continue;
        }
        let mut skipped_columns = 0usize;
        let mut skipped_total = 0usize;
        for (unit_index, unit) in units.iter().enumerate() {
            let now = Instant::now();
            let model_deadline = LineageLimits::duration(limits.per_model_secs).map(|d| now + d);
            let deadline = match (model_deadline, total_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let catalog = SchemaCatalog {
                pipeline,
                schema: &schema,
            };
            let traced = match (unit_index, model_pre_traced.as_mut()) {
                (0, Some(pt)) => std::mem::replace(&mut pt.traced, Err(TraceError::Timeout)),
                _ => trace(&unit.prepared.query, &catalog, deadline),
            };
            let writer_model = pipeline.models.get(&unit.writer);
            let mut traced = match traced {
                Ok(t) => t,
                Err(TraceError::Timeout) => {
                    let names = unit
                        .prepared
                        .query
                        .output_names()
                        .unwrap_or_else(|| vec!["*".to_string()]);
                    let mut sources = BTreeSet::new();
                    for parent in a.upstream.get(&key).into_iter().flatten() {
                        match schema.get(&parent.to_lowercase()) {
                            Some(cols) => sources.extend(
                                cols.iter()
                                    .map(|c| ColumnRef::new(parent.clone(), c.clone())),
                            ),
                            None => {
                                sources.insert(ColumnRef::new(parent.clone(), "*"));
                            }
                        }
                    }
                    for name in &names {
                        let r = ColumnRef::new(key.clone(), name.clone());
                        let record = ColumnLineage::new(
                            r.clone(),
                            sources.clone(),
                            LineageStatus::Unknown,
                            Transform::Unknown,
                            Some("lineage_skipped".into()),
                            None,
                        );
                        if let Some(index) = unit.job {
                            a.writer_records
                                .entry(key.clone())
                                .or_default()
                                .entry(index)
                                .or_default()
                                .insert(name.clone(), record.clone());
                        }
                        a.records.insert(r.clone(), record);
                        a.lineage.insert(r, sources.clone());
                    }
                    if unit.primary(&key) {
                        a.outputs.insert(key.clone(), names.clone());
                    } else if unit.job.is_some() {
                        add_outputs(&mut a, &key, &names);
                    }
                    if !unit.prepared.partial && !names.iter().any(|n| n == "*") {
                        schema.insert(key.to_lowercase(), names.clone());
                        origins.remove(&key.to_lowercase());
                    }
                    skipped_columns += names.len();
                    skipped_total += names.len();
                    a.skipped.insert(key.clone());
                    let parents = a.upstream.get(&key).cloned().unwrap_or_default();
                    a.opaque_readers_of.extend(parents);
                    continue;
                }
            };

            let masked: Vec<(String, String)> = writer_model
                .map(|m| m.masked_tokens_pairs())
                .unwrap_or_default();
            let mut filters = extract_model_filters(&traced, &masked);
            let mut incremental_reads: Option<(BTreeSet<ColumnRef>, BTreeSet<ColumnRef>)> = None;
            if unit.primary(&key) && unit_index == 0 {
                if let Some(incremental) = incremental_prepared.get(&key) {
                    let inc_res = model_pre_traced
                        .as_mut()
                        .and_then(|pt| pt.incremental.take())
                        .or_else(|| trace(&incremental.query, &catalog, deadline).ok());
                    if let Some(inc) = inc_res {
                        if let (Some(found), Some(inc_filters)) =
                            (filters.as_mut(), extract_model_filters(&inc, &masked))
                        {
                            found.merge_incremental(&inc_filters);
                        }
                        let own = key.to_lowercase();
                        let keep = |c: &ColumnRef| c.table.to_lowercase() != own;
                        incremental_reads = Some((
                            inc.consumed.iter().filter(|c| keep(c)).cloned().collect(),
                            inc.conditions.iter().filter(|c| keep(c)).cloned().collect(),
                        ));
                    }
                }
            }

            // The query's own output names, before a column list renames them. A `*` has no name
            // of its own, so the columns the trace expanded it to stand in (`SELECT * FROM final`).
            let query_names: Vec<String> = unit
                .prepared
                .query
                .output_names()
                .unwrap_or_else(|| traced.columns.iter().map(|c| c.name.clone()).collect());

            // naming of INSERT INTO t (a, b) / INSERT INTO t SELECT / CREATE VIEW v (a, b)
            let mut unnamed_insert = false;
            // (selected, target) column counts of an INSERT whose target columns are known
            let mut count_mismatch: Option<(usize, usize)> = None;
            let renamed = match &unit.prepared.naming {
                Naming::Own => None,
                Naming::Columns(names) => apply_naming(&mut traced, names),
                Naming::Positional => {
                    // the target's columns: loaded SQL or declared, then the snapshot
                    let target = schema
                        .get(&key.to_lowercase())
                        .cloned()
                        .map(|columns| (columns, origin_of(&schema, &origins, &key)))
                        .or_else(|| {
                            warehouse_columns(pipeline, &key)
                                .map(|columns| (columns, SchemaOrigin::Snapshot))
                        });
                    let (target_columns, origin) =
                        target.unwrap_or((Vec::new(), SchemaOrigin::Snapshot));
                    let done = apply_naming(&mut traced, &target_columns);
                    unnamed_insert = done.is_none();
                    if done.is_some() {
                        a.schema_expansions
                            .entry(unit.writer.clone())
                            .or_default()
                            .push(expansion(
                                pipeline,
                                &key,
                                ExpansionKind::InsertColumns,
                                target_columns,
                                origin,
                            ));
                    } else if traced.opaque.is_none()
                        && !target_columns.is_empty()
                        && !target_columns.iter().any(|c| c == "*")
                    {
                        count_mismatch = Some((traced.columns.len(), target_columns.len()));
                    }
                    done
                }
            };
            if let (Some(pairs), Some(f)) = (&renamed, filters.as_mut()) {
                let old = std::mem::take(&mut f.values);
                for (from, to) in pairs {
                    if let Some(v) = old.get(from) {
                        f.values.insert(to.clone(), v.clone());
                    }
                }
            }
            if unit_index > 0 {
                let label = unit
                    .job
                    .and_then(|i| pipeline.job_writers.get(&key)?.writers.get(i))
                    .map(|w| w.label())
                    .unwrap_or_else(|| unit.writer.clone());
                filters = filters.map(|f| f.prefixed(&label));
            }

            let mut used = traced.consumed.clone();
            let masked_used = masked_reads(
                pipeline,
                &unit.writer,
                &key,
                &a.outputs,
                &schema,
                &traced,
                &mut a.template_reads,
                &a.upstream,
            );
            used.extend(masked_used.iter().cloned());
            let mut deciding = traced.conditions.clone();
            deciding.extend(masked_used);
            if let Some((consumed, conditions)) = incremental_reads {
                used.extend(consumed);
                deciding.extend(conditions);
            }
            if unit_index == 0 {
                a.consumed.insert(key.clone(), used.clone());
                a.conditions.insert(key.clone(), deciding);
            } else {
                a.consumed
                    .entry(key.clone())
                    .or_default()
                    .extend(used.iter().cloned());
                a.conditions
                    .entry(key.clone())
                    .or_default()
                    .extend(deciding);
            }
            if !traced.star_branch_tables.is_empty() {
                a.star_branch_tables
                    .entry(key.clone())
                    .or_default()
                    .extend(traced.star_branch_tables.iter().cloned());
            }
            let unread = undefined_table_functions(&unit.prepared.query);
            if !unread.is_empty() {
                let named: Vec<String> = unread.iter().map(|f| format!("`{f}`")).collect();
                a.diagnostics.push(PipelineDiagnostic::new(
                    unit.writer.clone(),
                    "table_function_unread",
                    format!(
                        "calls {}, and no definition of it could be read; the tables it reads and its output columns are unknown",
                        named.join(", ")
                    ),
                ));
            }
            if traced.function_calls > 0 && unread.is_empty() {
                a.diagnostics.push(PipelineDiagnostic::new(
                    unit.writer.clone(),
                    "table_function",
                    format!(
                        "calls {} table function(s) whose definition is not in the project; their output columns are unknown, so columns taken from them are not traced (the tables they are given are read)",
                        traced.function_calls
                    ),
                ));
            }
            for table in &traced.expanded_stars {
                let Some(columns) = catalog.columns(table) else {
                    continue;
                };
                let origin = origin_of(&schema, &origins, table);
                let found = expansion(pipeline, table, ExpansionKind::Star, columns, origin);
                let list = a.schema_expansions.entry(unit.writer.clone()).or_default();
                if !list.contains(&found) {
                    list.push(found);
                }
            }
            if !traced.missing_tables.is_empty() {
                a.missing_tables
                    .entry(unit.writer.clone())
                    .or_default()
                    .extend(traced.missing_tables.iter().cloned());
            }
            // a `*` over a table that does not exist is reported as source_table_missing
            let only_missing = traced.function_calls == 0
                && traced.opaque.as_deref().is_none_or(|r| r == MISSING_TABLE)
                && traced
                    .star_tables
                    .iter()
                    .all(|t| traced.missing_tables.contains(t));
            if only_missing && traced.opaque.is_some() {
                let parents = a.upstream.get(&key).cloned().unwrap_or_default();
                a.opaque_readers_of.extend(parents);
            } else if traced.opaque.is_some() || !traced.star_tables.is_empty() {
                let message = if !traced.star_branch_tables.is_empty() {
                    "a set operation has a SELECT * branch over a table with unknown columns; the output columns that branch may fill are unknown (with the sources the other branches give), the rest are traced"
                } else if traced.opaque.is_none() {
                    "a SELECT * inside this query reads a table with unknown columns; values taken through it are unknown, but this model's output columns are all known, so readers expand a SELECT * over it"
                } else if traced.function_calls > 0 {
                    "SELECT * over a table function whose output columns are unknown; readers of this model treat it as opaque"
                } else {
                    "SELECT * over a table with unknown columns; readers of this model treat it as opaque"
                };
                a.diagnostics.push(PipelineDiagnostic::new(
                    unit.writer.clone(),
                    "unexpanded_star",
                    message,
                ));
                let parents = a.upstream.get(&key).cloned().unwrap_or_default();
                a.opaque_readers_of.extend(parents);
            }
            if unnamed_insert {
                let (code, message) = match count_mismatch {
                    Some((selected, target)) => (
                        INSERT_COUNT_MISMATCH,
                        format!("INSERT without a column list selects {selected} column(s), but the table's known column list has {target}; columns cannot be matched by position, so its output columns are unknown"),
                    ),
                    None => (
                        "insert_target_columns",
                        "INSERT without a column list into a table whose columns are not known; its output columns are unknown".to_string(),
                    ),
                };
                a.diagnostics
                    .push(PipelineDiagnostic::new(key.clone(), code, message));
                let star = ColumnRef::new(key.clone(), "*");
                let record = ColumnLineage::new(
                    star.clone(),
                    used.clone(),
                    LineageStatus::Unknown,
                    Transform::Unknown,
                    Some(code.into()),
                    None,
                );
                if let Some(index) = unit.job {
                    a.writer_records
                        .entry(key.clone())
                        .or_default()
                        .entry(index)
                        .or_default()
                        .insert("*".into(), record.clone());
                }
                a.records.insert(star.clone(), record);
                a.lineage.insert(star, used);
                if unit.primary(&key) {
                    a.outputs.insert(key.clone(), vec!["*".into()]);
                }
                continue;
            }
            // How each column is computed and at what grain (crate::lineage_logic), by the
            // query's own output names, then under the names the statement gives them.
            let logic = {
                let owner = |t: &TableName| catalog.resolve(t).unwrap_or_else(|| t.dotted());
                let columns = |t: &TableName| {
                    catalog
                        .resolve(t)
                        .and_then(|key| catalog.columns(&key))
                        .or_else(|| catalog.columns(&t.dotted()))
                };
                let mut found = crate::lineage_logic::model_logic(
                    &unit.prepared.query,
                    &query_names,
                    &owner,
                    &columns,
                    &masked,
                );
                if let Some(pairs) = &renamed {
                    let mut moved = BTreeMap::new();
                    for (from, to) in pairs {
                        if let Some(l) = found.get(from) {
                            moved.insert(to.clone(), l.clone());
                        }
                    }
                    found = moved;
                }
                found
            };
            if unit.primary(&key) && !traced.unresolved.is_empty() {
                a.unresolved.insert(key.clone(), traced.unresolved.clone());
            }
            let names = traced.names();
            if unit.primary(&key) {
                a.outputs.insert(key.clone(), names.clone());
                a.filters.insert(key.clone(), filters.clone());
            } else if unit.job.is_some() {
                add_outputs(&mut a, &key, &names);
            }
            if !unit.prepared.partial {
                remember_outputs(&mut schema, &key, &names);
                if !names.iter().any(|n| n == "*") {
                    origins.remove(&key.to_lowercase());
                }
            }
            let empty_hidden: BTreeSet<String> = BTreeSet::new();
            let hidden = unit
                .hidden
                .as_ref()
                .or_else(|| script_opaque.get(&unit.writer))
                .unwrap_or(&empty_hidden);
            for column in traced.columns {
                let r = ColumnRef::new(key.clone(), column.name.clone());
                let mut status = if column.unknown.is_some() {
                    LineageStatus::Unknown
                } else if column.sources.is_empty() {
                    LineageStatus::Constant
                } else {
                    LineageStatus::Traced
                };
                let mut reason = column.unknown;
                let mut sources = column.sources;
                if !hidden.is_empty()
                    && sources
                        .iter()
                        .any(|s| hidden.contains(&last_part(&s.table)))
                {
                    sources.retain(|s| !hidden.contains(&last_part(&s.table)));
                    status = LineageStatus::Unknown;
                    reason = Some("temporary_table".into());
                }
                let transform = match status {
                    LineageStatus::Unknown => Transform::Unknown,
                    LineageStatus::Constant => Transform::Literal,
                    LineageStatus::Traced => {
                        if column.transform == Transform::Literal {
                            Transform::Computed
                        } else {
                            column.transform
                        }
                    }
                };
                let mut record = ColumnLineage::new(
                    r.clone(),
                    sources.clone(),
                    status,
                    transform,
                    reason,
                    filters
                        .as_ref()
                        .map(|f| f.for_column(&column.name, &sources)),
                );
                if let Some(found) = logic.get(&column.name) {
                    record.expression = found.expression.clone();
                    record.aggregation_keys = found.aggregation_keys.clone();
                    record.partition_keys = found.partition_keys.clone();
                    record.steps = found.steps.clone();
                }
                if let Some(index) = unit.job {
                    a.writer_records
                        .entry(key.clone())
                        .or_default()
                        .entry(index)
                        .or_default()
                        .insert(column.name, record.clone());
                }
                let record = match (unit_index > 0, a.records.get(&r)) {
                    (true, Some(before)) => merge_records(before, record),
                    _ => record,
                };
                if unit_index > 0 {
                    a.lineage.entry(r.clone()).or_default().extend(sources);
                } else {
                    a.lineage.insert(r.clone(), sources);
                }
                a.records.insert(r, record);
            }
            if let Some(opaque) = &traced.opaque {
                let star = ColumnRef::new(key.clone(), "*");
                // a temporary table whose query could not be followed hides the columns
                let reason = if opaque == MISSING_TABLE {
                    MISSING_TABLE
                } else if !hidden.is_empty() {
                    "temporary_table"
                } else {
                    "unexpanded_star"
                };
                a.records.insert(
                    star.clone(),
                    ColumnLineage::new(
                        star,
                        BTreeSet::new(),
                        LineageStatus::Unknown,
                        Transform::Unknown,
                        Some(reason.into()),
                        None,
                    ),
                );
            }
            if !hidden.is_empty() {
                let parents = a.upstream.get(&key).cloned().unwrap_or_default();
                a.opaque_readers_of.extend(parents);
            }
        }
        if skipped_total > 0 {
            a.diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "lineage_skipped",
                format!(
                    "{skipped_columns} columns are traced at table level (they depend on everything this model reads) because column tracing took longer than the time limit (KUMOSQL_LINEAGE_MODEL_SECONDS / KUMOSQL_LINEAGE_SECONDS); its reads and readers are still in the graph"
                ),
            ));
        }
        if let Some(columns) = &shape {
            apply_declared(&mut a, &mut schema, &key, columns);
            origins.insert(key.to_lowercase(), SchemaOrigin::Script);
        }
        if let Some(records) = manual_records {
            if let Some(columns) = listed
                .get(&key)
                .filter(|_| shape.is_none() && pipeline.partial_lineage.contains(&key))
            {
                end_at_listed_columns(&mut a, &mut schema, &key, columns);
            }
            apply_manual_lineage(&mut a, &mut schema, pipeline, &key, records);
            origins.insert(key.to_lowercase(), SchemaOrigin::Declared);
        } else if let Some(columns) = listed.get(&key) {
            if shape.is_none() && !pipeline.job_writers.contains_key(&key) {
                end_at_listed_columns(&mut a, &mut schema, &key, columns);
            }
        }
    }

    apply_row_scope(&mut a, pipeline, &schema);

    for (column, parents) in &a.lineage {
        for parent in parents {
            a.reverse
                .entry(parent.clone())
                .or_default()
                .insert(column.clone());
        }
    }

    let mut templated_models: BTreeSet<String> = BTreeSet::new();
    for (key, tables) in &a.missing_tables {
        let shown: Vec<&str> = tables.iter().map(String::as_str).collect();
        a.diagnostics.push(PipelineDiagnostic::new(
            key.clone(),
            MISSING_TABLE,
            format!(
                "reads {} table(s) the warehouse schema snapshot does not list, in datasets it covers: {}; columns read from them are unknown",
                shown.len(),
                shown.join(", ")
            ),
        ));
    }
    for (key, tables) in &unresolved_tables {
        let missing = a.missing_tables.get(key);
        let unknown: Vec<&String> = tables
            .iter()
            .filter(|t| !schema.contains_key(&t.to_lowercase()))
            .filter(|t| pipeline.schema_table(t).is_none())
            .filter(|t| !missing.is_some_and(|m| m.contains(*t)))
            .collect();
        let is_template = |t: &str| t.contains("__sqlx_token_") || t.contains("${");
        let plain: Vec<&str> = unknown
            .iter()
            .filter(|t| !is_template(t))
            .map(|t| t.as_str())
            .collect();
        if !plain.is_empty() {
            a.diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "external_tables",
                format!("reads tables outside the pipeline: {}", plain.join(", ")),
            ));
        }
        if plain.len() != unknown.len() {
            templated_models.insert(key.clone());
            a.diagnostics.push(PipelineDiagnostic::new(
                key.clone(),
                "unresolved_template",
                "reads a table named by a template expression that was not resolved; its dependency is unknown",
            ));
        }
    }
    a.external_reads = unresolved_tables;
    for (key, tables) in &ambiguous_tables {
        a.diagnostics.push(PipelineDiagnostic::new(
            key.clone(),
            "ambiguous_reference",
            format!(
                "reads names that match more than one table, so no edge was drawn: {}",
                tables.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    for (key, tables) in &a.template_reads {
        a.opaque_readers_of.extend(tables.iter().cloned());
        a.diagnostics.push(PipelineDiagnostic::new(
            key.clone(),
            "template_columns",
            format!(
                "a template expression may read columns of {} table(s) whose columns are not known; those reads are unknown",
                tables.len()
            ),
        ));
    }
    blind_models.sort();
    for key in &blind_models {
        a.diagnostics.push(PipelineDiagnostic::new(
            key.clone(),
            "unknown_reads",
            "could not be analysed and declares no dependencies; its reads are unknown and dead-column detection is disabled",
        ));
    }
    a.blind = !blind_models.is_empty() || !templated_models.is_empty();
    a.body_columns = crate::udf_model::body_columns(&a.records, &table_reading_functions);
    a
}

/// Columns masked Dataform expressions name: a word of the expression counts as a read of every
/// table in reach that has a column of that name (the parents, and the model's own table through
/// `self()`). SQL text in the expression over a table with unknown columns is a template read.
#[allow(clippy::too_many_arguments)]
fn masked_reads(
    pipeline: &Pipeline,
    writer: &str,
    key: &str,
    outputs: &BTreeMap<String, Vec<String>>,
    schema: &HashMap<String, Vec<String>>,
    traced: &TracedQuery,
    template_reads: &mut BTreeMap<String, BTreeSet<String>>,
    upstream: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<ColumnRef> {
    let Some(model) = pipeline.models.get(writer) else {
        return BTreeSet::new();
    };
    let texts = &model.masked_expressions;
    if texts.is_empty() {
        return BTreeSet::new();
    }
    let words_re = word_re();
    let words: BTreeSet<String> = texts
        .iter()
        .flat_map(|t| {
            words_re
                .find_iter(t)
                .map(|m| m.as_str().to_lowercase())
                .collect::<Vec<_>>()
        })
        .collect();
    let sql_words = masked_sql_words(texts);
    let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for parent in upstream.get(writer).into_iter().flatten() {
        let cols = outputs
            .get(parent)
            .cloned()
            .or_else(|| schema.get(&parent.to_lowercase()).cloned())
            .unwrap_or_default();
        tables.insert(parent.clone(), cols);
    }
    let target = &model.target;
    if texts
        .iter()
        .any(|t| t.contains(&target.sql()) || t.contains("self()"))
    {
        let own = if writer == key {
            traced.names()
        } else {
            outputs.get(writer).cloned().unwrap_or_default()
        };
        tables.insert(writer.to_string(), own);
    }
    let mut found = BTreeSet::new();
    for (table, columns) in tables {
        if columns.is_empty() || columns.iter().any(|c| c == "*") {
            if !sql_words.is_empty() {
                template_reads
                    .entry(key.to_string())
                    .or_default()
                    .insert(table);
            }
            continue;
        }
        for column in columns {
            if words.contains(&column.to_lowercase()) {
                found.insert(ColumnRef::new(table.clone(), column));
            }
        }
    }
    found
}
