//! `cube-plan --emit-sqlx`: a cube plan written as a patch to a Dataform project.
//!
//! [`emit_sqlx`] takes a plan ([`kumosql_analysis::cube_plan`]) and the project it was made for
//! and returns the SQLX that carries it out:
//!
//! * **Cubes.** Each pinned or shared cube becomes a `type: "table"` model. Its config follows
//!   the project ([`crate::sqlx_project`]): name and schema from the convention file, tags,
//!   description, `uniqueKey` and `nonNull` with the source of each value, `ref()` in the style
//!   the project writes, and `partitionBy` and `clusterBy` on the grain's date and
//!   high-cardinality columns ([`kumosql_analysis::cube_plan::choose_storage`]). A cube is a
//!   table rebuilt from its query on every run, never incremental, so it equals its query.
//! * **Consumers.** An output of the request that names a model of the project is that model's
//!   consumer. The model is read as a cube ([`kumosql_analysis::cube_existing`]) and moved onto
//!   the cube the plan computes it from only when [`prove_consumer`] proves the rewrite:
//!   a filter on the cube's grain, a roll-up, or a roll-up with dimensions joined after the
//!   aggregation (late joins). Every other model is left exactly as it is and listed with a typed
//!   reason.
//! * **Parity.** Each rewritten consumer gets a read-only query that compares the model's
//!   current query with the rewrite over the current tables (the cube inlined from its build
//!   query). It is never run.
//! * **Build order.** [`order_builds`]: by dependency, and by the tag schedules the project
//!   gives, so a cube is built before its earliest consumer.
//!
//! The result is files and a unified diff; nothing is written and nothing runs.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::cube_existing::{
    existing_cube_from_sql, not_the_query, ExistingCube, NameContext,
};
use kumosql_analysis::cube_plan::{
    choose_storage, order_builds, prove_consumer, BuildNode, ConsumerVerdict, CubePlan,
    CubePlanRequest, CubeSpec, CubeSqlx, CubeStorage, EmittedCube, EmittedProduct, LateJoin,
    PatchFile, PlannedCube, Reason, SourceColumn, SqlxPatch, StorageConfig,
};
use kumosql_analysis::cube_semantic::{
    InvariantSpec, OutputMetaReport, ProductReport, SemanticReport,
};
use kumosql_pipeline::conventions::Conventions;
use kumosql_pipeline::to_sqlx::{ConfigField, FieldSource, ModelDraft, Project};
use kumosql_pipeline::{Model, Pipeline};
use kumosql_sql::ast::{Ident, SelectItem, SetExpr};
use kumosql_sql::scripts::token_reads;

use crate::project_reduction::{with_body, FileChange};
use crate::sqltools::{query_or_error, select_names};
use crate::sqlx_project::{Documentation, SqlxProject};

/// What [`emit_sqlx`] reads.
pub struct EmitInput<'a> {
    /// The request the plan was made from.
    pub request: &'a CubePlanRequest,
    /// The plan.
    pub plan: &'a CubePlan,
    /// The project the models belong to, loaded with its schema snapshot when there is one.
    pub pipeline: &'a Pipeline,
    pub conventions: Option<&'a Conventions>,
    pub docs: Documentation<'a>,
    /// Tag to when it runs (`HH:MM` or a daily cron expression).
    pub schedules: &'a BTreeMap<String, String>,
}

/// The patch for a plan. See the module documentation.
pub fn emit_sqlx(input: &EmitInput<'_>) -> CubeSqlx {
    let mut emitter = Emitter::new(input);
    emitter.run()
}

#[derive(Clone)]
struct Generated {
    index: usize,
    /// The cube as the plan names its table.
    plan_table: String,
    model: String,
    schema: String,
    reference: String,
    skipped: Option<Reason>,
}

struct Emitter<'a, 'i> {
    input: &'i EmitInput<'a>,
    project: SqlxProject<'a>,
    generated: Vec<Generated>,
    /// The table name as a request writes it (lower case) to the one the project calls it.
    real: BTreeMap<String, String>,
    notes: Vec<String>,
}

fn plain(name: &str) -> String {
    name.replace('`', "").to_lowercase()
}

fn model_name(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'c');
    }
    out
}

impl<'a, 'i> Emitter<'a, 'i> {
    fn new(input: &'i EmitInput<'a>) -> Self {
        Emitter {
            project: SqlxProject::new(input.pipeline, input.conventions, input.docs),
            input,
            generated: Vec::new(),
            real: BTreeMap::new(),
            notes: Vec::new(),
        }
    }

