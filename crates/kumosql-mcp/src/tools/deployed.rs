//! `deployed_status`: is the table built, and does it still look like the repository says?
//!
//! The repository and the warehouse drift: a model is renamed and the live table still has the old
//! column, a model was never built, a partitioning changed. This compares the loaded project (what
//! a model's query outputs, its `partitionBy` / `clusterBy` config) with the schema snapshot (a file
//! of `INFORMATION_SCHEMA.COLUMNS` someone exported), **offline and read-only**: it never queries a
//! warehouse, never builds anything and never writes. "Not in the snapshot" is not "not built".
//!
//! `check_query` uses [`check_draft`]: a table the draft reads that is missing from the snapshot, a
//! column the draft uses that the repository has but the deployed table lacks, and an old snapshot.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::ModelKind;
use kumosql_sql::ast::{Expr, TableFactor};
use kumosql_types::{infer_ast, GType, SnapshotColumn};

use crate::answer::{clip, plural, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::{ratio, Project};
use crate::reasons::bare;
use crate::registry::{string, Args, Tool};
use crate::tools::check_query::Draft;
use crate::tools::TABLE_ARG;

const SHOWN: usize = 8;
const DAY: f64 = 86_400.0;

pub fn tool() -> Tool {
    Tool {
        name: "deployed_status",
        title: "Is the table built, and does it match the repository?",
        description: "Is this table built in the warehouse, and does it still match what the repository says? Compared offline from the schema \
snapshot (--schema-snapshot): built or not in the snapshot, columns only in the repository or only in the warehouse (with possible \
renames, never certain), type differences, and partitioning and clustering against the snapshot when it has those columns (else \
unknown, with the reason). Says how old the snapshot is. It never queries a warehouse, never builds anything and never writes.",
        properties: vec![("table", string(TABLE_ARG))],
        required: &["table"],
        open_world: false,
        run,
        assets: None,
    }
}

fn norm(text: &str) -> Option<String> {
    GType::parse(text).map(|t| t.to_string())
}

enum State<'a> {
    Rows(&'a [SnapshotColumn]),
    Absent,
    Ambiguous(Vec<String>),
    Unavailable(String),
}

fn snapshot_state<'a>(p: &'a Project, key: &str) -> State<'a> {
    if p.settings.schema_snapshot.is_none() {
        return State::Unavailable("no schema snapshot was given (--schema-snapshot)".into());
    }
    if let Some(error) = p.snapshot_error() {
        return State::Unavailable(format!(
            "the schema snapshot could not be read: {}",
            clip(error, 160)
        ));
    }
    let Some(snapshot) = p.snapshot() else {
        return State::Unavailable("the schema snapshot could not be read".into());
    };
    if let Some(rows) = p.snapshot_columns(key) {
        return State::Rows(rows);
    }
    let name = bare(key).to_lowercase();
    let same: Vec<String> = snapshot
        .tables()
        .keys()
        .filter(|t| t.rsplit('.').next() == Some(name.as_str()))
        .cloned()
        .collect();
    if same.len() > 1 {
        State::Ambiguous(same)
    } else {
        State::Absent
    }
}

fn age(p: &Project) -> Option<(f64, String)> {
    let snapshot = p.snapshot()?;
    let age = snapshot.age_now()?;
    let what = match age.source {
        kumosql_types::schema_snapshot::AgeSource::Exported => "snapshot export",
        kumosql_types::schema_snapshot::AgeSource::FileModified => "snapshot file",
    };
    Some((age.seconds, format!("{what} is {}", age.description)))
}

