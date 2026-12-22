//! `kumosql cube-plan`: [`kumosql_analysis::cube_plan`] behind one versioned JSON request.
//!
//! The request lists output cubes (fact table, joins, group-by columns, filters, measures) and
//! optional pinned and existing cubes, table statistics and cost overrides. Optional `--contracts`
//! supplies a JSON or YAML `kumosql/contracts/v1` manifest (or saved `kumosql/facts/v1` report)
//! whose admitted `column_agreement` facts can eliminate redundant dimension joins under the
//! chosen [`ContractPolicy`] (never under `exploratory`). The answer proposes shared intermediate
//! cubes, says which output is rolled up from which cube with a SQL sketch for each, compares the
//! total cost with computing every output from its base tables, and lists why roll-ups were
//! refused. Nothing is run (`"executed": false`).
//!
//! Errors name the field by position and never repeat a value from the request or manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use kumosql_analysis::cost::CostContext;
use kumosql_analysis::cube_existing::{
    read_existing_cubes, ExistingCube, ExistingSelector, NameContext, UnreadCube,
};
use kumosql_analysis::cube_plan::{
    apply_stats, estimate_plan_cost, key_pairs, norm_ident, plan_cubes_against, strip_backticks,
    CubePlan, CubePlanRequest, CubeSqlx, JoinKey, JoinShortcut, ShortcutKeyMatching,
    SkippedJoinShortcut,
};
use kumosql_analysis::cube_semantic::{
    load_output_spec, parse_output_spec, translate_output_spec_with_schema, OutputSpec,
};
use kumosql_contracts::{ContractSet, ProverFact, Support};
use kumosql_facts::{Fact, FactId, Matching, PolicyKind};

use crate::proofs::load_contracts;
use crate::{display_name, require_dir, require_file, CliError, Command, Envelope, ErrorKind};

pub use kumosql_analysis::cube_plan::CUBE_PLAN_REQUEST;

/// The JSON Schema (draft 2020-12) of a v1 request, as shipped in
/// `schemas/v1/requests/cube-plan.schema.json`.
pub const CUBE_PLAN_REQUEST_SCHEMA: &str =
    include_str!("../schemas/v1/requests/cube-plan.schema.json");

/// The largest request, in UTF-8 bytes.
pub const MAX_CUBE_PLAN_BYTES: usize = 1024 * 1024;

/// Which models of a project are existing cubes (`--project`, `--existing-schema`,
/// `--existing-name`, `--existing-tag`; the `existing_cubes` key of `kumosql.yaml`). The
/// plan then starts from them and reports itself as a delta: reuse, extend and new.
///
/// A model is selected when its schema or name matches a glob (`*` and `?`, case-insensitive)
/// or it carries a tag. The project is read from local files only; nothing is run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExistingCubeOptions {
    /// The Dataform project folder.
    pub project: Option<std::path::PathBuf>,
    /// Schema (dataset) globs.
    pub schemas: Vec<String>,
    /// Model or table name globs.
    pub names: Vec<String>,
    /// Tags.
    pub tags: Vec<String>,
    /// Write the plan as SQLX (`--emit-sqlx`); needs `project`.
    pub emit_sqlx: Option<SqlxEmitOptions>,
    /// A table schema snapshot (`--schema`) for the whole run: it tells nested `STRUCT.field`
    /// column paths of output specs from Malloy join aliases, and gives `--emit-sqlx` the column
    /// types of the source tables. Needs neither `project` nor `emit_sqlx`; when unset,
    /// `emit_sqlx.schema` is used.
    pub schema: Option<std::path::PathBuf>,
    /// Compiled Dataform graph (`dataform compile --json`) of `project`.
    pub compiled: Option<std::path::PathBuf>,
    /// The outputs are the aggregate models of `project` (`--from-models`), so naming existing
    /// cubes is optional.
    pub from_models: bool,
}

/// What `--emit-sqlx` follows: the convention file, the documentation pages, the schema
/// snapshot and the tag schedules. All are read from local files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqlxEmitOptions {
    /// A YAML convention file (tags, naming, schemas, `partition_by`, `cluster_by`).
    pub conventions: Option<std::path::PathBuf>,
    /// Documentation pages or folders with documented keys and descriptions.
    pub documented_keys: Vec<std::path::PathBuf>,
    /// A table schema snapshot: the types of the source columns.
    pub schema: Option<std::path::PathBuf>,
    /// Tag to when it runs (`HH:MM` or a daily cron expression).
    pub schedules: BTreeMap<String, String>,
}

impl ExistingCubeOptions {
    /// Whether no existing cubes are asked for.
    pub fn is_empty(&self) -> bool {
        self.project.is_none()
            && self.schemas.is_empty()
            && self.names.is_empty()
            && self.tags.is_empty()
    }