    fn run(&mut self) -> CubeSqlx {
        let plan = self.input.plan;
        let request = self.input.request;
        self.name_cubes();
        let names = NameContext::from_request(request).without_ambiguous_names(self.input.pipeline);

        // consumers first: the build order and the cubes' tags depend on who reads them
        let mut verdicts: Vec<ConsumerVerdict> = Vec::new();
        let mut late: Vec<LateJoin> = Vec::new();
        let mut rewrites: Vec<(String, String, String)> = Vec::new(); // path, before, after
        let mut readers: BTreeMap<String, Vec<(String, Vec<String>)>> = BTreeMap::new();
        let consumers = self.find_consumers(&names);
        // the project's names for the request's tables, from every consumer that reads them
        for c in consumers.iter().flat_map(|c| c.read.as_ref()) {
            self.learn_names(c, &names);
        }
        for c in consumers {
            let outcome = self.consumer(&c);
            late.extend(outcome.late);
            if let Some((cube, rewrite)) = outcome.rewrite {
                readers.entry(cube).or_default().push((
                    c.model_name(),
                    c.model.map(|m| m.tags.clone()).unwrap_or_default(),
                ));
                rewrites.push(rewrite);
            }
            verdicts.push(outcome.verdict);
        }

        // build order
        let nodes: Vec<BuildNode> = plan
            .intermediates
            .iter()
            .zip(&self.generated)
            .filter(|(_, g)| g.skipped.is_none())
            .map(|(cube, g)| BuildNode {
                cube: cube.spec.id.clone(),
                model: g.model.clone(),
                reads: self.cube_reads(cube),
                readers: readers.get(&cube.spec.id).cloned().unwrap_or_default(),
            })
            .collect();
        let build_order = order_builds(&nodes, self.input.schedules);

        // cube files
        let mut cubes: Vec<EmittedCube> = Vec::new();
        let mut changes: Vec<FileChange> = Vec::new();
        for (cube, g) in plan.intermediates.iter().zip(self.generated.clone()) {
            let step = build_order.steps.iter().find(|s| s.cube == cube.spec.id);
            let tag = step.and_then(|s| s.tag.clone());
            let (emitted, change) = self.cube_file(cube, &g, tag);
            cubes.push(emitted);
            changes.extend(change);
        }
        // output products: one model per product of a flat output spec
        let mut products: Vec<EmittedProduct> = Vec::new();
        let mut product_names: BTreeSet<(String, String)> = BTreeSet::new();
        if let Some(semantic) = &plan.semantic {
            for p in &semantic.products {
                let (emitted, change) = self.product_file(p, &mut product_names);
                products.push(emitted);
                changes.extend(change);
            }
        }
        for (path, before, after) in rewrites {
            changes.push(FileChange {
                path,
                action: "modify".into(),
                before,
                after,
            });
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        let files = changes
            .iter()
            .map(|c| PatchFile {
                path: c.path.clone(),
                action: if c.action == "add" { "add" } else { "modify" },
                contents: c.after.clone(),
            })
            .collect();
        let diff: String = changes.iter().map(FileChange::diff).collect();
        let mut notes = std::mem::take(&mut self.notes);
        let undeclared = self.undeclared_tables();
        if !undeclared.is_empty() {
            notes.push(format!(
                "tables the project does not declare are written as they are, not as ref(): {}",
                undeclared.join(", ")
            ));
        }
        notes.sort();
        notes.dedup();
        CubeSqlx {
            patch: SqlxPatch { files, diff },
            cubes,
            consumers: verdicts,
            late_joins: late,
            build_order,
            products,
            notes,
        }
    }

    /// The model of one output product, built from the cubes.
    fn product_file(
        &mut self,
        p: &ProductReport,
        used: &mut BTreeSet<(String, String)>,
    ) -> (EmittedProduct, Option<FileChange>) {
        let table = p.table.clone().unwrap_or_else(|| p.product.clone());
        let mut model = model_name(table.rsplit('.').next().unwrap_or(&table));
        if let Some(prefix) = self
            .input
            .conventions
            .and_then(|c| c.name_prefix.as_deref())
        {
            if !model.starts_with(prefix) {
                model = format!("{prefix}{model}");
            }
        }
        let default_schema = self.input.pipeline.default_dataset.clone();
        let schema = table
            .rsplit_once('.')
            .map(|(s, _)| s.rsplit('.').next().unwrap_or(s).to_string())
            .or_else(|| {
                self.input
                    .conventions
                    .and_then(|c| c.schema_for(&model))
                    .map(str::to_string)
            })
            .or_else(|| (!default_schema.is_empty()).then(|| default_schema.clone()))
            .unwrap_or_default();
        let reference = self.project.reference_for_new(&schema, &model);
        let mut report = EmittedProduct {
            product: p.product.clone(),
            model: model.clone(),
            schema: (!schema.is_empty()).then(|| schema.clone()),
            path: None,
            reference,
            kind: "table",
            config: Vec::new(),
            skipped: None,
        };
        let cube_named = self.generated.iter().any(|g| {
            g.model.eq_ignore_ascii_case(&model) && g.schema.eq_ignore_ascii_case(&schema)
        });
        if self.project.name_in_use(&schema, &model) || cube_named {
            report.skipped = Some(Reason::new(
                "product_name_in_use",
                format!("the project or the plan already has a table named {model}"),
            ));
            return (report, None);
        }
        if !used.insert((schema.to_lowercase(), model.to_lowercase())) {
            report.skipped = Some(Reason::new(
                "product_name_in_use",
                format!("two products of the plan are named {model}"),
            ));
            return (report, None);
        }
        let Some(sql) = &p.sql else {
            report.skipped = Some(Reason::new(
                "product_not_assembled",
                "no row family of the product could be planned, so it has no query",
            ));
            return (report, None);
        };
        let query = match self
            .project
            .written_query(sql, &self.cube_refs(), &self.real)
        {
            Ok(q) => q,
            Err(_) => {
                report.skipped = Some(Reason::new(
                    "product_query_not_written",
                    "the product's query could not be written for the project",
                ));
                return (report, None);
            }
        };
        let spec_source = |detail: String| FieldSource {
            kind: "output_spec".into(),
            detail,
        };
        let mut config = vec![
            "type: \"table\"".to_string(),
            format!("name: {}", js(&model)),
        ];
        let mut fields: Vec<ConfigField> = Vec::new();
        if !schema.is_empty() {
            config.push(format!("schema: {}", js(&schema)));
        }
        if let Some(d) = &p.description {
            config.push(format!("description: {}", js(d.trim())));
            fields.push(ConfigField {
                field: "description".into(),
                values: vec![d.trim().to_string()],
                sources: vec![spec_source(format!("description of product {}", p.product))],
            });
        }
        let mut tags: Vec<String> = p.tags.clone();
        let mut tag_sources = Vec::new();
        if !tags.is_empty() {
            tag_sources.push(spec_source(format!("tags of product {}", p.product)));
        }
        if let Some(c) = self.input.conventions {
            if !c.required_tags.is_empty() {
                tags.extend(c.required_tags.iter().cloned());
                tag_sources.push(FieldSource {
                    kind: "convention".into(),
                    detail: "required_tags of the convention file".into(),
                });
            }
        }
        tags.sort();
        tags.dedup();
        if !tags.is_empty() {
            config.push(format!(
                "tags: [{}]",
                tags.iter().map(|t| js(t)).collect::<Vec<_>>().join(", ")
            ));
            fields.push(ConfigField {
                field: "tags".into(),
                values: tags,
                sources: tag_sources,
            });
        }
        let mut conditions: Vec<String> = p.assertions.clone();
        let mut sources: Vec<FieldSource> = p
            .assertions
            .iter()
            .map(|_| FieldSource {
                kind: "layout".into(),
                detail: "where each row family leaves its columns NULL".into(),
            })
            .collect();
        for inv in &p.invariants {
            conditions.push(format_invariant_condition(inv));
            sources.push(spec_source(format!("invariant {}", inv.name)));
        }
        if !conditions.is_empty() {
            let encoded: Vec<String> = conditions.iter().map(|c| js(c)).collect();
            config.push(format!(
                "assertions: {{\n    rowConditions: [\n      {}\n    ]\n  }}",
                encoded.join(",\n      ")
            ));
            fields.push(ConfigField {
                field: "rowConditions".into(),
                values: conditions,
                sources,
            });
        }
        if !p.cluster_by.is_empty() {
            config.push(format!(
                "bigquery: {{ clusterBy: [{}] }}",
                p.cluster_by
                    .iter()
                    .map(|c| js(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            fields.push(ConfigField {
                field: "clusterBy".into(),
                values: p.cluster_by.clone(),
                sources: vec![spec_source(format!("cluster_by of product {}", p.product))],
            });
        }
        report.config = fields;
        // what the product leaves to other models, as comments
        let mut header: Vec<String> = Vec::new();
        for (label, list) in [("not semantic", &p.non_semantic), ("planned", &p.planned)] {
            for e in list {
                let reason = e.reason.replace(['\n', '\r'], " ");
                let why = if reason.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", reason.trim())
                };
                header.push(format!("-- {label}, not built here: {}{why}", e.name));
            }
        }
        let header = if header.is_empty() {
            String::new()
        } else {
            format!("{}\n", header.join("\n"))
        };
        let text = format!(
            "config {{\n  {}\n}}\n\n{header}{}\n",
            config.join(",\n  "),
            query.trim()
        );
        let dir = self.folder_for(&schema);
        let path = format!("{dir}/{model}.sqlx");
        report.path = Some(path.clone());
        (
            report,
            Some(FileChange {
                path,
                action: "add".into(),
                before: String::new(),
                after: text,
            }),
        )
    }

    // ------------------------------------------------------------------ cubes

    /// Name every cube of the plan and find the ones that cannot be written.
    fn name_cubes(&mut self) {
        let conventions = self.input.conventions;
        let default_schema = self.input.pipeline.default_dataset.clone();
        let mut used: BTreeSet<(String, String)> = BTreeSet::new();
        for (index, cube) in self.input.plan.intermediates.iter().enumerate() {
            let plan_table = cube
                .spec
                .table
                .clone()
                .unwrap_or_else(|| cube.spec.id.clone());
            let mut model = model_name(plan_table.rsplit('.').next().unwrap_or(&plan_table));
            if let Some(prefix) = conventions.and_then(|c| c.name_prefix.as_deref()) {
                if !model.starts_with(prefix) {
                    model = format!("{prefix}{model}");
                }
            }
            let schema = conventions
                .and_then(|c| c.schema_for(&model))
                .map(str::to_string)
                .or_else(|| {
                    let from_table = plan_table.rsplit_once('.').map(|(s, _)| s.to_string());
                    from_table
                        .or_else(|| (!default_schema.is_empty()).then(|| default_schema.clone()))
                })
                .unwrap_or_default();
            let skipped = if self.project.name_in_use(&schema, &model) {
                Some(Reason::new(
                    "cube_name_in_use",
                    format!("the project already has a table named {model}"),
                ))
            } else if !used.insert((schema.to_lowercase(), model.to_lowercase())) {
                Some(Reason::new(
                    "cube_name_in_use",
                    format!("two cubes of the plan are named {model}"),
                ))
            } else {
                None
            };
            let reference = self.project.reference_for_new(&schema, &model);
            self.generated.push(Generated {
                index,
                plan_table,
                model,
                schema,
                reference,
                skipped,
            });
        }
    }

    /// The cubes of the plan that `cube`'s query reads.
    fn cube_reads(&self, cube: &PlannedCube) -> Vec<String> {
        let ids: BTreeSet<&str> = self
            .input
            .plan
            .intermediates
            .iter()
            .map(|c| c.spec.id.as_str())
            .collect();
        if ids.contains(cube.source.as_str()) && cube.source != cube.spec.id {
            vec![cube.source.clone()]
        } else {
            Vec::new()
        }
    }

    /// `(plan table, ref text)` of every cube that is written.
    fn cube_refs(&self) -> Vec<(String, String)> {
        self.generated
            .iter()
            .filter(|g| g.skipped.is_none())
            .map(|g| (g.plan_table.clone(), g.reference.clone()))
            .collect()
    }

    fn source_column(&self, table: &str, column: &str) -> SourceColumn {
        let pipeline = self.input.pipeline;
        let real = self
            .real
            .get(&plain(table))
            .cloned()
            .unwrap_or_else(|| table.to_string());
        let wanted = plain(&real);
        let matches: Vec<_> = pipeline
            .source_schema
            .iter()
            .filter(|(key, _)| {
                let key = plain(key);
                key == wanted
                    || key.ends_with(&format!(".{wanted}"))
                    || wanted.ends_with(&format!(".{key}"))
            })
            .collect();
        let [(_, columns)] = matches.as_slice() else {
            return SourceColumn::UnknownTable;
        };
        if let Some((_, ty)) = columns.iter().find(|(c, _)| c.eq_ignore_ascii_case(column)) {
            return SourceColumn::Present((!ty.is_empty()).then(|| ty.clone()));
        }
        if columns.contains_key("*") {
            SourceColumn::UnknownTable
        } else {
            SourceColumn::Missing
        }
    }

    fn storage(&self, cube: &PlannedCube) -> CubeStorage {
        let config = StorageConfig {
            partition_by: self.input.conventions.and_then(|c| c.partition_by.clone()),
            cluster_by: self
                .input
                .conventions
                .map(|c| c.cluster_by.clone())
                .unwrap_or_default(),
        };
        choose_storage(&cube.spec, &config, &self.input.request.tables, &|t, c| {
            self.source_column(t, c)
        })
    }

    /// The cube's model file and its report.
    fn cube_file(
        &mut self,
        cube: &PlannedCube,
        g: &Generated,
        schedule_tag: Option<String>,
    ) -> (EmittedCube, Option<FileChange>) {
        let storage = self.storage(cube);
        let mut report = EmittedCube {
            id: cube.spec.id.clone(),
            model: g.model.clone(),
            schema: (!g.schema.is_empty()).then(|| g.schema.clone()),
            path: None,
            reference: g.reference.clone(),
            kind: "table",
            config: Vec::new(),
            storage,
            skipped: g.skipped.clone(),
        };
        if g.skipped.is_some() {
            return (report, None);
        }
        let target: Vec<String> = if g.schema.is_empty() {
            vec![g.model.clone()]
        } else {
            vec![g.schema.clone(), g.model.clone()]
        };
        let enrichment = self.project.enrich(&ModelDraft {
            index: g.index + 1,
            target: &target,
            kind: "table",
            sql: &cube.sql,
            config: &[],
        });
        let mut config = vec![
            "type: \"table\"".to_string(),
            format!("name: {}", js(&g.model)),
        ];
        if !g.schema.is_empty() {
            config.push(format!("schema: {}", js(&g.schema)));
        }
        let mut fields: Vec<ConfigField> = Vec::new();
        // tags: the convention's, and the schedule tag that makes the cube run with its first reader
        let mut tags: Vec<String> = Vec::new();
        let mut tag_sources: Vec<FieldSource> = Vec::new();
        if let Some(c) = self.input.conventions {
            if !c.required_tags.is_empty() {
                tags.extend(c.required_tags.iter().cloned());
                tag_sources.push(FieldSource {
                    kind: "convention".into(),
                    detail: "required_tags of the convention file".into(),
                });
            }
        }
        if let Some(tag) = schedule_tag {
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                tags.push(tag.clone());
            }
            tag_sources.push(FieldSource {
                kind: "schedule".into(),
                detail: format!(
                    "{tag} is the schedule of the cube's earliest reader, so the cube runs with it"
                ),
            });
        }
        tags.sort();
        tags.dedup();
        if !tags.is_empty() {
            config.push(format!(
                "tags: [{}]",
                tags.iter().map(|t| js(t)).collect::<Vec<_>>().join(", ")
            ));
            fields.push(ConfigField {
                field: "tags".into(),
                values: tags,
                sources: tag_sources,
            });
        }
        config.extend(
            enrichment
                .config
                .into_iter()
                .filter(|line| !line.starts_with("tags:")),
        );
        fields.extend(enrichment.fields.into_iter().filter(|f| f.field != "tags"));
        if let Some(semantic) = &self.input.plan.semantic {
            let excluded = excluded_non_null_columns(cube, semantic);
            filter_non_null_assertions(&mut config, &mut fields, &excluded);
            merge_row_conditions(&mut config, &mut fields, &semantic.invariants);
        }
        let mut bigquery: Vec<String> = Vec::new();
        if let Some(p) = &report.storage.partition_by {
            bigquery.push(format!("partitionBy: {}", js(&p.expression)));
            fields.push(ConfigField {
                field: "partitionBy".into(),
                values: vec![p.expression.clone()],
                sources: vec![FieldSource {
                    kind: p.source.into(),
                    detail: p.detail.clone(),
                }],
            });
        }
        if !report.storage.cluster_by.is_empty() {
            let cols: Vec<String> = report
                .storage
                .cluster_by
                .iter()
                .map(|c| js(&c.column))
                .collect();
            bigquery.push(format!("clusterBy: [{}]", cols.join(", ")));
            fields.push(ConfigField {
                field: "clusterBy".into(),
                values: report
                    .storage
                    .cluster_by
                    .iter()
                    .map(|c| c.column.clone())
                    .collect(),
                sources: report
                    .storage
                    .cluster_by
                    .iter()
                    .map(|c| FieldSource {
                        kind: c.source.into(),
                        detail: format!("{}: {}", c.column, c.detail),
                    })
                    .collect(),
            });
        }
        if !bigquery.is_empty() {
            config.push(format!("bigquery: {{ {} }}", bigquery.join(", ")));
        }
        report.config = fields;
        for warning in enrichment.warnings {
            self.notes.push(warning);
        }
        let mut query = match self
            .project
            .written_query(&cube.sql, &self.cube_refs(), &self.real)
        {
            Ok(q) => q,
            Err(_) => {
                report.skipped = Some(Reason::new(
                    "cube_query_not_written",
                    "the cube's query could not be written for the project",
                ));
                return (report, None);
            }
        };
        if let Some(semantic) = &self.input.plan.semantic {
            query = apply_product_projection(&cube.sql, &query, cube, semantic);
        }
        let text = format!(
            "config {{\n  {}\n}}\n\n{}\n",
            config.join(",\n  "),
            query.trim()
        );
        let dir = self.folder_for(&g.schema);
        let path = format!("{dir}/{}.sqlx", g.model);
        report.path = Some(path.clone());
        (
            report,
            Some(FileChange {
                path,
                action: "add".into(),
                before: String::new(),
                after: text,
            }),
        )
    }

    /// The folder a new model goes in: where the models of its schema live, else where most of
    /// the project's models live.
    fn folder_for(&mut self, schema: &str) -> String {
        let dir_of = |m: &Model| -> Option<String> {
            m.path
                .as_deref()
                .filter(|p| p.ends_with(".sqlx"))
                .and_then(|p| p.rsplit_once('/').map(|(d, _)| d.to_string()))
        };
        let count = |same_schema: bool| -> Option<String> {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for m in self.input.pipeline.models.values() {
                if m.disabled || !m.builds_a_table() {
                    continue;
                }
                if same_schema && !m.target.schema.eq_ignore_ascii_case(schema) {
                    continue;
                }
                if let Some(d) = dir_of(m) {
                    *counts.entry(d).or_default() += 1;
                }
            }
            counts
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
                .map(|(d, _)| d)
        };
        let dir = (!schema.is_empty())
            .then(|| count(true))
            .flatten()
            .or_else(|| count(false))
            .unwrap_or_else(|| "definitions".to_string());
        self.notes.push(format!(
            "new models go in {dir}, where the project keeps its models"
        ));
        dir
    }

    // ------------------------------------------------------------------ consumers

    /// The outputs of the request, each with the project model it names.
    fn find_consumers(&self, names: &NameContext) -> Vec<Consumer<'a>> {
        let pipeline = self.input.pipeline;
        let mut out = Vec::new();
        for planned in self.input.plan.outputs.iter() {
            let spec = self
                .input
                .request
                .outputs
                .iter()
                .find(|o| o.id == planned.id);
            let wanted = spec
                .and_then(|s| s.table.clone())
                .unwrap_or_else(|| planned.id.clone());
            let wanted = plain(&wanted);
            let hits: Vec<(&'a String, &'a Model)> = pipeline
                .models
                .iter()
                .filter(|(_, m)| !m.disabled && m.builds_a_table())
                .filter(|(key, m)| {
                    let key = plain(key);
                    let schema_name =
                        format!("{}.{}", plain(&m.target.schema), plain(&m.target.name));
                    key == wanted
                        || schema_name == wanted
                        || (!wanted.contains('.')
                            && (plain(&m.target.name) == wanted || plain(&m.name) == wanted))
                })
                .collect();
            let mut consumer = Consumer {
                output: planned.id.clone(),
                source: planned.source.clone(),
                model: None,
                read: None,
                refusal: None,
            };
            match hits.as_slice() {
                [] => {
                    consumer.refusal = Some(Reason::new(
                        "no_project_model",
                        "no model of the project has this output's table name",
                    ))
                }
                [(key, model)] => {
                    consumer.model = Some(model);
                    match not_the_query(model) {
                        Some((code, detail)) => consumer.refusal = Some(Reason::new(code, detail)),
                        None => match existing_cube_from_sql(
                            key,
                            &model.target.key(),
                            &model.sql,
                            names,
                        ) {
                            Ok(cube) if !cube.skipped_measures.is_empty() => {
                                let columns: Vec<String> = cube
                                    .skipped_measures
                                    .iter()
                                    .map(|m| m.column.clone())
                                    .collect();
                                consumer.refusal = Some(Reason::new(
                                    "columns_not_read",
                                    format!(
                                        "the planner cannot read these output columns of the model: {}",
                                        columns.join(", ")
                                    ),
                                ));
                            }
                            Ok(mut cube) => {
                                cube.model = Some((*key).clone());
                                consumer.read = Some(cube)
                            }
                            Err((code, detail)) => {
                                consumer.refusal = Some(Reason::new(code, detail))
                            }
                        },
                    }
                }
                _ => {
                    consumer.refusal = Some(Reason::new(
                        "ambiguous_model",
                        "several models of the project have this output's table name",
                    ))
                }
            }
            out.push(consumer);
        }
        out
    }

    /// Record the project's name for each table of the request a consumer reads.
    fn learn_names(&mut self, cube: &ExistingCube, names: &NameContext) {
        let Some(key) = &cube.model else { return };
        let Some(model) = self.input.pipeline.models.get(key) else {
            return;
        };
        let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for table in token_reads(&model.sql).0 {
            let requested = names.resolve(&table);
            seen.entry(plain(&requested))
                .or_default()
                .insert(table.dotted());
        }
        for (requested, reals) in seen {
            let mut reals = reals.into_iter();
            if let (Some(real), None) = (reals.next(), reals.next()) {
                if plain(&real) != requested && !self.real.contains_key(&requested) {
                    self.real.insert(requested, real);
                }
            }
        }
    }

    fn consumer(&self, c: &Consumer<'a>) -> Outcome {
        let mut verdict = ConsumerVerdict {
            output: c.output.clone(),
            model: c.model.map(|m| m.name.clone()),
            path: c.model.and_then(|m| m.path.clone()),
            cube: None,
            verdict: "untouched",
            kind: None,
            late_joins: Vec::new(),
            reason: None,
            parity_sql: None,
        };
        let refuse = |mut v: ConsumerVerdict, reason: Reason| {
            v.reason = Some(reason);
            Outcome {
                verdict: v,
                late: Vec::new(),
                rewrite: None,
            }
        };
        if let Some(reason) = &c.refusal {
            return refuse(verdict, reason.clone());
        }
        let (Some(model), Some(read)) = (c.model, &c.read) else {
            return refuse(verdict, Reason::new("no_project_model", "no model"));
        };
        let plan = self.input.plan;
        let Some((cube, generated)) = plan
            .intermediates
            .iter()
            .zip(&self.generated)
            .find(|(cube, _)| cube.spec.id == c.source)
        else {
            let reason = if c.source == "base" {
                Reason::new(
                    "not_served_by_a_cube",
                    "the plan computes this output from its base tables",
                )
            } else if plan.existing.iter().any(|e| e.id == c.source) {
                Reason::new(
                    "served_by_existing_cube",
                    format!("the plan reads {}, a cube that already exists; its readers are not rewritten", c.source),
                )
            } else {
                Reason::new(
                    "source_is_an_output",
                    format!("the plan computes this output from the output {}", c.source),
                )
            };
            return refuse(verdict, reason);
        };
        verdict.cube = Some(cube.spec.id.clone());
        if plan
            .shortcuts_applied
            .iter()
            .any(|s| s.cube == cube.spec.id || s.cube == c.output)
        {
            return refuse(
                verdict,
                Reason::new(
                    "join_shortcut_assumption",
                    "the plan dropped a dimension join on an assumption from a contract, so the cube is not proved equal to the model's query",
                ),
            );
        }
        if let Some(reason) = &generated.skipped {
            return refuse(
                verdict,
                Reason::new("cube_not_generated", reason.detail.clone()),
            );
        }
        let check = prove_consumer(&read.spec, &cube.spec, &self.input.request.tables);
        let proven = check.outcome.is_ok();
        let late: Vec<LateJoin> = check
            .joins
            .iter()
            .map(|j| LateJoin {
                consumer: c.output.clone(),
                cube: cube.spec.id.clone(),
                dim: j.dim.clone(),
                on: j.on.clone(),
                kind: j.kind,
                keys_in_grain: j.keys_in_grain,
                unique_key: j.unique_key.clone(),
                preserves_rows: j.preserves_rows,
                moved: proven && j.movable(),
                reason: j.reason.clone().or_else(|| check.outcome.clone().err()),
            })
            .collect();
        let proof = match check.outcome {
            Ok(proof) => proof,
            Err(reason) => {
                let mut out = refuse(verdict, reason);
                out.late = late;
                return out;
            }
        };
        let fail = |mut v: ConsumerVerdict, late: Vec<LateJoin>, reason: Reason| {
            v.reason = Some(reason);
            Outcome {
                verdict: v,
                late,
                rewrite: None,
            }
        };
        let Some(path) = model.path.clone() else {
            return fail(
                verdict,
                late,
                Reason::new("file_not_found", "the model has no file in the project"),
            );
        };
        // the rewrite: the roll-up, with the model's own column names in the model's order
        let named = match rename_columns(&proof.sql, model, &read.spec) {
            Ok(sql) => sql,
            Err(reason) => return fail(verdict, late, reason),
        };
        let body = match self
            .project
            .written_query(&named, &self.cube_refs(), &self.real)
        {
            Ok(body) => body,
            Err(_) => {
                return fail(
                    verdict,
                    late,
                    Reason::new(
                        "rewrite_not_written",
                        "the rewritten query could not be written for the project",
                    ),
                )
            }
        };
        let after = with_body(&model.raw_text, &body);
        if after == model.raw_text {
            return fail(
                verdict,
                late,
                Reason::new("rewrite_not_written", "the model's file would not change"),
            );
        }
        verdict.verdict = "proven";
        verdict.kind = Some(proof.kind);
        verdict.late_joins = proof.late_joins.clone();
        verdict.parity_sql = self.parity_sql(model, &named, cube);
        Outcome {
            verdict,
            late,
            rewrite: Some((cube.spec.id.clone(), (path, model.raw_text.clone(), after))),
        }
    }

    // ------------------------------------------------------------------ parity

    /// The cube and the cubes it reads, as CTEs in the order they can be defined.
    fn cube_ctes(&self, cube: &PlannedCube, out: &mut Vec<(String, String)>) {
        let name = cte_name(&cube.spec.id);
        if out.iter().any(|(n, _)| *n == name) {
            return;
        }
        for read in self.cube_reads(cube) {
            if let Some(other) = self
                .input
                .plan
                .intermediates
                .iter()
                .find(|c| c.spec.id == read)
            {
                self.cube_ctes(other, out);
            }
        }
        let refs: Vec<(String, String)> = self
            .input
            .plan
            .intermediates
            .iter()
            .map(|c| {
                (
                    c.spec.table.clone().unwrap_or_else(|| c.spec.id.clone()),
                    cte_name(&c.spec.id),
                )
            })
            .collect();
        let sql = plain_tables(&cube.sql, &refs, &self.real).unwrap_or_else(|| cube.sql.clone());
        out.push((name, sql));
    }

    fn parity_sql(&self, model: &Model, rewritten: &str, cube: &PlannedCube) -> Option<String> {
        let refs: Vec<(String, String)> = self
            .input
            .plan
            .intermediates
            .iter()
            .map(|c| {
                (
                    c.spec.table.clone().unwrap_or_else(|| c.spec.id.clone()),
                    cte_name(&c.spec.id),
                )
            })
            .collect();
        let new_rows = plain_tables(rewritten, &refs, &self.real)?;
        let mut ctes = Vec::new();
        self.cube_ctes(cube, &mut ctes);
        let current = model.sql.trim().trim_end_matches(';').trim();
        query_or_error(current).ok()?;
        let mut parts: Vec<String> = ctes
            .into_iter()
            .map(|(name, sql)| format!("  {name} AS (\n{}\n  )", indent(&sql)))
            .collect();
        parts.push(format!("  current_rows AS (\n{}\n  )", indent(current)));
        parts.push(format!("  rewrite_rows AS (\n{}\n  )", indent(&new_rows)));
        let sql = format!(
            "WITH\n{}\nSELECT 'current_only' AS side, COUNT(*) AS row_count FROM (SELECT * FROM current_rows EXCEPT DISTINCT SELECT * FROM rewrite_rows)\nUNION ALL SELECT 'rewrite_only', COUNT(*) FROM (SELECT * FROM rewrite_rows EXCEPT DISTINCT SELECT * FROM current_rows)\nUNION ALL SELECT 'current_total', COUNT(*) FROM current_rows\nUNION ALL SELECT 'rewrite_total', COUNT(*) FROM rewrite_rows",
            parts.join(",\n")
        );
        query_or_error(&sql).ok()?;
        Some(sql)
    }

    /// The tables the written models read that the project does not declare.
    fn undeclared_tables(&self) -> Vec<String> {
        let mut out: BTreeSet<String> = BTreeSet::new();
        let own: BTreeSet<String> = self
            .generated
            .iter()
            .map(|g| plain(&g.plan_table))
            .collect();
        for cube in &self.input.plan.intermediates {
            for table in token_reads(&cube.sql).0 {
                let name = table.dotted();
                let key = plain(&name);
                if own.contains(&key) {
                    continue;
                }
                let target = self.real.get(&key).cloned().unwrap_or(name.clone());
                let declared = self
                    .project
                    .written_query(&format!("SELECT 1 FROM `{target}`"), &[], &BTreeMap::new())
                    .is_ok_and(|q| q.contains("${ref("));
                if !declared {
                    out.insert(target);
                }
            }
        }
        out.into_iter().collect()
    }
}

struct Consumer<'a> {
    output: String,
    source: String,
    model: Option<&'a Model>,
    read: Option<ExistingCube>,
    refusal: Option<Reason>,
}

impl Consumer<'_> {
    fn model_name(&self) -> String {
        self.model.map(|m| m.name.clone()).unwrap_or_default()
    }
}