/// The model's output columns with the type its own query gives (reading the snapshot types of
/// the tables above it), or why they cannot be compared.
fn repository_columns(p: &Project, key: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let Some(model) = p.pipeline.models.get(key) else {
        let columns = p.columns_of(key);
        if columns.is_empty() {
            return Err("the project declares no columns for this source".into());
        }
        let declared = p.pipeline.source_schema.get(key);
        return Ok(columns
            .into_iter()
            .map(|c| {
                let t = declared.and_then(|d| d.get(&c)).and_then(|t| norm(t));
                (c, t)
            })
            .collect());
    };
    if !model.builds_a_table() {
        return Err(format!("a {} builds no table", model.kind.as_str()));
    }
    let outputs = p.pipeline.output_columns(key);
    if outputs.is_empty() {
        return Err(
            "the model's output columns are not known (its SQL could not be fully read)".into(),
        );
    }
    let mut types: BTreeMap<String, String> = BTreeMap::new();
    if let Some(query) = p.pipeline.model_query(key) {
        let typed = infer_ast(query, &p.column_types().catalog);
        if let Some(columns) = typed.columns {
            for c in columns {
                if let (Some(name), Some(t)) = (c.name, c.ty) {
                    if t.is_complete() {
                        types.insert(name.to_lowercase(), t.to_string());
                    }
                }
            }
        }
    }
    Ok(outputs
        .into_iter()
        .map(|c| {
            let t = types.get(&c.to_lowercase()).cloned();
            (c, t)
        })
        .collect())
}

/// One column of each side with the same known type and a close name, when each is the other's
/// single candidate.
fn possible_renames(
    only_repo: &[(String, Option<String>)],
    only_wh: &[(String, Option<String>)],
) -> Vec<(String, String)> {
    let close = |a: &str, b: &str| {
        let (a, b) = (a.to_lowercase(), b.to_lowercase());
        ratio(&a, &b) >= 0.6 || (a.len() >= 3 && b.contains(&a)) || (b.len() >= 3 && a.contains(&b))
    };
    let candidates =
        |name: &str, ty: &Option<String>, other: &[(String, Option<String>)]| -> Vec<String> {
            other
                .iter()
                .filter(|(o, t)| ty.is_some() && t == ty && close(name, o))
                .map(|(o, _)| o.clone())
                .collect()
        };
    let mut out = Vec::new();
    for (new, ty) in only_repo {
        let found = candidates(new, ty, only_wh);
        if found.len() != 1 {
            continue;
        }
        let old = &found[0];
        let old_ty = only_wh
            .iter()
            .find(|(o, _)| o == old)
            .and_then(|(_, t)| t.clone());
        let back = candidates(old, &old_ty, only_repo);
        if back.len() == 1 && back[0] == *new {
            out.push((new.clone(), old.clone()));
        }
    }
    out
}

/// The column names of a partition expression (`DATE(placed_at)` reads `placed_at`).
fn partition_columns(expression: &str) -> Option<BTreeSet<String>> {
    let expr = kumosql_sql::parse_expr(expression).ok()?;
    let mut found = BTreeSet::new();
    let mut opaque = false;
    crate::facts::walk(&expr, &mut |e| match e {
        Expr::Identifier(i) => {
            let upper = i.value.to_uppercase();
            if !matches!(
                upper.as_str(),
                "DAY" | "MONTH" | "YEAR" | "HOUR" | "WEEK" | "QUARTER"
            ) {
                found.insert(i.value.to_lowercase());
            }
        }
        Expr::CompoundIdentifier(parts) => {
            if let Some(last) = parts.last() {
                found.insert(last.value.to_lowercase());
            }
        }
        Expr::Subquery(_) => opaque = true,
        _ => {}
    });
    (!opaque && !found.is_empty()).then_some(found)
}

/// A column and its type, when that is known.
pub type TypedColumn = (String, Option<String>);

/// One table of the project next to the deployed one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    pub repository: Vec<TypedColumn>,
    pub warehouse: Vec<TypedColumn>,
    /// Columns on both sides.
    pub both: usize,
    pub only_in_repository: Vec<TypedColumn>,
    pub only_in_warehouse: Vec<TypedColumn>,
    /// `(repository name, warehouse name)` pairs that may be one renamed column.
    pub possible_renames: Vec<(String, String)>,
    /// `(column, repository type, warehouse type)`.
    pub type_differences: Vec<(String, String, String)>,
    /// Columns on both sides whose type is unknown on one of them.
    pub untyped: usize,
    /// Partitioning and clustering, one line each.
    pub layout: Vec<String>,
    /// What of the layout could not be compared, with the reason.
    pub layout_unknown: Vec<(String, String)>,
    /// `partitioning`, `requirePartitionFilter` and `clustering`, when they differ.
    pub layout_differences: Vec<&'static str>,
}

