//! `to-sqlx` for a project: a generated model that follows the project it joins.
//!
//! [`kumosql_pipeline::to_sqlx::convert_with`] converts SQL to Dataform models; a [`SqlxProject`]
//! tells it what the project looks like:
//!
//! * **References.** A table the project declares (a declaration, or a model that builds a table)
//!   becomes `${ref(...)}` in the style the project writes (`ref("name")` or
//!   `ref("schema", "name")`, counted over the project's own models). A table the project does not
//!   declare stays raw and is listed. A table counts as declared only when exactly one model of the
//!   project matches the reference.
//! * **Config.** Tags and a required description come from the convention file. A description may
//!   also come from a documentation page (`descriptions`). `uniqueKey` and `nonNull` come only from
//!   a documented key ([`kumosql_analysis::assertion_audit`]) or from a fact proved about the query:
//!   the grain the profiler derives, the columns the `WHERE` clause rejects `NULL` for. Every field
//!   carries its sources.
//! * **Reuse.** An existing model that returns the query's rows is reported when the prover shows
//!   it: `equivalent` (the query equals a projection of the model) or `containing` (the query
//!   equals itself with a table it reads replaced by the model, so the model holds every row the
//!   query needs). Only a proof the default admission policy accepts counts; anything else, such
//!   as a model that differs by one predicate, is not reported.
//!
//! Everything is local and read-only: no file is written and nothing is contacted.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::assertion_audit::{DocumentedDescription, DocumentedKey};
use kumosql_pipeline::conventions::{lint, Conventions, ModelShape};
use kumosql_pipeline::table_profile::{profile_query, DeclaredGrains, GrainStatus};
use kumosql_pipeline::to_sqlx::{
    convert_with, ConfigField, Conversion, Enrichment, FieldSource, ModelDraft, Project, Reuse,
    Violation,
};
use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_prover::{prove_equivalent, ProveOptions};
use kumosql_sql::ast::*;
use kumosql_sql::scripts::token_reads;

use crate::pipeline_equivalence::{prover_schema, AdmissionPolicy, Authority};
use crate::shared_model_advice::{
    filtered_not_null, js_string, last_ident, ref_style_counts, MAX_REUSE_CANDIDATES,
};
use crate::shared_models::{check, PROVEN};
use crate::sqltools::{
    alias_of, inline_into, replace_tables, select_names, single_query, table_for, ReplaceError,
};

/// The most reuse proposals reported for one model.
pub const MAX_REUSE_PROPOSALS: usize = 3;

/// The most candidate models the prover is asked about for one generated model.
pub const MAX_PROOF_ATTEMPTS: usize = 3 * MAX_REUSE_CANDIDATES;

/// Stands for a `ref()` while a proposed query is printed.
const SENTINEL: &str = "__kumo_ref_";

/// What the project's documentation pages say.
#[derive(Debug, Clone, Copy, Default)]
pub struct Documentation<'a> {
    pub keys: &'a [DocumentedKey],
    pub descriptions: &'a [DocumentedDescription],
}

/// A table other actions can read with `ref()`.
#[derive(Debug, Clone)]
struct Declared {
    key: String,
    database: String,
    schema: String,
    name: String,
}

/// A [`Project`] built from a loaded project, its convention file and its documentation.
pub struct SqlxProject<'a> {
    pipeline: &'a Pipeline,
    conventions: Option<&'a Conventions>,
    docs: Documentation<'a>,
    declared: Vec<Declared>,
    two_part: bool,
    evidence: Vec<String>,
}

/// Convert `input` for the project: see the module documentation.
///
/// # Errors
/// The converter's message when the SQL cannot be converted (it never quotes the SQL).
pub fn convert_for_project(
    input: &str,
    pipeline: &Pipeline,
    conventions: Option<&Conventions>,
    docs: Documentation<'_>,
) -> Result<Conversion, String> {
    let mut project = SqlxProject::new(pipeline, conventions, docs);
    convert_with(input, Some(&mut project))
}

fn is_declared_kind(model: &Model) -> bool {
    !model.disabled
        && match model.kind {
            ModelKind::Table
            | ModelKind::View
            | ModelKind::Incremental
            | ModelKind::MaterializedView
            | ModelKind::Declaration => true,
            ModelKind::Operations => model.has_output,
            _ => false,
        }
}