struct Outcome {
    verdict: ConsumerVerdict,
    late: Vec<LateJoin>,
    /// The cube it moved to, and the file's path, text before and text after.
    rewrite: Option<(String, (String, String, String))>,
}

fn js(value: &str) -> String {
    crate::shared_model_advice::js_string(value)
}

fn sql_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

fn matching_output_metas<'a>(
    cube: &PlannedCube,
    semantic: &'a SemanticReport,
) -> Vec<&'a OutputMetaReport> {
    if let Some(direct) = semantic
        .output_specs
        .iter()
        .find(|m| m.output == cube.spec.id)
    {
        return vec![direct];
    }
    semantic
        .output_specs
        .iter()
        .filter(|m| cube.serves.contains(&m.output))
        .collect()
}

fn excluded_non_null_columns(cube: &PlannedCube, semantic: &SemanticReport) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    for m in &semantic.measures {
        if !m.nullable {
            continue;
        }
        let applies = m.output == cube.spec.id
            || cube.serves.contains(&m.output)
            || m.components
                .iter()
                .any(|c| c.cube == cube.spec.id || cube.serves.contains(&c.cube));
        if applies {
            excluded.insert(m.name.to_lowercase());
            for c in &m.components {
                if c.cube == cube.spec.id || cube.serves.contains(&c.cube) {
                    excluded.insert(c.name.to_lowercase());
                }
            }
        }
    }
    for meta in matching_output_metas(cube, semantic) {
        for col in &meta.omitted_grain {
            excluded.insert(col.to_lowercase());
        }
        for d in &meta.derived_columns {
            if d.nullable {
                excluded.insert(d.name.to_lowercase());
            }
        }
    }
    excluded
}