impl Comparison {
    /// Whether anything that was compared differs.
    pub fn differs(&self) -> bool {
        !self.only_in_repository.is_empty()
            || !self.only_in_warehouse.is_empty()
            || !self.type_differences.is_empty()
            || !self.layout_differences.is_empty()
    }
}

/// What the schema snapshot says about one table of the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deployed {
    Compared(Box<Comparison>),
    /// In the snapshot, and why its columns were not compared.
    NotCompared(String),
    NotInSnapshot,
    /// The snapshot tables that share its name.
    Ambiguous(Vec<String>),
    /// No snapshot could be read.
    Unavailable(String),
}

/// Compare one table of the project (its key) with the schema snapshot.
pub fn compare(p: &Project, key: &str) -> Deployed {
    match snapshot_state(p, key) {
        State::Rows(rows) => match comparison(p, key, rows) {
            Ok(found) => Deployed::Compared(Box::new(found)),
            Err(why) => Deployed::NotCompared(why),
        },
        State::Absent => Deployed::NotInSnapshot,
        State::Ambiguous(tables) => Deployed::Ambiguous(tables),
        State::Unavailable(why) => Deployed::Unavailable(why),
    }
}

fn find_column(list: &[TypedColumn], name: &str) -> Option<TypedColumn> {
    list.iter()
        .find(|(c, _)| c.eq_ignore_ascii_case(name))
        .cloned()
}

fn comparison(p: &Project, key: &str, rows: &[SnapshotColumn]) -> Result<Comparison, String> {
    let warehouse: Vec<TypedColumn> = rows
        .iter()
        .map(|r| (r.column.clone(), norm(&r.data_type)))
        .collect();
    let repository = repository_columns(p, key)?;
    let missing_in = |from: &[TypedColumn], other: &[TypedColumn]| -> Vec<TypedColumn> {
        from.iter()
            .filter(|(c, _)| find_column(other, c).is_none())
            .cloned()
            .collect()
    };
    let mut out = Comparison {
        only_in_repository: missing_in(&repository, &warehouse),
        only_in_warehouse: missing_in(&warehouse, &repository),
        ..Comparison::default()
    };
    for (c, repo_type) in &repository {
        let Some((_, wh_type)) = find_column(&warehouse, c) else {
            continue;
        };
        out.both += 1;
        match (repo_type, &wh_type) {
            (Some(a), Some(b)) if a != b => {
                out.type_differences.push((c.clone(), a.clone(), b.clone()));
            }
            (Some(_), Some(_)) => {}
            _ => out.untyped += 1,
        }
    }
    out.possible_renames = possible_renames(&out.only_in_repository, &out.only_in_warehouse);
    if let Some(ModelKind::Table | ModelKind::Incremental | ModelKind::Unknown) =
        p.pipeline.models.get(key).map(|m| m.kind)
    {
        (out.layout, out.layout_unknown, out.layout_differences) = layout(p, key, rows);
    }
    out.repository = repository;
    out.warehouse = warehouse;
    Ok(out)
}