    /// The schema snapshot of the run: [`Self::schema`], else the one of `emit_sqlx`.
    pub fn schema_path(&self) -> Option<&Path> {
        self.schema.as_deref().or_else(|| {
            self.emit_sqlx
                .as_ref()
                .and_then(|emit| emit.schema.as_deref())
        })
    }

    fn selector(&self) -> ExistingSelector {
        ExistingSelector {
            schemas: self.schemas.clone(),
            names: self.names.clone(),
            tags: self.tags.clone(),
        }
    }

    /// The selected models of the project, read as cubes.
    fn read(
        &self,
        request: &CubePlanRequest,
    ) -> Result<(Vec<ExistingCube>, Vec<UnreadCube>), CliError> {
        let selector = self.selector();
        let Some(project) = &self.project else {
            if selector.is_empty() {
                return Ok((Vec::new(), Vec::new()));
            }
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--existing-schema, --existing-name and --existing-tag need --project, the Dataform project folder",
            ));
        };
        if selector.is_empty() && (self.emit_sqlx.is_some() || self.from_models) {
            // the project is only there to write SQLX for, or to read the outputs from
            return Ok((Vec::new(), Vec::new()));
        }
        if selector.is_empty() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--project needs --existing-schema, --existing-name or --existing-tag to say which models are existing cubes",
            ));
        }
        require_dir(project, "project folder")?;
        let pipeline = crate::load_project_with(project, None, self.compiled.as_deref())?;
        let found = read_existing_cubes(&pipeline, &selector, &NameContext::from_request(request));
        Ok((found.cubes, found.unread))
    }
}

pub use crate::input::ContractPolicy;

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn assumption_note(
    kind: &str,
    id: &FactId,
    labels: &[String],
    support: Support,
    unconditional: bool,
    policy: ContractPolicy,
) -> String {
    let label_suffix = if labels.is_empty() {
        String::new()
    } else {
        format!(" [{}]", labels.join(", "))
    };
    let support_name = match support {
        Support::Enforced => "enforced",
        Support::Verified => "verified",
        Support::Contract => "contract",
        Support::Derived => "derived",
    };
    if unconditional {
        format!(
            "{kind} fact {id}{label_suffix} admitted unconditionally ({support_name}, {} policy)",
            policy.as_str()
        )
    } else {
        format!(
            "{kind} fact {id}{label_suffix} is assumed, not established ({support_name}, {} policy)",
            policy.as_str()
        )
    }
}

struct UniqueEntry {
    table: String,
    columns: BTreeSet<String>,
    null_safe: bool,
    id: FactId,
    assumption: String,
}

struct InclusionEntry {
    child: String,
    parent: String,
    pairs: Vec<(String, String)>,
    null_safe: bool,
    id: FactId,
    assumption: String,
}

struct NotNullEntry {
    id: FactId,
    assumption: String,
}