fn filter_non_null_assertions(
    config: &mut Vec<String>,
    fields: &mut Vec<ConfigField>,
    excluded: &BTreeSet<String>,
) {
    if excluded.is_empty() {
        return;
    }
    fields.retain(|f| {
        if f.field != "nonNull" {
            return true;
        }
        !f.values
            .iter()
            .any(|v| excluded.contains(&v.to_lowercase()))
    });
    let Some(pos) = config
        .iter()
        .position(|line| line.starts_with("assertions: {"))
    else {
        return;
    };
    let block = &config[pos];
    let Some(open) = block.find('{') else { return };
    let Some(close) = block.rfind('}') else {
        return;
    };
    let inner = &block[open + 1..close];
    let mut kept: Vec<String> = Vec::new();
    for raw in inner.split('\n') {
        let trimmed = raw.trim().trim_end_matches(',');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("nonNull:") {
            let list_text = rest.trim();
            if let Ok(cols) = serde_json::from_str::<Vec<String>>(list_text) {
                let remaining: Vec<String> = cols
                    .into_iter()
                    .filter(|c| !excluded.contains(&c.to_lowercase()))
                    .collect();
                if !remaining.is_empty() {
                    let encoded: Vec<String> = remaining.iter().map(|c| js(c)).collect();
                    kept.push(format!("    nonNull: [{}]", encoded.join(", ")));
                }
                continue;
            }
        }
        kept.push(format!("    {trimmed}"));
    }
    if kept.is_empty() {
        config.remove(pos);
    } else {
        config[pos] = format!("assertions: {{\n{}\n  }}", kept.join(",\n"));
    }
}