impl<'a> SqlxProject<'a> {
    pub fn new(
        pipeline: &'a Pipeline,
        conventions: Option<&'a Conventions>,
        docs: Documentation<'a>,
    ) -> Self {
        let mut declared: Vec<Declared> = pipeline
            .models
            .iter()
            .filter(|(_, model)| is_declared_kind(model))
            .map(|(key, model)| Declared {
                key: key.clone(),
                database: model.target.database.clone(),
                schema: model.target.schema.clone(),
                name: if model.target.name.is_empty() {
                    model.name.clone()
                } else {
                    model.target.name.clone()
                },
            })
            .collect();
        // Declarations the loader keeps as sources, not as models.
        declared.extend(
            pipeline
                .sources
                .iter()
                .filter(|(key, _)| !pipeline.models.contains_key(*key))
                .map(|(key, target)| Declared {
                    key: key.clone(),
                    database: target.database.clone(),
                    schema: target.schema.clone(),
                    name: target.name.clone(),
                }),
        );
        let (one, two) = ref_style_counts(pipeline);
        let (two_part, evidence) = if one == 0 && two == 0 {
            (
                true,
                vec!["no ref() in the project: ref(\"schema\", \"name\") is used because it is unambiguous".to_string()],
            )
        } else if one > two {
            (
                false,
                vec![format!(
                    "{one} of {} ref() calls in the project write ref(\"name\")",
                    one + two
                )],
            )
        } else {
            (
                true,
                vec![format!(
                    "{two} of {} ref() calls in the project write ref(\"schema\", \"name\")",
                    one + two
                )],
            )
        };
        SqlxProject {
            pipeline,
            conventions,
            docs,
            declared,
            two_part,
            evidence,
        }
    }

    /// The one declared table `parts` names, when exactly one does and it is not `own`.
    fn locate(&self, parts: &[String], own: &[String]) -> Option<&Declared> {
        let (database, schema, name) = match parts {
            [name] => (None, None, name),
            [schema, name] => (None, Some(schema), name),
            [database, schema, name] => (Some(database), Some(schema), name),
            _ => return None,
        };
        let default_project = &self.pipeline.default_project;
        let default_dataset = &self.pipeline.default_dataset;
        let mut found = self.declared.iter().filter(|d| {
            let schema_ok = match schema {
                Some(schema) => d.schema.eq_ignore_ascii_case(schema),
                None => {
                    !default_dataset.is_empty() && d.schema.eq_ignore_ascii_case(default_dataset)
                }
            };
            let database_ok = match database {
                Some(database) => {
                    d.database.eq_ignore_ascii_case(database)
                        || (d.database.is_empty()
                            && !default_project.is_empty()
                            && default_project.eq_ignore_ascii_case(database))
                }
                None => d.database.is_empty() || d.database.eq_ignore_ascii_case(default_project),
            };
            d.name.eq_ignore_ascii_case(name) && schema_ok && database_ok
        });
        let first = found.next()?;
        if found.next().is_some() || is_own(first, own) {
            return None;
        }
        Some(first)
    }

    fn render(&self, table: &Declared) -> String {
        let unique_name = self
            .declared
            .iter()
            .filter(|d| d.name.eq_ignore_ascii_case(&table.name))
            .count()
            == 1;
        if table.schema.is_empty() || (!self.two_part && unique_name) {
            return format!("${{ref({})}}", js_string(&table.name));
        }
        let project = &self.pipeline.default_project;
        if !table.database.is_empty() && !table.database.eq_ignore_ascii_case(project) {
            return format!(
                "${{ref({}, {}, {})}}",
                js_string(&table.database),
                js_string(&table.schema),
                js_string(&table.name)
            );
        }
        format!(
            "${{ref({}, {})}}",
            js_string(&table.schema),
            js_string(&table.name)
        )
    }