/// Build `JoinShortcut` candidates (and pre-skipped records) from a `ContractSet` using
/// `ProverBridge::from_contracts`. Only unscoped facts are emitted; `exploratory` never authorizes
/// shortcuts.
fn extract_shortcuts(
    set: &ContractSet,
    policy: ContractPolicy,
) -> (Vec<JoinShortcut>, Vec<SkippedJoinShortcut>) {
    let bridge = crate::unused_contracts::admit(set, policy.to_selection_policy());
    let authorized = bridge.policy().kind != PolicyKind::Exploratory;

    let mut labels_by_fact: BTreeMap<FactId, Vec<String>> = BTreeMap::new();
    for c in set.contracts() {
        if let Some(label) = &c.label {
            labels_by_fact
                .entry(c.fact.id())
                .or_default()
                .push(label.clone());
        }
    }

    let mut uniques: Vec<UniqueEntry> = Vec::new();
    let mut inclusions: Vec<InclusionEntry> = Vec::new();
    let mut not_nulls: BTreeMap<(String, String), NotNullEntry> = BTreeMap::new();

    // Collect admitted unscoped supporting premises from converted facts.
    for c in bridge.converted() {
        match &c.target {
            ProverFact::UniqueKey { table, columns } => {
                uniques.push(UniqueEntry {
                    table: norm_ident(table),
                    columns: columns.iter().map(|col| norm_ident(col)).collect(),
                    null_safe: true,
                    id: c.fact.clone(),
                    assumption: assumption_note(
                        "unique",
                        &c.fact,
                        &c.labels,
                        c.support,
                        c.authorized,
                        policy,
                    ),
                });
            }
            ProverFact::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => {
                let null_safe = matches!(
                    set.graph().fact(&c.fact),
                    Some(Fact::Inclusion(inc)) if inc.matching == Matching::NullSafe
                );
                let mut pairs: Vec<(String, String)> = columns
                    .iter()
                    .map(|col| norm_ident(col))
                    .zip(parent_columns.iter().map(|col| norm_ident(col)))
                    .collect();
                pairs.sort();
                pairs.dedup();
                inclusions.push(InclusionEntry {
                    child: norm_ident(table),
                    parent: norm_ident(parent),
                    pairs,
                    null_safe,
                    id: c.fact.clone(),
                    assumption: assumption_note(
                        "inclusion",
                        &c.fact,
                        &c.labels,
                        c.support,
                        c.authorized,
                        policy,
                    ),
                });
            }
            ProverFact::NotNull { table, column } => {
                not_nulls
                    .entry((norm_ident(table), norm_ident(column)))
                    .or_insert_with(|| NotNullEntry {
                        id: c.fact.clone(),
                        assumption: assumption_note(
                            "not_null",
                            &c.fact,
                            &c.labels,
                            c.support,
                            c.authorized,
                            policy,
                        ),
                    });
            }
            _ => {}
        }
    }

    // Collect admitted unscoped supporting premises from carried facts (e.g., Sql-matching Unique).
    for c in bridge.carried() {
        match &c.fact {
            Fact::Unique(u) if u.scope.filter.is_always() => {
                uniques.push(UniqueEntry {
                    table: norm_ident(u.scope.relation.as_str()),
                    columns: u
                        .columns
                        .iter()
                        .map(|col| norm_ident(col.as_str()))
                        .collect(),
                    null_safe: u.matching == Matching::NullSafe,
                    id: c.id.clone(),
                    assumption: assumption_note(
                        "unique",
                        &c.id,
                        &c.labels,
                        c.support,
                        c.authorized,
                        policy,
                    ),
                });
            }
            Fact::Inclusion(inc)
                if inc.child.filter.is_always() && inc.parent.filter.is_always() =>
            {
                let mut pairs: Vec<(String, String)> = inc
                    .child_columns
                    .iter()
                    .map(|col| norm_ident(col.as_str()))
                    .zip(
                        inc.parent_columns
                            .iter()
                            .map(|col| norm_ident(col.as_str())),
                    )
                    .collect();
                pairs.sort();
                pairs.dedup();
                inclusions.push(InclusionEntry {
                    child: norm_ident(inc.child.relation.as_str()),
                    parent: norm_ident(inc.parent.relation.as_str()),
                    pairs,
                    null_safe: inc.matching == Matching::NullSafe,
                    id: c.id.clone(),
                    assumption: assumption_note(
                        "inclusion",
                        &c.id,
                        &c.labels,
                        c.support,
                        c.authorized,
                        policy,
                    ),
                });
            }
            Fact::NotNull(nn) if nn.scope.filter.is_always() => {
                not_nulls
                    .entry((
                        norm_ident(nn.scope.relation.as_str()),
                        norm_ident(nn.column.as_str()),
                    ))
                    .or_insert_with(|| NotNullEntry {
                        id: c.id.clone(),
                        assumption: assumption_note(
                            "not_null",
                            &c.id,
                            &c.labels,
                            c.support,
                            c.authorized,
                            policy,
                        ),
                    });
            }
            _ => {}
        }
    }

    // Prefer null-safe premises first, then deterministic fact_id order.
    uniques.sort_by(|a, b| (!a.null_safe).cmp(&(!b.null_safe)).then(a.id.cmp(&b.id)));
    inclusions.sort_by(|a, b| (!a.null_safe).cmp(&(!b.null_safe)).then(a.id.cmp(&b.id)));

    let mut shortcuts = Vec::new();
    let mut skipped = Vec::new();

    for ex in bridge.excluded() {
        if let Some(Fact::ColumnAgreement(ca)) = set.graph().fact(&ex.fact) {
            let codes: Vec<&str> = ex.reasons.iter().map(|r| r.code.as_str()).collect();
            let contract_id = labels_by_fact
                .get(&ex.fact)
                .and_then(|v| v.first().cloned());
            skipped.push(SkippedJoinShortcut {
                cube: None,
                dim: strip_backticks(ca.reference.relation.as_str()),
                contract_id,
                fact_id: Some(ex.fact.as_str().to_owned()),
                reason: format!("column_agreement was not admitted ({})", codes.join(", ")),
            });
        }
    }

    for c in bridge.carried() {
        let Fact::ColumnAgreement(ca) = &c.fact else {
            continue;
        };
        let contract_id = c.labels.first().cloned();
        let dim_table = strip_backticks(ca.reference.relation.as_str());
        if !authorized {
            skipped.push(SkippedJoinShortcut {
                cube: None,
                dim: dim_table,
                contract_id,
                fact_id: Some(c.id.as_str().to_owned()),
                reason: "exploratory policy does not authorize join shortcuts".to_owned(),
            });
            continue;
        }
        if !ca.source.filter.is_always() || !ca.reference.filter.is_always() {
            skipped.push(SkippedJoinShortcut {
                cube: None,
                dim: dim_table,
                contract_id,
                fact_id: Some(c.id.as_str().to_owned()),
                reason: "scoped column_agreement contracts are not supported in cube-plan"
                    .to_owned(),
            });
            continue;
        }

        let source_table = strip_backticks(ca.source.relation.as_str());
        let src_norm = norm_ident(&source_table);
        let dim_norm = norm_ident(&dim_table);
        let on: Vec<JoinKey> = ca
            .source_keys
            .iter()
            .zip(&ca.reference_keys)
            .map(|(s, r)| JoinKey {
                fact: strip_backticks(s.as_str()),
                dim: strip_backticks(r.as_str()),
            })
            .collect();
        let column_map: BTreeMap<String, String> = ca
            .reference_columns
            .iter()
            .zip(&ca.source_columns)
            .map(|(r, s)| (norm_ident(r.as_str()), strip_backticks(s.as_str())))
            .collect();
        let dim_key_cols: BTreeSet<String> = on.iter().map(|k| norm_ident(&k.dim)).collect();
        let key_pairs = key_pairs(&on);

        let mut assumptions = vec![assumption_note(
            "column_agreement",
            &c.id,
            &c.labels,
            c.support,
            c.authorized,
            policy,
        )];

        let (unique_fact_id, unique_null_safe) = match uniques
            .iter()
            .find(|u| u.table == dim_norm && u.columns.is_subset(&dim_key_cols))
        {
            Some(u) => {
                assumptions.push(u.assumption.clone());
                (Some(u.id.as_str().to_owned()), Some(u.null_safe))
            }
            None => (None, None),
        };

        let (inclusion_fact_id, inclusion_null_safe) = match inclusions
            .iter()
            .find(|i| i.child == src_norm && i.parent == dim_norm && i.pairs == key_pairs)
        {
            Some(i) => {
                assumptions.push(i.assumption.clone());
                (Some(i.id.as_str().to_owned()), Some(i.null_safe))
            }
            None => (None, None),
        };

        let mut not_null_fact_ids = BTreeMap::new();
        for k in &on {
            let fk_norm = norm_ident(&k.fact);
            if let Some(nn) = not_nulls.get(&(src_norm.clone(), fk_norm.clone())) {
                not_null_fact_ids.insert(fk_norm, nn.id.as_str().to_owned());
                assumptions.push(nn.assumption.clone());
            }
        }

        let key_matching = match ca.key_matching {
            Matching::NullSafe => ShortcutKeyMatching::NullSafe,
            Matching::Sql => ShortcutKeyMatching::Sql,
        };

        shortcuts.push(JoinShortcut {
            contract_id,
            fact_id: c.id.as_str().to_owned(),
            source_table,
            dim_table,
            on,
            column_map,
            key_matching,
            scoped: false,
            unique_fact_id,
            unique_null_safe,
            inclusion_fact_id,
            inclusion_null_safe,
            not_null_fact_ids,
            authorized: true,
            assumptions,
        });
    }

    (shortcuts, skipped)
}