fn format_invariant_condition(inv: &InvariantSpec) -> String {
    match &inv.row_kind {
        Some(rk) => format!(
            "NOT (row_kind = {}) OR ({})",
            sql_string_literal(rk),
            inv.condition.trim()
        ),
        None => inv.condition.trim().to_string(),
    }
}

fn merge_row_conditions(
    config: &mut Vec<String>,
    fields: &mut Vec<ConfigField>,
    invariants: &[InvariantSpec],
) {
    if invariants.is_empty() {
        return;
    }
    let raw_conditions: Vec<String> = invariants.iter().map(format_invariant_condition).collect();
    let encoded: Vec<String> = raw_conditions.iter().map(|c| js(c)).collect();
    let row_cond_line = format!("    rowConditions: [{}]", encoded.join(", "));
    if let Some(pos) = config
        .iter()
        .position(|line| line.starts_with("assertions: {"))
    {
        let block = &config[pos];
        if let (Some(open), Some(close)) = (block.find('{'), block.rfind('}')) {
            let inner = &block[open + 1..close];
            let mut lines: Vec<String> = inner
                .split('\n')
                .map(|raw| raw.trim().trim_end_matches(','))
                .filter(|t| !t.is_empty())
                .map(|t| format!("    {t}"))
                .collect();
            lines.push(row_cond_line);
            config[pos] = format!("assertions: {{\n{}\n  }}", lines.join(",\n"));
        }
    } else {
        config.push(format!("assertions: {{\n{row_cond_line}\n  }}"));
    }
    let sources: Vec<FieldSource> = invariants
        .iter()
        .map(|inv| FieldSource {
            kind: "output_spec".into(),
            detail: match &inv.row_kind {
                Some(rk) => format!("invariant {} (row_kind: {rk})", inv.name),
                None => format!("invariant {}", inv.name),
            },
        })
        .collect();
    fields.push(ConfigField {
        field: "rowConditions".into(),
        values: raw_conditions,
        sources,
    });
}