    /// The `${ref(...)}` a model that does not exist yet is read through, in the project's style.
    pub fn reference_for_new(&self, schema: &str, name: &str) -> String {
        let taken = self
            .declared
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(name));
        if schema.is_empty() || (!self.two_part && !taken) {
            return format!("${{ref({})}}", js_string(name));
        }
        format!("${{ref({}, {})}}", js_string(schema), js_string(name))
    }

    /// Whether the project already has a table of this name (in `schema`, when that is not
    /// empty) that a new model would collide with.
    pub fn name_in_use(&self, schema: &str, name: &str) -> bool {
        self.declared.iter().any(|d| {
            d.name.eq_ignore_ascii_case(name)
                && (schema.is_empty()
                    || d.schema.is_empty()
                    || d.schema.eq_ignore_ascii_case(schema))
        })
    }

    /// `sql` (one query) with every table the project declares written as a `ref()` in its
    /// style. `cubes` pairs the name a table of new models goes by in `sql` with the text to
    /// write for it. `real` maps a table name as `sql` writes it (lower case, without backticks)
    /// to the table the project calls it. A table that is neither is kept, so the caller can
    /// list it as undeclared.
    ///
    /// # Errors
    /// The query is not one readable query.
    pub fn written_query(
        &self,
        sql: &str,
        cubes: &[(String, String)],
        real: &BTreeMap<String, String>,
    ) -> Result<String, String> {
        let plain = |s: &str| s.replace('`', "").to_lowercase();
        let mut refs: Vec<String> = Vec::new();
        let resolve = |name: &str| -> Option<String> {
            let written = plain(name);
            if cubes.iter().any(|(t, _)| plain(t) == written) {
                return Some(format!("cube:{written}"));
            }
            match real.get(&written) {
                Some(real) => Some(
                    self.key_of(real)
                        .map(|k| format!("decl:{k}"))
                        .unwrap_or_else(|| format!("raw:{real}")),
                ),
                None => self.key_of(name).map(|k| format!("decl:{k}")),
            }
        };
        let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
            let alias = alias_of(alias, key.split_once(':').map_or(key, |(_, rest)| rest));
            if let Some(cube) = key.strip_prefix("cube:") {
                let text = cubes
                    .iter()
                    .find(|(t, _)| plain(t) == cube)
                    .map(|(_, text)| text.clone())
                    .ok_or_else(|| ReplaceError::Parse(String::new()))?;
                refs.push(text);
            } else if let Some(key) = key.strip_prefix("decl:") {
                let table = self
                    .declared
                    .iter()
                    .find(|d| d.key == key)
                    .ok_or_else(|| ReplaceError::Parse(String::new()))?;
                refs.push(self.render(table));
            } else {
                return Ok(Some(table_for(key.trim_start_matches("raw:"), &alias)));
            }
            let stand_in = format!("{SENTINEL}{}__", refs.len() - 1);
            Ok(Some(table_for(&stand_in, &alias)))
        };
        let mut text = replace_tables(sql, &resolve, &mut swap).map_err(|e| e.to_string())?;
        for (index, text_ref) in refs.iter().enumerate() {
            text = text.replace(&format!("{SENTINEL}{index}__"), text_ref);
        }
        Ok(text)
    }

    /// The declared tables `sql` reads, and whether it reads anything else.
    fn declared_reads(&self, sql: &str) -> (Vec<&Declared>, bool) {
        let mut found: Vec<&Declared> = Vec::new();
        let mut other = false;
        for table in token_reads(sql).0 {
            let mut parts: Vec<String> = Vec::new();
            parts.extend(table.project);
            parts.extend(table.dataset);
            parts.push(table.name);
            match self.locate(&parts, &[]) {
                Some(d) => {
                    if !found.iter().any(|x| x.key == d.key) {
                        found.push(d);
                    }
                }
                None => other = true,
            }
        }
        (found, other)
    }

    /// The key of the declared table the SQL name `name` (dotted, backticks allowed) stands for.
    fn key_of(&self, name: &str) -> Option<String> {
        let parts: Vec<String> = name
            .split('.')
            .map(|p| p.trim_matches('`').to_string())
            .collect();
        self.locate(&parts, &[]).map(|d| d.key.clone())
    }

    /// `sql` with every declared table it reads named by its key.
    fn normalized(&self, sql: &str) -> String {
        let resolve = |name: &str| self.key_of(name);
        let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
            Ok::<_, ReplaceError>(Some(table_for(key, &alias_of(alias, key))))
        };
        replace_tables(sql, &resolve, &mut swap).unwrap_or_else(|_| sql.to_string())
    }

    /// The query (with declared tables named by key) written for the project: each declared table
    /// a `ref()`, and the table `reused` read through `reused_ref`.
    fn proposed(&self, query: &str, reused: &str, reused_ref: &str) -> Option<String> {
        let mut refs: Vec<String> = Vec::new();
        let resolve = |name: &str| {
            self.declared
                .iter()
                .find(|d| d.key == name)
                .map(|d| d.key.clone())
        };
        let mut swap = |_: &ObjectName, alias: Option<&Ident>, key: &str| {
            let table = self.declared.iter().find(|d| d.key == key);
            let text = if key == reused {
                reused_ref.to_string()
            } else {
                self.render(table.ok_or_else(|| ReplaceError::Parse(String::new()))?)
            };
            refs.push(text);
            let stand_in = format!("{SENTINEL}{}__", refs.len() - 1);
            Ok(Some(table_for(&stand_in, &alias_of(alias, key))))
        };
        let mut text = replace_tables(query, &resolve, &mut swap).ok()?;
        for (index, text_ref) in refs.iter().enumerate() {
            text = text.replace(&format!("{SENTINEL}{index}__"), text_ref);
        }
        Some(text)
    }

    /// The documented keys of the table `parts` names.
    fn documented_keys_of(&self, parts: &[String]) -> Vec<&DocumentedKey> {
        self.docs
            .keys
            .iter()
            .filter(|key| same_table(&key.table, parts))
            .collect()
    }

    /// Fills `out` with the config lines and their sources. Returns the tags written and whether
    /// the model has a description.
    fn fill_config(
        &self,
        draft: &ModelDraft<'_>,
        columns: Option<&BTreeSet<String>>,
        out: &mut Enrichment,
    ) -> (Vec<String>, bool) {
        let name = draft.target.last().map_or("", String::as_str);
        let has = |prefix: &str| draft.config.iter().any(|line| line.starts_with(prefix));

        // tags
        let mut tags: Vec<String> = Vec::new();
        if !has("tags:") {
            if let Some(conventions) = self.conventions {
                tags = conventions.required_tags.clone();
                tags.sort();
                tags.dedup();
            }
        }
        if !tags.is_empty() {
            out.config.push(format!("tags: {}", string_list(&tags)));
            out.fields.push(ConfigField {
                field: "tags".into(),
                values: tags.clone(),
                sources: vec![FieldSource {
                    kind: "convention".into(),
                    detail: "required_tags of the convention file".into(),
                }],
            });
        }

        // description
        let mut described = has("description:");
        if described {
            out.fields.push(ConfigField {
                field: "description".into(),
                values: Vec::new(),
                sources: vec![FieldSource {
                    kind: "input_sql".into(),
                    detail: "the description in the SQL's OPTIONS, kept as written".into(),
                }],
            });
        } else if let Some(doc) = self
            .docs
            .descriptions
            .iter()
            .find(|d| same_table(&d.table, draft.target))
        {
            out.config
                .push(format!("description: {}", js_string(&doc.text)));
            out.fields.push(ConfigField {
                field: "description".into(),
                values: vec![doc.text.clone()],
                sources: vec![FieldSource {
                    kind: "docs_page".into(),
                    detail: format!("{} describes {}", doc.doc, doc.table),
                }],
            });
            described = true;
        } else if self.conventions.is_some_and(|c| c.require_description) {
            let (reads, other) = self.declared_reads(draft.sql);
            let mut names: Vec<String> = reads.iter().map(|d| d.key.clone()).collect();
            names.sort();
            let text = if names.is_empty() || other {
                format!("Converted from SQL; builds {name}.")
            } else {
                format!("Converted from SQL; reads {}.", names.join(", "))
            };
            out.config
                .push(format!("description: {}", js_string(&text)));
            out.fields.push(ConfigField {
                field: "description".into(),
                values: vec![text],
                sources: vec![FieldSource {
                    kind: "convention".into(),
                    detail: "require_description of the convention file; the text lists what the query reads".into(),
                }],
            });
            described = true;
        }

        // key assertions: a documented key or a proved fact, each with every source that gives it
        let mut keys: BTreeMap<Vec<String>, Vec<FieldSource>> = BTreeMap::new();
        let mut non_null: BTreeMap<String, Vec<FieldSource>> = BTreeMap::new();
        if let (Some(columns), false) = (columns, has("assertions:")) {
            let mut documented = |key: Vec<String>, source: FieldSource, doc: &DocumentedKey| {
                for column in &key {
                    non_null
                        .entry(column.clone())
                        .or_default()
                        .push(FieldSource {
                            kind: "docs_page".into(),
                            detail: format!("{}: a documented key column", doc.doc),
                        });
                }
                keys.entry(key).or_default().push(source);
            };
            for key in self.documented_keys_of(draft.target) {
                if key.columns.iter().all(|c| columns.contains(c)) {
                    let source = FieldSource {
                        kind: "docs_page".into(),
                        detail: format!("{} documents a key of {}", key.doc, key.table),
                    };
                    documented(key.columns.clone(), source, key);
                }
            }
            if let Some(pass) = passthrough(draft.sql) {
                for key in self.documented_keys_of(&pass.table) {
                    let mapped: Option<Vec<String>> =
                        key.columns.iter().map(|c| pass.output_of(c)).collect();
                    if let Some(mapped) = mapped.filter(|m| m.iter().all(|c| columns.contains(c))) {
                        let source = FieldSource {
                            kind: "docs_page".into(),
                            detail: format!(
                                "{} documents a key of {}; the query keeps it by selecting columns and filtering rows only",
                                key.doc, key.table
                            ),
                        };
                        documented(mapped, source, key);
                    }
                }
            }
            let profile = profile_query(self.pipeline, draft.sql, &DeclaredGrains::new());
            if profile.grain.status == GrainStatus::Derived
                && !profile.grain.keys.is_empty()
                && profile
                    .grain
                    .keys
                    .iter()
                    .all(|k| columns.contains(&k.to_lowercase()))
            {
                let key: Vec<String> = profile
                    .grain
                    .keys
                    .iter()
                    .map(|k| k.to_lowercase())
                    .collect();
                keys.entry(key).or_default().push(FieldSource {
                    kind: "proved_fact".into(),
                    detail: "the grain of the query is derived from its SQL".into(),
                });
            }
            for column in filtered_not_null(draft.sql) {
                if columns.contains(&column) {
                    non_null.entry(column).or_default().push(FieldSource {
                        kind: "proved_fact".into(),
                        detail: "the WHERE clause rejects NULL".into(),
                    });
                }
            }
        }
        let mut assertions = Vec::new();
        match keys.len() {
            0 => {}
            1 => {
                let key = keys.keys().next().expect("one key");
                assertions.push(format!("    uniqueKey: {}", string_list(key)));
            }
            _ => {
                let all: Vec<String> = keys.keys().map(|k| string_list(k)).collect();
                assertions.push(format!("    uniqueKeys: [{}]", all.join(", ")));
            }
        }
        if !non_null.is_empty() {
            let columns: Vec<String> = non_null.keys().cloned().collect();
            assertions.push(format!("    nonNull: {}", string_list(&columns)));
        }
        if !assertions.is_empty() {
            out.config
                .push(format!("assertions: {{\n{}\n  }}", assertions.join(",\n")));
        }
        for (key, sources) in keys {
            out.fields.push(ConfigField {
                field: "uniqueKey".into(),
                values: key,
                sources: dedup(sources),
            });
        }
        for (column, sources) in non_null {
            out.fields.push(ConfigField {
                field: "nonNull".into(),
                values: vec![column],
                sources: dedup(sources),
            });
        }
        (tags, described)
    }

    /// Existing models the prover shows to hold the query's rows.
    fn reuse(&self, draft: &ModelDraft<'_>) -> Vec<Reuse> {
        if single_query(draft.sql).is_none() {
            return Vec::new();
        }
        let schema = prover_schema(self.pipeline);
        let options = ProveOptions::default().with_schema(schema);
        let prove = |a: &str, b: &str| prove_equivalent(a, b, &options);
        let authority = Authority::from(AdmissionPolicy::default());
        let resolve = |name: &str| self.key_of(name);
        let reads_of = |sql: &str| -> BTreeSet<String> {
            token_reads(sql)
                .0
                .iter()
                .filter_map(|t| resolve(&t.dotted()))
                .collect()
        };
        // The query with every declared table spelled by its key, as the models' SQL is.
        let query = self.normalized(draft.sql);
        let wanted_reads = reads_of(&query);
        let wanted_columns = select_names(draft.sql);
        let wanted_set: Option<BTreeSet<String>> = wanted_columns
            .as_ref()
            .map(|c| c.iter().map(|n| n.to_lowercase()).collect());

        struct Candidate<'m> {
            key: &'m String,
            model: &'m Model,
            shared: Vec<String>,
            covers: bool,
        }
        let mut candidates: Vec<Candidate<'_>> = Vec::new();
        for (key, model) in &self.pipeline.models {
            let reusable = matches!(
                model.kind,
                ModelKind::Table | ModelKind::View | ModelKind::MaterializedView | ModelKind::Sql
            );
            if !reusable
                || model.disabled
                || !model.masked_expressions.is_empty()
                || !model.pre_operations.is_empty()
                || !model.post_operations.is_empty()
                || model.path.is_none()
                || is_own_model(model, draft.target)
            {
                continue;
            }
            let covers = match (&wanted_set, select_names(&model.sql)) {
                (Some(wanted), Some(have)) => {
                    let have: BTreeSet<String> =
                        have.into_iter().map(|c| c.to_lowercase()).collect();
                    wanted.is_subset(&have)
                }
                _ => false,
            };
            let shared: Vec<String> = reads_of(&model.sql)
                .intersection(&wanted_reads)
                .filter(|k| *k != key)
                .cloned()
                .collect();
            if covers || !shared.is_empty() {
                candidates.push(Candidate {
                    key,
                    model,
                    shared,
                    covers,
                });
            }
        }
        candidates.sort_by(|a, b| {
            (!a.covers, std::cmp::Reverse(a.shared.len()), a.key).cmp(&(
                !b.covers,
                std::cmp::Reverse(b.shared.len()),
                b.key,
            ))
        });
        candidates.truncate(MAX_PROOF_ATTEMPTS);

        let ref_for = |key: &str, model: &Model| -> String {
            match self.declared.iter().find(|d| d.key == key) {
                Some(d) => self.render(d),
                None => format!("${{ref({})}}", js_string(&model.target.name)),
            }
        };
        let mut equivalent = Vec::new();
        let mut containing = Vec::new();
        for candidate in candidates {
            let model = candidate.model;
            let reference = ref_for(candidate.key, model);
            if candidate.covers {
                let columns = wanted_columns.as_deref().unwrap_or_default();
                let list = columns
                    .iter()
                    .map(|c| kumosql_sql::printer::ident_to_sql(&Ident::new(c.clone())))
                    .collect::<Vec<_>>()
                    .join(", ");
                let right = format!("SELECT {list} FROM ({})", model.sql);
                let verdict = check(
                    &prove,
                    candidate.key,
                    &query,
                    &right,
                    Some(&options),
                    authority,
                );
                if verdict.label == PROVEN {
                    equivalent.push(Reuse {
                        model: candidate.key.clone(),
                        path: model.path.clone().unwrap_or_default(),
                        relation: "equivalent".into(),
                        reference: reference.clone(),
                        proposed_query: format!("SELECT {list} FROM {reference}"),
                        verdict: PROVEN.into(),
                        reason: format!(
                            "the prover shows the query returns the same rows as {} projected on the query's columns",
                            model.name
                        ),
                        assumptions: verdict.assumptions,
                    });
                    continue;
                }
            }
            for table in &candidate.shared {
                let Ok(inlined) = inline_into(&query, table, &model.sql, &resolve) else {
                    continue;
                };
                let Some(proposed) = self.proposed(&query, table, &reference) else {
                    continue;
                };
                let verdict = check(
                    &prove,
                    candidate.key,
                    &query,
                    &inlined,
                    Some(&options),
                    authority,
                );
                if verdict.label == PROVEN {
                    containing.push(Reuse {
                        model: candidate.key.clone(),
                        path: model.path.clone().unwrap_or_default(),
                        relation: "containing".into(),
                        reference: reference.clone(),
                        proposed_query: proposed,
                        verdict: PROVEN.into(),
                        reason: format!(
                            "the prover shows the query returns the same rows when {table} is replaced by {}, so {} holds every row of {table} the query needs",
                            model.name, model.name
                        ),
                        assumptions: verdict.assumptions,
                    });
                    break;
                }
            }
        }
        equivalent.extend(containing);
        equivalent.truncate(MAX_REUSE_PROPOSALS);
        equivalent
    }
}