fn layout(
    p: &Project,
    key: &str,
    rows: &[SnapshotColumn],
) -> (Vec<String>, Vec<(String, String)>, Vec<&'static str>) {
    let Some(model) = p.pipeline.models.get(key) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let snapshot = match p.snapshot() {
        Some(s) => s,
        None => return (Vec::new(), Vec::new(), Vec::new()),
    };
    let mut lines = Vec::new();
    let mut unknown = Vec::new();
    let mut differs = Vec::new();
    let js = model.path.as_deref().is_some_and(|f| f.ends_with(".js"));
    // partitioning
    if !snapshot.has_partitioning {
        unknown.push((
            "partitioning".into(),
            "the snapshot has no is_partitioning_column column".into(),
        ));
    } else if js {
        unknown.push((
            "partitioning".into(),
            "the model is defined in JavaScript; its config is not read here".into(),
        ));
    } else {
        let deployed: BTreeSet<String> = rows
            .iter()
            .filter(|r| r.is_partitioning == Some(true))
            .map(|r| r.column.to_lowercase())
            .collect();
        match &model.partition_by {
            None if deployed.is_empty() => {
                lines.push("partitioning: none on either side".to_string())
            }
            None => {
                lines.push(format!(
                    "partitioning: none in the repository, by {} in the warehouse",
                    deployed.iter().cloned().collect::<Vec<_>>().join(", ")
                ));
                differs.push("partitioning");
            }
            Some(expression) => match partition_columns(expression) {
                None => unknown.push((
                    "partitioning".into(),
                    format!(
                        "partitionBy {} is computed; only a column can be compared",
                        clip(expression, 60)
                    ),
                )),
                Some(repo) if repo == deployed => lines.push(format!(
                    "partitioning: by {} on both sides (granularity not compared)",
                    repo.iter().cloned().collect::<Vec<_>>().join(", ")
                )),
                Some(repo) => {
                    let wh = if deployed.is_empty() {
                        "none".to_string()
                    } else {
                        deployed.iter().cloned().collect::<Vec<_>>().join(", ")
                    };
                    lines.push(format!(
                        "partitioning: by {} in the repository, {wh} in the warehouse",
                        repo.iter().cloned().collect::<Vec<_>>().join(", ")
                    ));
                    differs.push("partitioning");
                }
            },
        }
        // requirePartitionFilter: compared only when both sides state it
        let deployed_requires = rows.iter().find_map(|r| r.require_partition_filter);
        if let (Some(repo), Some(wh), false) = (
            model.require_partition_filter,
            deployed_requires,
            deployed.is_empty(),
        ) {
            let said = |b: bool| if b { "required" } else { "not required" };
            if repo == wh {
                lines.push(format!("partition filter: {} on both sides", said(repo)));
            } else {
                lines.push(format!(
                    "partition filter: {} in the repository (requirePartitionFilter), {} in the warehouse",
                    said(repo),
                    said(wh)
                ));
                differs.push("requirePartitionFilter");
            }
        }
    }
    // clustering
    if !snapshot.has_clustering {
        unknown.push((
            "clustering".into(),
            "the snapshot has no clustering_ordinal_position column".into(),
        ));
    } else if js {
        unknown.push((
            "clustering".into(),
            "the model is defined in JavaScript; its config is not read here".into(),
        ));
    } else {
        let mut deployed: Vec<(u32, String)> = rows
            .iter()
            .filter_map(|r| r.clustering_position.map(|n| (n, r.column.to_lowercase())))
            .collect();
        deployed.sort();
        let deployed: Vec<String> = deployed.into_iter().map(|(_, c)| c).collect();
        let repo: Vec<String> = model.cluster_by.iter().map(|c| c.to_lowercase()).collect();
        if repo == deployed {
            if !repo.is_empty() {
                lines.push(format!("clustering: by {} on both sides", repo.join(", ")));
            }
        } else {
            let show = |v: &[String]| {
                if v.is_empty() {
                    "none".to_string()
                } else {
                    v.join(", ")
                }
            };
            lines.push(format!(
                "clustering: {} in the repository, {} in the warehouse",
                show(&repo),
                show(&deployed)
            ));
            differs.push("clustering");
        }
    }
    (lines, unknown, differs)
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let key = p.need_table(args.str("table").unwrap_or_default())?;
    let name = bare(&key);
    let model = p.pipeline.models.get(&key);
    let mut answer = Answer::new("");
    answer.field("table", key.as_str());
    let state = snapshot_state(p, &key);
    if let State::Unavailable(why) = &state {
        answer.summary = format!("Cannot compare {name} with the warehouse: {why}.");
        answer.field("deployed", "unknown");
        answer.unknown("whether the table is built and matches", why.clone());
        answer.next("Export INFORMATION_SCHEMA.COLUMNS (a free metadata query, run by someone with warehouse access) and start the server with --schema-snapshot FILE; this tool never queries a warehouse.");
        return Ok(answer);
    }
    let old = match age(p) {
        Some((seconds, text)) => {
            let old = seconds >= DAY;
            answer.field(
                "snapshot",
                if old {
                    format!("{text}; the deployed table may have changed since")
                } else {
                    text
                },
            );
            old
        }
        None => {
            answer.unknown(
                "how old the snapshot is",
                "the file has no timestamp column and its modification time is not known",
            );
            false
        }
    };
    if model.is_some_and(|m| m.disabled) {
        answer.unknown(
            "whether Dataform builds it",
            "the model is disabled: true, so Dataform never runs it",
        );
    }
    let rows = match state {
        State::Rows(rows) => rows,
        State::Ambiguous(tables) => {
            answer.field("deployed", "unknown");
            answer.summary = format!(
                "Cannot tell whether {name} is built: {} snapshot tables share its name.",
                tables.len()
            );
            answer.unknown(
                "which snapshot table is this one",
                format!("{} match; give the snapshot its project and dataset columns (table_catalog, table_schema)", tables.iter().take(3).cloned().collect::<Vec<_>>().join(", ")),
            );
            answer.next(
                "Re-export the snapshot with table_catalog and table_schema, then ask again.",
            );
            return Ok(answer);
        }
        _ => {
            answer.field("deployed", "not_in_snapshot");
            answer.summary = format!("{name} is not in the schema snapshot: it may not be built, or it was built after the export.");
            let dataset = crate::reasons::tail(&key, 2)
                .split('.')
                .next()
                .unwrap_or("")
                .to_lowercase();
            let covered = p
                .snapshot()
                .map(|s| {
                    s.tables()
                        .keys()
                        .any(|t| t.split('.').rev().nth(1) == Some(dataset.as_str()))
                })
                .unwrap_or(false);
            if !covered {
                answer.unknown(
                    "whether the snapshot covers this dataset",
                    format!("it lists no table of dataset {dataset}; it may leave the dataset out"),
                );
            } else {
                answer.unknown(
                    "whether it is built",
                    "absent from the snapshot; a table built after the export would be missing too",
                );
            }
            answer.next(format!(
                "If {name} should exist, build it (a Dataform run by someone with access; this tool builds nothing) or refresh the snapshot if it was built since, then ask again."
            ));
            return Ok(answer);
        }
    };
    answer.field("deployed", "in_snapshot");
    let compared = match comparison(p, &key, rows) {
        Ok(found) => found,
        Err(why) => {
            answer.summary = format!("{name} is in the schema snapshot ({} columns); its columns were not compared with the repository.", rows.len());
            answer.count("warehouse_columns", rows.len());
            answer.unknown("columns against the repository", why);
            answer.next("Check the model's output columns with describe_table, then ask again.");
            return Ok(answer);
        }
    };
    let differs = compared.differs();
    let Comparison {
        repository,
        warehouse,
        both,
        only_in_repository: only_repo,
        only_in_warehouse: only_wh,
        possible_renames: renames,
        type_differences,
        untyped,
        layout: lines,
        layout_unknown,
        layout_differences: layout_diffs,
    } = compared;
    let diffs: Vec<J> = type_differences
        .iter()
        .map(|(c, a, b)| crate::obj! {"column" => c.as_str(), "repository" => a.as_str(), "snapshot" => b.as_str()})
        .collect();
    answer.count("repository_columns", repository.len());
    answer.count("warehouse_columns", warehouse.len());
    answer.count("in_both", both);
    answer.count("only_in_repository", only_repo.len());
    answer.count("only_in_warehouse", only_wh.len());
    answer.count("possible_renames", renames.len());
    answer.count("type_differences", diffs.len());
    answer.count("layout_differences", layout_diffs.len());
    let typed = |list: &[(String, Option<String>)]| -> Vec<String> {
        list.iter()
            .map(|(c, t)| format!("{c} {}", t.as_deref().unwrap_or("?")))
            .collect()
    };
    answer.list(
        "only_in_repository",
        Listing::page(&typed(&only_repo), 0, SHOWN).keep(1),
    );
    answer.list(
        "only_in_warehouse",
        Listing::page(&typed(&only_wh), 0, SHOWN).keep(1),
    );
    let rename_lines: Vec<String> = renames
        .iter()
        .map(|(new, old)| {
            let ty = find_column(&only_repo, new).and_then(|(_, t)| t).unwrap_or_else(|| "?".into());
            clip(&format!("{old} (warehouse) may now be {new} (repository), both {ty}; possible rename, not certain"), 150)
        })
        .collect();
    answer.list(
        "possible_renames",
        Listing::page(&rename_lines, 0, SHOWN).keep(1),
    );
    answer.list("type_differences", Listing::page(&diffs, 0, SHOWN).keep(1));
    answer.list(
        "partitioning_and_clustering",
        Listing::new(lines.clone()).keep(1),
    );
    for (what, why) in layout_unknown {
        answer.unknown(what, why);
    }
    if untyped > 0 {
        answer.unknown(
            format!("types of {untyped} column{}", plural(untyped)),
            "the model's query does not fix them or the snapshot's type is not one KumoSQL reads, so they were not compared",
        );
    }
    if model.is_none() {
        answer.unknown(
            "partitioning and clustering",
            "this is a declared source; its config is not in the project",
        );
    }
    let mut parts: Vec<String> = Vec::new();
    if !only_repo.is_empty() {
        parts.push(format!("{} only in the repository", only_repo.len()));
    }
    if !only_wh.is_empty() {
        parts.push(format!("{} only in the warehouse", only_wh.len()));
    }
    if !renames.is_empty() {
        parts.push(format!(
            "{} possible rename{}",
            renames.len(),
            plural(renames.len())
        ));
    }
    if !diffs.is_empty() {
        parts.push(format!(
            "{} type difference{}",
            diffs.len(),
            plural(diffs.len())
        ));
    }
    if !layout_diffs.is_empty() {
        parts.push(format!("{} differ", layout_diffs.join(" and ")));
    }
    answer.summary =
        if differs {
            format!(
                "{name} is built (in the snapshot) and differs from the repository: {}.",
                parts.join(", ")
            )
        } else {
            format!(
            "{name} is built and its columns{} match the repository as far as the snapshot shows.",
            if lines.is_empty() { "" } else { ", partitioning and clustering" }
        )
        };
    if !only_repo.is_empty() || !diffs.is_empty() {
        answer.next(format!(
            "Build {name} (a Dataform run by someone with access; this tool builds nothing) so the table gets the repository's columns, or refresh the snapshot if it was built since; then ask again."
        ));
    }
    if !only_wh.is_empty() && only_repo.is_empty() {
        answer.next(format!(
            "The warehouse table has columns the model no longer outputs ({}, ...): code that reads them is reading a stale column; rebuild {name} to drop them.",
            only_wh[0].0
        ));
    }
    if layout_diffs.contains(&"partitioning") || layout_diffs.contains(&"clustering") {
        answer.next("BigQuery refuses to replace a table whose partitioning differs (\"cannot replace a table with a different partitioning spec\"): the table's owner has to drop it, or the config goes back to the deployed spec.");
    }
    if layout_diffs.contains(&"requirePartitionFilter") {
        answer.next(format!(
            "Until {name} is rebuilt, BigQuery refuses (or accepts) a query without a partition filter as the deployed table says; check_query on a draft that reads it applies the stricter rule."
        ));
    }
    if !differs {
        answer.next(if old {
            "Nothing differs in what the snapshot shows; it is old, so refresh it before relying on this."
        } else {
            "Nothing differs in what the snapshot shows; refresh the snapshot if the table was rebuilt since."
        });
    }
    Ok(answer)
}