fn apply_product_projection(
    plain_sql: &str,
    written_sql: &str,
    cube: &PlannedCube,
    semantic: &SemanticReport,
) -> String {
    let metas = matching_output_metas(cube, semantic);
    if metas.is_empty() {
        return written_sql.to_string();
    }
    let existing: Vec<String> = select_names(plain_sql)
        .unwrap_or_default()
        .into_iter()
        .map(|c| c.to_lowercase())
        .collect();
    let is_selected = |col: &str| {
        let target = col.to_lowercase();
        existing
            .iter()
            .any(|c| c == &target || c.ends_with(&format!("__{target}")))
    };
    let mut seen = BTreeSet::new();
    let mut extras: Vec<String> = Vec::new();
    let mut push_extra = |name: &str, expr: String| {
        if !is_selected(name) && seen.insert(name.to_lowercase()) {
            extras.push(expr);
        }
    };
    if metas.len() == 1 {
        let meta = metas[0];
        if let Some(rk) = &meta.row_kind {
            push_extra(
                "row_kind",
                format!("{} AS row_kind", sql_string_literal(rk)),
            );
        }
        for col in &meta.omitted_grain {
            push_extra(col, format!("NULL AS {col}"));
        }
        for d in &meta.derived_columns {
            push_extra(&d.name, format!("({}) AS {}", d.expr.trim(), d.name));
        }
    } else if let Some(product) = &semantic.product {
        // For shared cubes serving multiple outputs, default only grain columns omitted by all.
        for col in &product.grain {
            let omitted_by_all = metas
                .iter()
                .all(|m| m.omitted_grain.iter().any(|o| o.eq_ignore_ascii_case(col)));
            if omitted_by_all {
                push_extra(col, format!("NULL AS {col}"));
            }
        }
    }
    if extras.is_empty() {
        return written_sql.to_string();
    }
    format!(
        "SELECT\n  _cube.*,\n{}\nFROM (\n{}\n) AS _cube",
        extras
            .iter()
            .map(|e| format!("  {e}"))
            .collect::<Vec<_>>()
            .join(",\n"),
        indent(written_sql)
    )
}