/// Read a request from a stream, at most one byte beyond the limit.
pub fn read_cube_plan_json(reader: impl Read) -> Result<String, CliError> {
    crate::input::read_bounded_utf8(
        reader,
        MAX_CUBE_PLAN_BYTES as u64,
        ErrorKind::BadInput,
        || "expected a UTF-8 cube plan request".to_string(),
        || format!("the cube plan request exceeds the {MAX_CUBE_PLAN_BYTES}-byte limit"),
    )
}

/// Parse a v1 request. A syntax or shape error reports its line and column only.
pub fn parse_cube_plan_request(json: &str) -> Result<CubePlanRequest, CliError> {
    crate::input::check_byte_limit(
        json.len() as u64,
        MAX_CUBE_PLAN_BYTES as u64,
        ErrorKind::BadInput,
        || format!("the cube plan request exceeds the {MAX_CUBE_PLAN_BYTES}-byte limit"),
    )?;
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    serde_json::from_str(json).map_err(|e| {
        bad_input(format!(
            "not a {CUBE_PLAN_REQUEST} request (line {}, column {})",
            e.line(),
            e.column()
        ))
    })
}

/// Plan a parsed request without external contracts.
pub fn plan_cube_request(request: &CubePlanRequest) -> Result<Envelope<CubePlan>, CliError> {
    plan_cube_request_with_contracts(request, None, None)
}

/// Plan a parsed request with optional JSON/YAML contracts (or saved facts report) and admission
/// policy (defaults to [`ContractPolicy::Contractual`]).
pub fn plan_cube_request_with_contracts(
    request: &CubePlanRequest,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
) -> Result<Envelope<CubePlan>, CliError> {
    plan_cube_request_against(request, contracts, policy, &ExistingCubeOptions::default())
}

/// [`plan_cube_request_with_contracts`] starting from the existing cubes of a project: the plan
/// carries a `delta` (reuse, extend, new) when the request or the project names existing cubes.
pub fn plan_cube_request_against(
    request: &CubePlanRequest,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    plan_cube_request_against_with_semantic(request, contracts, policy, existing, None)
}