impl Project for SqlxProject<'_> {
    fn reference(&self, parts: &[String], own: &[String]) -> Option<String> {
        self.locate(parts, own).map(|table| self.render(table))
    }

    fn style(&self) -> (String, Vec<String>) {
        (
            if self.two_part {
                "two_part"
            } else {
                "one_part"
            }
            .into(),
            self.evidence.clone(),
        )
    }

    fn enrich(&mut self, draft: &ModelDraft<'_>) -> Enrichment {
        let mut out = Enrichment::default();
        let columns: Option<BTreeSet<String>> = select_names(draft.sql)
            .map(|names| names.into_iter().map(|n| n.to_lowercase()).collect());
        let (tags, described) = self.fill_config(draft, columns.as_ref(), &mut out);
        out.reuse = self.reuse(draft);
        if let Some(conventions) = self.conventions {
            let name = draft.target.last().map_or("", String::as_str);
            let schema = match draft.target {
                [.., schema, _] => schema.as_str(),
                _ => conventions.schema_for(name).unwrap_or(""),
            };
            let shape = ModelShape {
                name,
                schema,
                tags: &tags,
                description: described.then_some("described"),
            };
            for violation in lint(conventions, &shape) {
                out.warnings.push(format!(
                    "Action {}: convention {}: {}.",
                    draft.index, violation.rule, violation.message
                ));
                out.violations.push(Violation {
                    rule: violation.rule,
                    message: violation.message,
                });
            }
        }
        out
    }
}