/// What `check_query` adds about the deployed tables of a draft.
#[derive(Debug, Default)]
pub struct DraftNotes {
    pub findings: Vec<J>,
    pub gaps: Vec<(String, String)>,
    pub next: Vec<String>,
}

/// `{table key: lower-case columns the draft names}` for the project tables it reads.
fn used_columns(draft: &Draft) -> BTreeMap<String, BTreeSet<String>> {
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    let mut selects = Vec::new();
    draft.query.walk_selects(|s| selects.push(s.clone()));
    for select in &selects {
        for twj in &select.from {
            let factors =
                std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation));
            for factor in factors {
                if let TableFactor::Table { name, alias, .. } = factor {
                    if let Some(key) = draft.key_of(&name.dotted()) {
                        owners.insert(name.base_name().to_lowercase(), key.to_string());
                        if let Some(a) = alias {
                            owners.insert(a.value.to_lowercase(), key.to_string());
                        }
                    }
                }
            }
        }
    }
    let keys = draft.keys();
    let single = if keys.len() == 1 {
        keys.iter().next().cloned()
    } else {
        None
    };
    let mut used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    draft.query.walk_exprs(|e| match e {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let qualifier = parts[parts.len() - 2].value.to_lowercase();
            if let Some(key) = owners.get(&qualifier) {
                used.entry(key.clone())
                    .or_default()
                    .insert(parts[parts.len() - 1].value.to_lowercase());
            }
        }
        Expr::Identifier(i) => {
            if let Some(key) = &single {
                used.entry(key.clone())
                    .or_default()
                    .insert(i.value.to_lowercase());
            }
        }
        _ => {}
    });
    used
}