fn plan_cube_request_against_with_semantic(
    request: &CubePlanRequest,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    existing: &ExistingCubeOptions,
    semantic: Option<&kumosql_analysis::cube_semantic::SemanticReport>,
) -> Result<Envelope<CubePlan>, CliError> {
    let (cubes, unread) = existing.read(request)?;
    let asked = existing.project.is_some() && !existing.selector().is_empty();
    let eff_policy = policy.unwrap_or_default();
    let (shortcuts, pre_skipped) = match contracts {
        Some(path) => {
            let set = load_contracts(path)?;
            extract_shortcuts(&set, eff_policy)
        }
        None => (Vec::new(), Vec::new()),
    };
    let mut plan = if eff_policy == ContractPolicy::Exploratory && !request.shortcuts.is_empty() {
        let mut req = request.clone();
        for sc in &mut req.shortcuts {
            sc.authorized = false;
        }
        plan_cubes_against(&req, &cubes, &unread, &shortcuts, asked)
    } else {
        plan_cubes_against(request, &cubes, &unread, &shortcuts, asked)
    }
    .map_err(|e| bad_input(e.0))?;

    if !pre_skipped.is_empty() {
        plan.shortcuts_skipped.extend(pre_skipped);
    }
    if contracts.is_some() && plan.shortcut_savings.is_none() {
        plan.shortcut_savings = Some(0.0);
    }
    if let Some(sem) = semantic {
        plan.semantic = Some(sem.clone());
        kumosql_analysis::cube_semantic::attach_product_sql(&mut plan);
    }
    if let Some(emit) = &existing.emit_sqlx {
        plan.sqlx = Some(emit_sqlx_for(request, &plan, existing, emit)?);
    }
    Ok(Envelope::new(Command::CubePlan, plan))
}

/// The plan as SQLX for the project of `existing`: see [`kumosql_refactor::cube_sqlx`]. Reads the
/// project, the convention file, the documentation pages and the schema snapshot; writes nothing.
fn emit_sqlx_for(
    request: &CubePlanRequest,
    plan: &CubePlan,
    existing: &ExistingCubeOptions,
    emit: &SqlxEmitOptions,
) -> Result<CubeSqlx, CliError> {
    let Some(project) = &existing.project else {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--emit-sqlx needs --project, the Dataform project folder to write SQLX for",
        ));
    };
    require_dir(project, "project folder")?;
    let schema = crate::load_schema(emit.schema.as_deref().or(existing.schema.as_deref()))?;
    let pipeline =
        crate::load_project_with(project, schema.as_ref(), existing.compiled.as_deref())?;
    let conventions = emit
        .conventions
        .as_deref()
        .map(crate::parity_analysis::load_conventions)
        .transpose()?;
    let (docs, keys, descriptions) =
        crate::assertions::read_documents_with(&emit.documented_keys, true)?;
    let mut sqlx =
        kumosql_refactor::cube_sqlx::emit_sqlx(&kumosql_refactor::cube_sqlx::EmitInput {
            request,
            plan,
            pipeline: &pipeline,
            conventions: conventions.as_ref(),
            docs: kumosql_refactor::sqlx_project::Documentation {
                keys: &keys,
                descriptions: &descriptions,
            },
            schedules: &emit.schedules,
        });
    sqlx.notes.extend(
        docs.problems
            .iter()
            .map(|p| format!("Documentation page {} was not used: {}.", p.doc, p.problem)),
    );
    Ok(sqlx)
}

/// `kumosql cube-plan -`: plan a v1 request given as JSON text.
pub fn cube_plan_json(json: &str) -> Result<Envelope<CubePlan>, CliError> {
    cube_plan_json_with_contracts(json, None, None)
}

/// `kumosql cube-plan - --contracts ... --policy ...`: plan a v1 JSON request with contracts.
pub fn cube_plan_json_with_contracts(
    json: &str,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
) -> Result<Envelope<CubePlan>, CliError> {
    plan_cube_request_with_contracts(&parse_cube_plan_request(json)?, contracts, policy)
}

/// `kumosql cube-plan <request>`: plan a v1 request file.
pub fn cube_plan(request: &Path) -> Result<Envelope<CubePlan>, CliError> {
    cube_plan_with_contracts(request, None, None)
}

/// `kumosql cube-plan <request> --contracts ... --policy ...`: plan a v1 request file with contracts.
pub fn cube_plan_with_contracts(
    request: &Path,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
) -> Result<Envelope<CubePlan>, CliError> {
    require_file(request, "request file")?;
    let file = kumosql_pipeline::fs_paths::open_file(request).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the request file {} cannot be read", display_name(request)),
        )
    })?;
    cube_plan_json_with_contracts(&read_cube_plan_json(file)?, contracts, policy)
}

/// [`plan_cube_request_with_contracts`] with cost inputs: statistics fill the row and distinct
/// counts the request leaves out (`stats_applied` says which), and the plan carries a
/// `cost_estimate`. `None` plans exactly as before.
pub fn plan_cube_request_with_cost(
    request: &CubePlanRequest,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: Option<&CostContext>,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    plan_cube_request_with_cost_and_semantic(request, contracts, policy, cost, existing, None)
}