fn string_list(values: &[String]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(|v| js_string(v))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn dedup(sources: Vec<FieldSource>) -> Vec<FieldSource> {
    let mut out: Vec<FieldSource> = Vec::new();
    for source in sources {
        if !out.contains(&source) {
            out.push(source);
        }
    }
    out
}

fn is_own(table: &Declared, own: &[String]) -> bool {
    match own {
        [] => false,
        [name] => table.name.eq_ignore_ascii_case(name),
        [.., schema, name] => {
            table.name.eq_ignore_ascii_case(name) && table.schema.eq_ignore_ascii_case(schema)
        }
    }
}

fn is_own_model(model: &Model, own: &[String]) -> bool {
    match own {
        [] => false,
        [name] => model.target.name.eq_ignore_ascii_case(name),
        [.., schema, name] => {
            model.target.name.eq_ignore_ascii_case(name)
                && model.target.schema.eq_ignore_ascii_case(schema)
        }
    }
}

/// Whether the documented table `written` (`schema.name` or `project.schema.name`) is the table
/// `parts` names. The shorter name decides, but a bare name matches only a bare name.
fn same_table(written: &str, parts: &[String]) -> bool {
    let written: Vec<String> = written
        .split('.')
        .map(|p| p.trim_matches('`').to_lowercase())
        .collect();
    let parts: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
    let shared = written.len().min(parts.len());
    if shared == 0 || (shared == 1 && written.len() != parts.len()) {
        return false;
    }
    written[written.len() - shared..] == parts[parts.len() - shared..]
}

/// A query that returns some rows of one table, with some of its columns.
struct Passthrough {
    table: Vec<String>,
    star: bool,
    columns: BTreeMap<String, String>,
}

impl Passthrough {
    fn output_of(&self, column: &str) -> Option<String> {
        self.columns
            .get(column)
            .cloned()
            .or_else(|| self.star.then(|| column.to_string()))
    }
}

/// The table `sql` reads when the query only selects columns of it and filters its rows (no
/// join, grouping, set operation or pipe), so each output row is a row of the table.
fn passthrough(sql: &str) -> Option<Passthrough> {
    let query = single_query(sql)?;
    if query.with.is_some() || !query.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    if select.group_by.is_some() || select.having.is_some() || select.select_as.is_some() {
        return None;
    }
    let [from] = select.from.as_slice() else {
        return None;
    };
    if !from.joins.is_empty() {
        return None;
    }
    let TableFactor::Table {
        name,
        system_time: None,
        ..
    } = &from.relation
    else {
        return None;
    };
    let mut star = false;
    let mut columns = BTreeMap::new();
    for item in &select.projection {
        match item {
            SelectItem::Wildcard(options)
                if options.except.is_empty() && options.replace.is_empty() =>
            {
                star = true
            }
            SelectItem::Expr { expr, alias } => {
                if let Some(column) = last_ident(expr) {
                    let out = alias
                        .as_ref()
                        .map_or(column.clone(), |a| a.value.to_lowercase());
                    columns.entry(column).or_insert(out);
                }
            }
            _ => {}
        }
    }
    Some(Passthrough {
        table: name.parts(),
        star,
        columns,
    })
}