fn cte_name(id: &str) -> String {
    format!("cube_{}", model_name(id))
}

fn indent(sql: &str) -> String {
    sql.trim()
        .lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `sql` with the tables of `cubes` read as the plain names given and every other table named as
/// the project calls it, without any `ref()`.
fn plain_tables(
    sql: &str,
    cubes: &[(String, String)],
    real: &BTreeMap<String, String>,
) -> Option<String> {
    let resolve = |name: &str| -> Option<String> {
        let written = plain(name);
        if cubes.iter().any(|(t, _)| plain(t) == written) {
            return Some(format!("cube:{written}"));
        }
        real.get(&written).map(|r| format!("raw:{r}"))
    };
    let mut swap =
        |_: &kumosql_sql::ast::ObjectName,
         alias: Option<&Ident>,
         key: &str|
         -> Result<Option<kumosql_sql::ast::TableFactor>, crate::sqltools::ReplaceError> {
            let Some((kind, name)) = key.split_once(':') else {
                return Ok(None);
            };
            let alias = crate::sqltools::alias_of(alias, name);
            let name = if kind == "cube" {
                cubes
                    .iter()
                    .find(|(t, _)| plain(t) == name)
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| name.to_string())
            } else {
                name.to_string()
            };
            Ok(Some(crate::sqltools::table_for(&name, &alias)))
        };
    crate::sqltools::replace_tables(sql, &resolve, &mut swap).ok()
}