fn plan_cube_request_with_cost_and_semantic(
    request: &CubePlanRequest,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: Option<&CostContext>,
    existing: &ExistingCubeOptions,
    semantic: Option<&kumosql_analysis::cube_semantic::SemanticReport>,
) -> Result<Envelope<CubePlan>, CliError> {
    let Some(ctx) = cost else {
        return plan_cube_request_against_with_semantic(
            request, contracts, policy, existing, semantic,
        );
    };
    let (filled, applied) = apply_stats(request, ctx);
    let mut envelope =
        plan_cube_request_against_with_semantic(&filled, contracts, policy, existing, semantic)?;
    envelope.report.stats_applied = applied;
    envelope.report.cost_estimate = Some(estimate_plan_cost(&filled, &envelope.report, ctx));
    Ok(envelope)
}

/// `kumosql cube-plan - --stats ...`: plan a v1 JSON request with cost inputs.
pub fn cube_plan_json_with_options(
    json: &str,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    let context = cost.context()?;
    plan_cube_request_with_cost(
        &parse_cube_plan_request(json)?,
        contracts,
        policy,
        context.as_ref(),
        existing,
    )
}

/// `kumosql cube-plan <request> --stats ...`: plan a v1 request file with cost inputs.
pub fn cube_plan_with_options(
    request: &Path,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    require_file(request, "request file")?;
    let file = std::fs::File::open(request).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the request file {} cannot be read", display_name(request)),
        )
    })?;
    cube_plan_json_with_options(
        &read_cube_plan_json(file)?,
        contracts,
        policy,
        cost,
        existing,
    )
}

/// `kumosql cube-plan --project DIR --from-models`: plan shared cubes for the aggregate models of a
/// project. Every model that builds a table from one aggregate query is an output, except those
/// that `existing` selects as existing cubes. The plan holds the request it made (`derived`), to
/// save, edit and plan again. Reads the project; nothing is run or written.
pub fn cube_plan_models_with_options(
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    let Some(project) = &existing.project else {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "--from-models needs --project, the Dataform project folder",
        ));
    };
    require_dir(project, "project folder")?;
    let pipeline = crate::load_project_with(project, None, existing.compiled.as_deref())?;
    let derived = kumosql_refactor::project_reduction::cube_request_from_models(
        &pipeline,
        &existing.selector(),
    );
    drop(pipeline);
    let mut plan = if derived.request.outputs.is_empty() {
        let empty = CubePlan::empty(derived.request.cost.clone());
        Envelope::new(Command::CubePlan, empty)
    } else {
        let existing = ExistingCubeOptions {
            from_models: true,
            ..existing.clone()
        };
        let context = cost.context()?;
        plan_cube_request_with_cost(
            &derived.request,
            contracts,
            policy,
            context.as_ref(),
            &existing,
        )?
    };
    plan.report.derived = Some(derived);
    Ok(plan)
}

/// The JSON Schema (draft 2020-12) of a `kumosql/output-spec/v1` document, as shipped in
/// `schemas/v1/requests/output-spec.schema.json`.
pub const OUTPUT_SPEC_SCHEMA: &str = include_str!("../schemas/v1/requests/output-spec.schema.json");

/// Plan the outputs of an output spec over a Malloy model.
///
/// `outputs` is a `kumosql/output-spec/v1` YAML or JSON file and `model` the folder of `.malloy`
/// files its sources come from. `request` is an optional `kumosql/cube-plan-request/v1` file whose
/// own outputs, pinned and existing cubes, tables, cost model and shortcuts are planned together
/// with the spec's; its tables win over the ones the model implies. The plan carries a
/// `semantic` section: the share of the spec's measures planned, and a typed reason for each one
/// that was not. Reads files only; nothing is run or written.
pub fn cube_plan_outputs_with_options(
    request: Option<&Path>,
    outputs: &Path,
    model: Option<&Path>,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    let Some(model_dir) = model else {
        return Err(missing_model());
    };
    require_file(outputs, "output spec file")?;
    require_dir(model_dir, "models folder")?;
    let spec = load_output_spec(outputs).map_err(|e| bad_input(e.0))?;
    plan_output_specs_from_files(
        request,
        vec![spec],
        model_dir,
        &[],
        contracts,
        policy,
        cost,
        existing,
    )
}