pub fn check_draft(p: &Project, draft: &Draft) -> DraftNotes {
    let mut notes = DraftNotes::default();
    if p.settings.schema_snapshot.is_none() {
        notes.gaps.push((
            "the deployed tables".into(),
            "not checked: no schema snapshot was given (--schema-snapshot)".into(),
        ));
        return notes;
    }
    if let Some(error) = p.snapshot_error() {
        notes.gaps.push((
            "the deployed tables".into(),
            format!(
                "not checked: the schema snapshot could not be read ({})",
                clip(error, 140)
            ),
        ));
        return notes;
    }
    let used = used_columns(draft);
    let mut missing = Vec::new();
    for key in draft.keys() {
        match snapshot_state(p, &key) {
            State::Rows(rows) => {
                let have: BTreeSet<String> = rows.iter().map(|r| r.column.to_lowercase()).collect();
                let repo: BTreeSet<String> = p
                    .columns_of(&key)
                    .iter()
                    .map(|c| c.to_lowercase())
                    .collect();
                for column in used.get(&key).into_iter().flatten() {
                    if repo.contains(column) && !have.contains(column) {
                        notes.findings.push(crate::obj! {
                            "check" => "deployed",
                            "what" => format!("{}.{column} is in the repository but not in the deployed table (schema snapshot)", bare(&key)),
                            "fix" => format!("Build {} (a Dataform run by someone with access) or refresh the snapshot if it was built since; until then BigQuery answers column not found.", bare(&key)),
                        });
                    }
                }
            }
            State::Absent | State::Ambiguous(_) => missing.push(key),
            State::Unavailable(_) => {}
        }
    }
    if !missing.is_empty() {
        let names: Vec<String> = missing.iter().take(3).map(|k| bare(k)).collect();
        notes.gaps.push((
            format!("{} table{} not in the schema snapshot: {}", missing.len(), plural(missing.len()), names.join(", ")),
            "it may not be built, or was built after the export; the query fails if it does not exist".into(),
        ));
        notes.next.push(format!(
            "deployed_status table={} says whether it is built and matches the repository.",
            bare(&missing[0])
        ));
    }
    if let Some((seconds, text)) = age(p) {
        if seconds >= DAY {
            notes.gaps.push((
                "the deployed tables".into(),
                format!("{text}; the deployed tables may have changed since"),
            ));
        }
    }
    notes
}