/// The roll-up `sql`, its select list in the model's order and named as the model names its
/// columns.
fn rename_columns(sql: &str, model: &Model, spec: &CubeSpec) -> Result<String, Reason> {
    let not_written = |why: &str| Reason::new("rewrite_not_written", why.to_string());
    let mut query = query_or_error(sql).map_err(|_| not_written("the roll-up does not parse"))?;
    let wanted =
        select_names(&model.sql).ok_or_else(|| not_written("the model's columns are not named"))?;
    let SetExpr::Select(select) = &mut query.body else {
        return Err(not_written("the roll-up is not one SELECT"));
    };
    // planner name of each of the model's columns
    let planner_of = |physical: &str| -> Option<String> {
        let renamed = spec
            .columns
            .iter()
            .find(|(_, p)| p.eq_ignore_ascii_case(physical))
            .map(|(planner, _)| planner.clone());
        renamed.or_else(|| Some(physical.to_string()))
    };
    let mut items: Vec<Option<SelectItem>> = std::mem::take(&mut select.projection)
        .into_iter()
        .map(Some)
        .collect();
    let mut ordered = Vec::new();
    for physical in &wanted {
        let planner =
            planner_of(physical).ok_or_else(|| not_written("a column of the model is not read"))?;
        let at = items.iter().position(|item| match item {
            Some(SelectItem::Expr {
                alias: Some(alias), ..
            }) => alias.value.eq_ignore_ascii_case(&planner),
            _ => false,
        });
        let Some(at) = at else {
            return Err(Reason::new(
                "column_not_mapped",
                format!("the model's column {physical} is not a column of the roll-up"),
            ));
        };
        let Some(SelectItem::Expr { expr, .. }) = items[at].take() else {
            return Err(not_written("a column of the model is selected twice"));
        };
        ordered.push(SelectItem::Expr {
            expr,
            alias: Some(Ident::new(physical.clone())),
        });
    }
    if items.iter().any(Option::is_some) {
        return Err(Reason::new(
            "column_not_mapped",
            "the roll-up has columns the model does not",
        ));
    }
    select.projection = ordered;
    Ok(crate::sqltools::print(&query))
}