/// The `kumosql/output-spec/v1` files named by `paths`: each named file, and the files directly
/// inside each named folder that declare `spec: kumosql/output-spec/v1`, or `version: 1` with
/// `measures` (a flat spec); other files in a folder, such as the split family files a spec
/// includes, are skipped. Sorted by name within a folder.
/// A folder with no output spec is an input error that names it.
pub fn output_spec_files(
    paths: &[std::path::PathBuf],
) -> Result<Vec<std::path::PathBuf>, CliError> {
    let mut out = Vec::new();
    for path in paths {
        if !kumosql_pipeline::fs_paths::is_dir(path) {
            out.extend(crate::semantic_files(
                std::slice::from_ref(path),
                "output spec",
            )?);
            continue;
        }
        let before = out.len();
        for file in crate::semantic_files(std::slice::from_ref(path), "output spec")? {
            if declares_output_spec(&file) {
                out.push(file);
            }
        }
        if out.len() == before {
            return Err(bad_input(format!(
                "the output spec folder {} holds no {OUTPUT_SPEC_ID} document (a YAML or JSON file with `spec: {OUTPUT_SPEC_ID}`, or `version: 1` and `measures`)",
                display_name(path),
            )));
        }
    }
    Ok(out)
}

const OUTPUT_SPEC_ID: &str = kumosql_analysis::cube_semantic::OUTPUT_SPEC;

fn declares_output_spec(path: &Path) -> bool {
    let Ok(meta) = kumosql_pipeline::fs_paths::metadata(path) else {
        return false;
    };
    if meta.len() > MAX_CUBE_PLAN_BYTES as u64 * 4 {
        // too large to sniff here; `load_output_spec` reports its own limit
        return true;
    }
    let Ok(text) = kumosql_pipeline::fs_paths::read_to_string(path) else {
        return false;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value: Option<serde_json::Value> = if text.trim_start().starts_with('{') {
        serde_json::from_str(text).ok()
    } else {
        serde_yaml::from_str::<serde_yaml::Value>(text)
            .ok()
            .and_then(|v| serde_json::to_value(v).ok())
    };
    let Some(value) = value else {
        return false;
    };
    let declared = value.get("spec").and_then(serde_json::Value::as_str) == Some(OUTPUT_SPEC_ID);
    // a flat spec may carry `version: 1` instead
    let flat = value.get("version").and_then(serde_json::Value::as_u64) == Some(1)
        && value.get("measures").is_some();
    declared || flat
}

fn missing_model() -> CliError {
    CliError::new(
        ErrorKind::BadArguments,
        "an output spec needs --model, the folder of .malloy files its sources come from (or semantic.models in kumosql.yaml)",
    )
}

/// [`cube_plan_outputs_with_options`] over several output specs planned together: `outputs`
/// are output-spec files or folders ([`output_spec_files`]), for example the
/// `semantic.output_specs` of `kumosql.yaml`. Their outputs share one plan, so a cube can serve
/// outputs of different specs. Model files matching `ignore` (`malloy_ignore` and
/// `semantic.ignore`) are left out of `model`.
///
/// With one spec the plan is the one [`cube_plan_outputs_with_options`] gives. With several, the
/// `semantic` section sums their measures (`share_covered` over all of them) and lists the
/// measures, joins, merges, outputs, invariants and exclusions of each spec in order; its
/// `product` is set only when exactly one spec declares one. Output ids must be unique across the
/// specs. Reads files only; nothing is run or written.
#[allow(clippy::too_many_arguments)]
pub fn cube_plan_output_specs_with_options(
    request: Option<&Path>,
    outputs: &[std::path::PathBuf],
    model: Option<&Path>,
    ignore: &[String],
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    if outputs.is_empty() {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "give an output spec file or folder (--outputs, or semantic.output_specs in kumosql.yaml)",
        ));
    }
    let Some(model_dir) = model else {
        return Err(missing_model());
    };
    let files = output_spec_files(outputs)?;
    require_dir(model_dir, "models folder")?;
    let mut specs = Vec::with_capacity(files.len());
    for file in &files {
        specs.push(
            load_output_spec(file)
                .map_err(|e| bad_input(format!("output spec {}: {}", display_name(file), e.0)))?,
        );
    }
    plan_output_specs_from_files(
        request, specs, model_dir, ignore, contracts, policy, cost, existing,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_output_specs_from_files(
    request: Option<&Path>,
    specs: Vec<OutputSpec>,
    model_dir: &Path,
    ignore: &[String],
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    let base = match request {
        Some(path) => {
            require_file(path, "request file")?;
            let file = kumosql_pipeline::fs_paths::open_file(path).map_err(|_| {
                CliError::new(
                    ErrorKind::NotReadable,
                    format!("the request file {} cannot be read", display_name(path)),
                )
            })?;
            Some(parse_cube_plan_request(&read_cube_plan_json(file)?)?)
        }
        None => None,
    };
    let model = kumosql_pipeline::malloy_model::read_malloy_dir_ignoring(model_dir, ignore);
    let schema = match existing.schema_path() {
        Some(path) => crate::load_schema(Some(path))?,
        None => None,
    };
    plan_parsed_output_specs_with_schema(
        &specs,
        &model,
        schema.as_ref(),
        base,
        contracts,
        policy,
        cost,
        existing,
    )
}

/// [`cube_plan_outputs_with_options`] on texts and a model in hand.
pub fn cube_plan_outputs_text(
    spec: &str,
    model: &kumosql_pipeline::malloy_model::MalloyModel,
    base: Option<CubePlanRequest>,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    cube_plan_outputs_text_with_schema(spec, model, None, base, contracts, policy, cost, existing)
}

/// Like [`cube_plan_outputs_text`], additionally consulting `schema` to disambiguate nested
/// BigQuery `STRUCT.field` column paths from Malloy join aliases.
#[allow(clippy::too_many_arguments)]
pub fn cube_plan_outputs_text_with_schema(
    spec: &str,
    model: &kumosql_pipeline::malloy_model::MalloyModel,
    schema: Option<&kumosql_pipeline::schema_file::SchemaFile>,
    base: Option<CubePlanRequest>,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    let spec = parse_output_spec(spec).map_err(|e| bad_input(e.0))?;
    plan_parsed_output_specs_with_schema(
        std::slice::from_ref(&spec),
        model,
        schema,
        base,
        contracts,
        policy,
        cost,
        existing,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_parsed_output_specs_with_schema(
    specs: &[OutputSpec],
    model: &kumosql_pipeline::malloy_model::MalloyModel,
    schema: Option<&kumosql_pipeline::schema_file::SchemaFile>,
    base: Option<CubePlanRequest>,
    contracts: Option<&Path>,
    policy: Option<ContractPolicy>,
    cost: &crate::CostOptions,
    existing: &ExistingCubeOptions,
) -> Result<Envelope<CubePlan>, CliError> {
    let mut translations = Vec::with_capacity(specs.len());
    for spec in specs {
        translations.push(
            translate_output_spec_with_schema(model, spec, schema).map_err(|e| bad_input(e.0))?,
        );
    }
    let mut request = match base {
        Some(r) => r,
        None => serde_json::from_value(serde_json::json!({
            "request": CUBE_PLAN_REQUEST,
            "outputs": [],
        }))
        .map_err(|_| CliError::new(ErrorKind::Internal, "the empty request is invalid"))?,
    };
    let mut known: BTreeSet<String> = request.tables.iter().map(|t| t.name.clone()).collect();
    let mut reports = Vec::with_capacity(translations.len());
    for translation in translations {
        for table in translation.tables {
            if known.insert(table.name.clone()) {
                request.tables.push(table);
            }
        }
        request.outputs.extend(translation.outputs);
        reports.push(translation.report);
    }
    let translation = Merged {
        report: merge_semantic_reports(reports),
    };
    let envelope = if request.outputs.is_empty() {
        let mut env = Envelope::new(Command::CubePlan, CubePlan::empty(request.cost.clone()));
        env.report.semantic = Some(translation.report);
        env
    } else {
        plan_cube_request_with_cost_and_semantic(
            &request,
            contracts,
            policy,
            cost.context()?.as_ref(),
            existing,
            Some(&translation.report),
        )?
    };
    Ok(envelope)
}

/// What the plan reports of the specs it translated.
struct Merged {
    report: kumosql_analysis::cube_semantic::SemanticReport,
}

/// One `semantic` section for several specs: one spec's report as it is; several summed and
/// listed in spec order, with `product` only when exactly one spec declares one.
fn merge_semantic_reports(
    mut reports: Vec<kumosql_analysis::cube_semantic::SemanticReport>,
) -> kumosql_analysis::cube_semantic::SemanticReport {
    if reports.len() == 1 {
        return reports.remove(0);
    }
    let mut merged = kumosql_analysis::cube_semantic::SemanticReport {
        spec: OUTPUT_SPEC_ID.to_string(),
        measures_total: 0,
        measures_covered: 0,
        measures_rolled_up: 0,
        measures_from_base_table: 0,
        share_covered: 1.0,
        measures: Vec::new(),
        join_plans: Vec::new(),
        merges: Vec::new(),
        products: Vec::new(),
        product: None,
        output_specs: Vec::new(),
        invariants: Vec::new(),
        non_semantic: Vec::new(),
        gaps: Vec::new(),
    };
    let products = reports.iter().filter(|r| r.product.is_some()).count();
    for report in reports {
        merged.measures_total += report.measures_total;
        merged.measures_covered += report.measures_covered;
        merged.measures_rolled_up += report.measures_rolled_up;
        merged.measures_from_base_table += report.measures_from_base_table;
        merged.measures.extend(report.measures);
        merged.join_plans.extend(report.join_plans);
        merged.merges.extend(report.merges);
        merged.products.extend(report.products);
        if products == 1 && report.product.is_some() {
            merged.product = report.product;
        }
        merged.output_specs.extend(report.output_specs);
        merged.invariants.extend(report.invariants);
        merged.non_semantic.extend(report.non_semantic);
        merged.gaps.extend(report.gaps);
    }
    if merged.measures_total > 0 {
        merged.share_covered =
            ((merged.measures_covered as f64 / merged.measures_total as f64) * 10_000.0).round()
                / 10_000.0;
    }
    merged
}
