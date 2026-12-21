//! What turns a cube plan into SQLX, without the project: the report types of `--emit-sqlx`,
//! and the checks that decide what the patch may contain.
//!
//! * **Consumer proof** ([`prove_consumer`]): a project model that reads the base tables moves to
//!   a cube only with a proof. The proof is the roll-up proof of [`check_rollup`] from the
//!   cube to the model's own query, plus one stricter rule for every dimension the model joins
//!   that the cube does not: it may move after the aggregation (a *late join*) only when
//!   * every join key is in the cube's grain,
//!   * the join cannot fan out (the join columns are the dimension's declared key), and
//!   * the join cannot drop rows: a `LEFT` join, or an `INNER` join the request declares
//!     `every_row_matches`.
//!
//!   Anything else is refused with a typed [`Reason`]; the model stays as it is.
//! * **Storage** ([`choose_storage`]): the partition and cluster columns of a generated cube. A
//!   column the convention file names wins; otherwise a `DATE`, `DATETIME` or `TIMESTAMP` grain
//!   column partitions the cube and up to four high-cardinality grain columns cluster it, each
//!   only when the source table has the column.
//! * **Schedules** ([`parse_schedule`], [`order_builds`]): the builds are ordered so a cube is
//!   refreshed before its earliest consumer, from the tag schedules the project configures; with
//!   none, by dependency only.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::to_sqlx::ConfigField;
use serde::Serialize;

use super::*;

/// The distinct count from which a grain column is clustered on when nothing is configured.
pub const HIGH_CARDINALITY: f64 = 1000.0;

/// The most clustering columns BigQuery accepts.
pub const MAX_CLUSTER_COLUMNS: usize = 4;

/// A typed reason a rewrite or a choice was not made. Names tables, columns, models and cubes,
/// never a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub code: &'static str,
    pub detail: String,
}

impl Reason {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Reason {
        Reason {
            code,
            detail: detail.into(),
        }
    }
}

/// The SQLX of a cube plan: what to add and change, and what was and was not proved.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CubeSqlx {
    /// The files and the unified diff that applies them.
    pub patch: SqlxPatch,
    /// The generated cubes.
    pub cubes: Vec<EmittedCube>,
    /// One verdict per output that names a model of the project.
    pub consumers: Vec<ConsumerVerdict>,
    /// Every dimension join a consumer has that the cube does not, and whether it moved.
    pub late_joins: Vec<LateJoin>,
    /// The order the cubes are built in.
    pub build_order: BuildOrder,
    /// The output products of a flat output spec, each a model built from the cubes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub products: Vec<EmittedProduct>,
    /// What was assumed or left out.
    pub notes: Vec<String>,
}

/// A generated output product: the model of one product of a flat output spec, assembled from
/// the planned outputs of its row families.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EmittedProduct {
    /// The product's name in the spec.
    pub product: String,
    /// The model's name.
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The file in the patch, or none when the product was not generated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// How readers refer to it.
    pub reference: String,
    /// Always `table`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Tags, description, clustering and row conditions with where each value came from.
    pub config: Vec<ConfigField>,
    /// Why the product was not generated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Reason>,
}

/// The patch: `git apply` accepts `diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlxPatch {
    pub files: Vec<PatchFile>,
    pub diff: String,
}

/// One file of the patch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PatchFile {
    /// Project-relative, with `/`.
    pub path: String,
    /// `add` or `modify`.
    pub action: &'static str,
    /// The whole file as it is after the patch.
    pub contents: String,
}

/// A generated cube model.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EmittedCube {
    /// The cube's id in the plan.
    pub id: String,
    /// The model's name.
    pub model: String,
    /// The schema, when the project's conventions or default dataset give one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// The file in the patch, or none when the cube was not generated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// How consumers read it: the `${ref(...)}` in the project's style.
    pub reference: String,
    /// Always `table`: a cube is rebuilt from its query on every run, so it equals it.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Tags, description and key assertions with where each value came from.
    pub config: Vec<ConfigField>,
    pub storage: CubeStorage,
    /// Why the cube was not generated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<Reason>,
}

/// Partitioning and clustering of a cube.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CubeStorage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition_by: Option<PartitionChoice>,
    pub cluster_by: Vec<ClusterChoice>,
    pub notes: Vec<String>,
}

/// The column a cube is partitioned on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PartitionChoice {
    /// The cube column.
    pub column: String,
    /// The `partitionBy` expression.
    pub expression: String,
    /// `convention` or `schema`.
    pub source: &'static str,
    pub detail: String,
}

/// A clustering column of a cube.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClusterChoice {
    pub column: String,
    /// `convention` or `stats`.
    pub source: &'static str,
    pub detail: String,
}

/// The verdict on one consumer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConsumerVerdict {
    /// The output of the request.
    pub output: String,
    /// The project model, when the output names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The cube the model moves to (or the cube that was tried last).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cube: Option<String>,
    /// `proven`: the model is rewritten in the patch. `untouched`: it is not changed.
    pub verdict: &'static str,
    /// `filter_only`, `roll_up` or `late_join`, when proven.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// The dimensions joined after the aggregation.
    pub late_joins: Vec<String>,
    /// Why the model is untouched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    /// A read-only comparison of the model's current query with the rewrite, over the current
    /// tables (the cube inlined from its build query). Not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parity_sql: Option<String>,
}

/// A dimension join of a consumer that its cube does not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LateJoin {
    pub consumer: String,
    pub cube: String,
    pub dim: String,
    pub on: Vec<JoinKey>,
    pub kind: JoinKind,
    /// Every fact-side join column is in the cube's grain.
    pub keys_in_grain: bool,
    /// The join columns are this declared key of the dimension, so a row finds at most one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_key: Option<Vec<String>>,
    /// The join keeps every fact row: a `LEFT` join, or an `INNER` join that every row matches.
    pub preserves_rows: bool,
    /// Whether the join moves after the aggregation.
    pub moved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
}

/// The order cubes are built in.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BuildOrder {
    /// `schedule` when tag schedules were given, else `dependency`.
    pub basis: &'static str,
    pub steps: Vec<BuildStep>,
    pub notes: Vec<String>,
}

/// One cube to build.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BuildStep {
    pub cube: String,
    pub model: String,
    /// The cubes it reads, built before it.
    pub after: Vec<String>,
    /// The schedule tag the cube carries, so it runs with its earliest consumer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// The time of day (`HH:MM`) the cube must be fresh by: its earliest consumer's schedule.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_before: Option<String>,
    /// What reads the cube: models and other cubes, with their schedules.
    pub readers: Vec<BuildReader>,
}

/// A reader of a cube.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildReader {
    pub name: String,
    /// `model` or `cube`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

// ================================================================================ consumer proof

/// What a rewrite is: `filter_only` (the model's grain is the cube's), `roll_up` (it aggregates
/// the cube further) or `late_join` (it also joins dimensions after the aggregation).
pub type ConsumerKind = &'static str;

/// A proven rewrite of a consumer onto a cube.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerProof {
    pub kind: ConsumerKind,
    /// The dimensions joined after the aggregation.
    pub late_joins: Vec<String>,
    /// The roll-up SQL, reading the cube by its table name; its columns are the planner's names
    /// (`<table>__<column>` for a grain column, the measure's name).
    pub sql: String,
}

/// The proof attempt: every late join looked at, and the proof or the first reason it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerCheck {
    pub joins: Vec<LateJoinCheck>,
    pub outcome: Result<ConsumerProof, Reason>,
}

/// One join of the consumer that the cube does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateJoinCheck {
    pub dim: String,
    pub on: Vec<JoinKey>,
    pub kind: JoinKind,
    pub keys_in_grain: bool,
    pub unique_key: Option<Vec<String>>,
    pub preserves_rows: bool,
    pub reason: Option<Reason>,
}

impl LateJoinCheck {
    pub fn movable(&self) -> bool {
        self.reason.is_none()
    }
}

/// Can the project model read as `consumer` be computed from `cube`, with the dimensions it
/// joins moved after the aggregation? See the module documentation for the rules; nothing but a
/// proof returns `Ok`.
pub fn prove_consumer(consumer: &CubeSpec, cube: &CubeSpec, tables: &[TableDecl]) -> ConsumerCheck {
    let joins = late_join_checks(consumer, cube, tables);
    if let Some(bad) = joins.iter().find(|j| !j.movable()) {
        let reason = bad.reason.clone().expect("not movable");
        return ConsumerCheck {
            joins,
            outcome: Err(reason),
        };
    }
    let outcome = match check_rollup(consumer, cube, tables) {
        Err(why) => Err(Reason::new("no_rollup_proof", why)),
        Ok(proof) => {
            let movable: BTreeSet<&str> = joins.iter().map(|j| j.dim.as_str()).collect();
            if let Some(extra) = proof
                .late_joins
                .iter()
                .find(|d| !movable.contains(d.as_str()))
            {
                // The roll-up joins a dimension the join check did not clear.
                Err(Reason::new(
                    "join_not_checked",
                    format!(
                        "the roll-up joins {extra} after the aggregation, which was not checked"
                    ),
                ))
            } else {
                let same_grain = consumer.group_by.iter().collect::<BTreeSet<_>>()
                    == cube.group_by.iter().collect::<BTreeSet<_>>();
                let kind = if !proof.late_joins.is_empty() {
                    "late_join"
                } else if same_grain {
                    "filter_only"
                } else {
                    "roll_up"
                };
                Ok(ConsumerProof {
                    kind,
                    late_joins: proof.late_joins,
                    sql: proof.sql,
                })
            }
        }
    };
    ConsumerCheck { joins, outcome }
}

/// Every join of `consumer` that `cube` does not have unchanged, with what is known about moving
/// it after the aggregation.
pub fn late_join_checks(
    consumer: &CubeSpec,
    cube: &CubeSpec,
    tables: &[TableDecl],
) -> Vec<LateJoinCheck> {
    let by_name: BTreeMap<String, TableDecl> =
        tables.iter().map(|t| (t.name.clone(), t.clone())).collect();
    let grain: BTreeSet<String> = cube.group_by.iter().map(|c| norm_ident(c)).collect();
    let mut out = Vec::new();
    for join in &consumer.joins {
        let same = cube.joins.iter().find(|j| j.dim == join.dim);
        if same == Some(join) {
            continue;
        }
        let keys_in_grain = join
            .on
            .iter()
            .all(|k| grain.contains(&norm_ident(&format!("{}.{}", consumer.fact, k.fact))));
        let unique = unique_join(join, &by_name);
        let unique_key = unique.then(|| {
            let mut key: Vec<String> = join.on.iter().map(|k| k.dim.clone()).collect();
            key.sort();
            key.dedup();
            key
        });
        let preserves_rows = join.kind == JoinKind::Left || join.every_row_matches;
        let reason = if same.is_some() {
            Some(Reason::new(
                "join_differs_from_cube",
                format!(
                    "the cube joins {} differently from the model, so it cannot be joined after the aggregation",
                    join.dim
                ),
            ))
        } else if !keys_in_grain {
            Some(Reason::new(
                "join_key_not_in_grain",
                format!(
                    "a join column of {} is not in the cube's grain, so the join cannot move after the aggregation",
                    join.dim
                ),
            ))
        } else if !unique {
            Some(Reason::new(
                "join_may_fan_out",
                format!(
                    "the join columns are not a declared key of {}, so a row may match several rows",
                    join.dim
                ),
            ))
        } else if !preserves_rows {
            Some(Reason::new(
                "inner_join_may_drop_rows",
                format!(
                    "the INNER join of {} is not declared to match every row, so moving it could change the aggregates",
                    join.dim
                ),
            ))
        } else {
            None
        };
        out.push(LateJoinCheck {
            dim: join.dim.clone(),
            on: join.on.clone(),
            kind: join.kind,
            keys_in_grain,
            unique_key,
            preserves_rows,
            reason,
        });
    }
    out
}

// ================================================================================ storage

/// What the convention file says about storage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageConfig {
    /// The partition column: `column` or `table.column`.
    pub partition_by: Option<String>,
    /// The clustering columns in order: `column` or `table.column`.
    pub cluster_by: Vec<String>,
}

/// What the schema snapshot says about a column of a source table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceColumn {
    /// The snapshot does not list the table.
    UnknownTable,
    /// The table is listed without the column.
    Missing,
    /// The column, with its type when the snapshot has one.
    Present(Option<String>),
}

/// The partition and cluster columns of `cube`. `source` reads a column of a request table.
pub fn choose_storage(
    cube: &CubeSpec,
    config: &StorageConfig,
    tables: &[TableDecl],
    source: &dyn Fn(&str, &str) -> SourceColumn,
) -> CubeStorage {
    let mut storage = CubeStorage::default();
    // (table.column, table, column) in grain order
    let grain: Vec<(&str, &str, &str)> = cube
        .group_by
        .iter()
        .filter_map(|c| split_col(c).map(|(t, col)| (c.as_str(), t, col)))
        .collect();
    // `column`, `table.column`, or a trailing part of the table name (`sales.column` for
    // `shop.sales.column`)
    let matches = |written: &str, full: &str, column: &str| {
        let (written, full) = (written.to_lowercase(), full.to_lowercase());
        written == column.to_lowercase()
            || written == full
            || full.ends_with(&format!(".{written}"))
    };
    let distinct_of = |table: &str, column: &str| -> Option<f64> {
        tables
            .iter()
            .find(|t| t.name == table)
            .and_then(|t| t.distinct.get(column).copied())
    };

    // partition
    if let Some(written) = &config.partition_by {
        match grain.iter().find(|(f, _, c)| matches(written, f, c)) {
            Some((full, table, column)) => {
                let (expression, note) = partition_expression(&cube_col(full), source(table, column));
                storage.partition_by = Some(PartitionChoice {
                    column: cube_col(full),
                    expression,
                    source: "convention",
                    detail: format!("partition_by of the convention file names {written}"),
                });
                storage.notes.extend(note);
            }
            None => storage.notes.push(format!(
                "the convention file partitions on {written}, which is not in the cube's grain: the cube is not partitioned"
            )),
        }
    } else {
        for (full, table, column) in &grain {
            if let SourceColumn::Present(Some(ty)) = source(table, column) {
                if let Some(expression) = date_partition(&cube_col(full), &ty) {
                    storage.partition_by = Some(PartitionChoice {
                        column: cube_col(full),
                        expression,
                        source: "schema",
                        detail: format!(
                            "{table}.{column} is a {} column of the source",
                            ty.to_uppercase()
                        ),
                    });
                    break;
                }
            }
        }
        if storage.partition_by.is_none() {
            storage
                .notes
                .push("no grain column is a DATE, DATETIME or TIMESTAMP column of the source (or the schema snapshot does not say), so the cube is not partitioned".into());
        }
    }
    let partitioned = storage.partition_by.as_ref().map(|p| p.column.clone());

    // cluster
    if !config.cluster_by.is_empty() {
        for written in &config.cluster_by {
            if storage.cluster_by.len() == MAX_CLUSTER_COLUMNS {
                storage.notes.push(format!(
                    "at most {MAX_CLUSTER_COLUMNS} clustering columns: {written} and the rest are left out"
                ));
                break;
            }
            match grain.iter().find(|(f, _, c)| matches(written, f, c)) {
                Some((full, _, _)) if Some(cube_col(full)) != partitioned => {
                    storage.cluster_by.push(ClusterChoice {
                        column: cube_col(full),
                        source: "convention",
                        detail: format!("cluster_by of the convention file names {written}"),
                    })
                }
                Some(_) => {}
                None => storage.notes.push(format!(
                    "the convention file clusters on {written}, which is not in the cube's grain"
                )),
            }
        }
    } else {
        let mut candidates: Vec<(f64, usize, String, String)> = Vec::new();
        for (i, (full, table, column)) in grain.iter().enumerate() {
            if Some(cube_col(full)) == partitioned {
                continue;
            }
            let Some(distinct) = distinct_of(table, column) else {
                continue;
            };
            if distinct < HIGH_CARDINALITY {
                continue;
            }
            match source(table, column) {
                SourceColumn::Missing => continue,
                SourceColumn::Present(Some(ty)) if !clusterable(&ty) => continue,
                _ => {}
            }
            candidates.push((
                distinct,
                i,
                cube_col(full),
                format!("{table}.{column} has about {distinct} distinct values"),
            ));
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, _, column, detail) in candidates.into_iter().take(MAX_CLUSTER_COLUMNS) {
            storage.cluster_by.push(ClusterChoice {
                column,
                source: "stats",
                detail,
            });
        }
    }
    storage
}

/// `partitionBy` for a date-like column, or `None` when the type cannot partition a table.
fn date_partition(column: &str, ty: &str) -> Option<String> {
    match ty.trim().to_uppercase().as_str() {
        "DATE" => Some(column.to_string()),
        "TIMESTAMP" => Some(format!("TIMESTAMP_TRUNC({column}, DAY)")),
        "DATETIME" => Some(format!("DATETIME_TRUNC({column}, DAY)")),
        _ => None,
    }
}

/// The expression for a configured partition column, with a note when its type is not known.
fn partition_expression(column: &str, source: SourceColumn) -> (String, Option<String>) {
    match source {
        SourceColumn::Present(Some(ty)) => match date_partition(column, &ty) {
            Some(expression) => (expression, None),
            None => (
                column.to_string(),
                Some(format!(
                    "the partition column {column} is a {} column: it is used as the convention file says",
                    ty.to_uppercase()
                )),
            ),
        },
        _ => (
            column.to_string(),
            Some(format!(
                "the type of {column} is not in the schema snapshot: it is used as written, so it must be a DATE column"
            )),
        ),
    }
}

fn clusterable(ty: &str) -> bool {
    let ty = ty.trim().to_uppercase();
    !(ty.starts_with("FLOAT")
        || ty.starts_with("ARRAY")
        || ty.starts_with("STRUCT")
        || ty.starts_with("RECORD")
        || ty.starts_with("JSON")
        || ty.starts_with("GEOGRAPHY")
        || ty.starts_with("INTERVAL"))
}

// ================================================================================ schedules

/// A tag schedule as the minute of the day it first fires: `HH:MM`, or a daily cron
/// expression `M H * * *` whose minute and hour are numbers or comma lists of them (the
/// earliest firing counts).
pub fn parse_schedule(when: &str) -> Result<u32, String> {
    let when = when.trim();
    let number = |s: &str, max: u32| -> Option<u32> { s.parse::<u32>().ok().filter(|n| *n <= max) };
    let list =
        |s: &str, max: u32| -> Option<Vec<u32>> { s.split(',').map(|p| number(p, max)).collect() };
    if let Some((h, m)) = when.split_once(':') {
        return match (number(h, 23), number(m, 59)) {
            (Some(h), Some(m)) if !when.contains(' ') => Ok(h * 60 + m),
            _ => Err("expected HH:MM or a daily cron expression `M H * * *`".into()),
        };
    }
    let fields: Vec<&str> = when.split_whitespace().collect();
    if let [m, h, "*", "*", "*"] = fields.as_slice() {
        if let (Some(ms), Some(hs)) = (list(m, 59), list(h, 23)) {
            let first =
                hs.iter().min().copied().unwrap_or(0) * 60 + ms.iter().min().copied().unwrap_or(0);
            return Ok(first);
        }
    }
    Err("expected HH:MM or a daily cron expression `M H * * *` with a minute and an hour".into())
}

/// `HH:MM` of a minute of the day.
pub fn clock(minute: u32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// A cube as the build order sees it.
#[derive(Debug, Clone)]
pub struct BuildNode {
    pub cube: String,
    pub model: String,
    /// The cubes it reads.
    pub reads: Vec<String>,
    /// The models that read it, with their tags.
    pub readers: Vec<(String, Vec<String>)>,
}

/// Order the cubes: a cube after every cube it reads, then by the earliest schedule among its
/// readers (a cube that reads another is read by its reader's schedule too), then by id. With
/// `schedules` empty the order is by dependency only, and the report says so.
pub fn order_builds(nodes: &[BuildNode], schedules: &BTreeMap<String, String>) -> BuildOrder {
    let mut notes = Vec::new();
    let mut at: BTreeMap<String, u32> = BTreeMap::new();
    for (tag, when) in schedules {
        match parse_schedule(when) {
            Ok(minute) => {
                at.insert(tag.to_lowercase(), minute);
            }
            Err(why) => notes.push(format!("the schedule of tag {tag} is not used: {why}")),
        }
    }
    let basis = if at.is_empty() {
        notes.push(
            "no tag schedule was given (the `schedules` key of kumosql.yaml or --schedule), so the cubes are ordered by dependency only"
                .into(),
        );
        "dependency"
    } else {
        "schedule"
    };
    let ids: BTreeSet<&str> = nodes.iter().map(|n| n.cube.as_str()).collect();
    let earliest = |tags: &[String]| -> Option<(u32, String)> {
        tags.iter()
            .filter_map(|t| at.get(&t.to_lowercase()).map(|m| (*m, t.clone())))
            .min()
    };
    // the earliest schedule that needs each cube fresh: its readers', and its dependants'
    let mut need: BTreeMap<String, Option<(u32, String)>> = nodes
        .iter()
        .map(|n| {
            let best = n
                .readers
                .iter()
                .filter_map(|(_, tags)| earliest(tags))
                .min();
            (n.cube.clone(), best)
        })
        .collect();
    for _ in 0..nodes.len() {
        let mut changed = false;
        for n in nodes {
            let Some(mine) = need.get(&n.cube).cloned().flatten() else {
                continue;
            };
            for read in n.reads.iter().filter(|r| ids.contains(r.as_str())) {
                let theirs = need.entry(read.clone()).or_default();
                if theirs.as_ref().is_none_or(|t| mine < *t) {
                    *theirs = Some(mine.clone());
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    // Kahn's algorithm, the ready cube with the earliest need first.
    let mut done: Vec<&BuildNode> = Vec::new();
    let mut left: Vec<&BuildNode> = nodes.iter().collect();
    while !left.is_empty() {
        let finished: BTreeSet<&str> = done.iter().map(|n| n.cube.as_str()).collect();
        let mut ready: Vec<usize> = (0..left.len())
            .filter(|&i| {
                left[i]
                    .reads
                    .iter()
                    .all(|r| finished.contains(r.as_str()) || !ids.contains(r.as_str()))
            })
            .collect();
        if ready.is_empty() {
            // a cycle cannot come out of a plan; keep the rest in id order rather than loop
            notes.push("the cubes read each other in a cycle: the rest are in id order".into());
            ready = (0..left.len()).collect();
        }
        ready.sort_by(|&a, &b| {
            let key = |i: usize| {
                let n = need[&left[i].cube].as_ref().map(|(m, _)| *m);
                (n.is_none(), n.unwrap_or(0), left[i].cube.clone())
            };
            key(a).cmp(&key(b))
        });
        done.push(left.remove(ready[0]));
    }
    let steps = done
        .into_iter()
        .map(|n| {
            let best = need[&n.cube].clone();
            let mut readers: Vec<BuildReader> = n
                .readers
                .iter()
                .map(|(name, tags)| {
                    let e = earliest(tags);
                    BuildReader {
                        name: name.clone(),
                        kind: "model",
                        tag: e.as_ref().map(|(_, t)| t.clone()),
                        at: e.map(|(m, _)| clock(m)),
                    }
                })
                .collect();
            for other in nodes.iter().filter(|o| o.reads.contains(&n.cube)) {
                let e = need[&other.cube].clone();
                readers.push(BuildReader {
                    name: other.cube.clone(),
                    kind: "cube",
                    tag: e.as_ref().map(|(_, t)| t.clone()),
                    at: e.map(|(m, _)| clock(m)),
                });
            }
            readers.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
            let mut after: Vec<String> = n
                .reads
                .iter()
                .filter(|r| ids.contains(r.as_str()))
                .cloned()
                .collect();
            after.sort();
            BuildStep {
                cube: n.cube.clone(),
                model: n.model.clone(),
                after,
                tag: best.as_ref().map(|(_, t)| t.clone()),
                refresh_before: best.map(|(m, _)| clock(m)),
                readers,
            }
        })
        .collect();
    BuildOrder {
        basis,
        steps,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables() -> Vec<TableDecl> {
        serde_json::from_value(serde_json::json!([
            {"name": "sales", "rows": 1000000, "distinct": {"store_id": 5000, "channel": 3, "customer_id": 90000, "sold_on": 3650}},
            {"name": "stores", "rows": 500, "key": ["store_id"], "distinct": {"region": 5}},
            {"name": "promos", "rows": 50, "distinct": {"promo_id": 50}}
        ]))
        .unwrap()
    }

    fn spec(v: serde_json::Value) -> CubeSpec {
        serde_json::from_value(v).unwrap()
    }

    fn fine() -> CubeSpec {
        spec(serde_json::json!({
            "id": "fine", "fact": "sales",
            "group_by": ["sales.store_id", "sales.channel", "sales.sold_on"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }))
    }

    fn by_region(kind: &str, every: bool, on_fact: &str, dim_key: &str) -> CubeSpec {
        spec(serde_json::json!({
            "id": "by_region", "fact": "sales",
            "joins": [{"dim": "stores", "kind": kind, "every_row_matches": every,
                       "on": [{"fact": on_fact, "dim": dim_key}]}],
            "group_by": ["stores.region"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }))
    }

    #[test]
    fn a_left_join_on_a_declared_key_in_the_grain_moves_late() {
        let check = prove_consumer(
            &by_region("left", false, "store_id", "store_id"),
            &fine(),
            &tables(),
        );
        let proof = check.outcome.unwrap();
        assert_eq!(proof.kind, "late_join");
        assert_eq!(proof.late_joins, ["stores"]);
        assert!(check.joins[0].movable());
        assert_eq!(
            check.joins[0].unique_key.as_deref(),
            Some(&["store_id".to_string()][..])
        );
        assert!(proof.sql.contains("LEFT JOIN"), "{}", proof.sql);
    }

    #[test]
    fn an_inner_join_that_every_row_matches_moves_late() {
        let check = prove_consumer(
            &by_region("inner", true, "store_id", "store_id"),
            &fine(),
            &tables(),
        );
        assert_eq!(check.outcome.unwrap().kind, "late_join");
    }

    #[test]
    fn an_inner_join_that_may_drop_rows_is_not_moved() {
        let check = prove_consumer(
            &by_region("inner", false, "store_id", "store_id"),
            &fine(),
            &tables(),
        );
        let reason = check.outcome.unwrap_err();
        assert_eq!(reason.code, "inner_join_may_drop_rows");
        assert!(!check.joins[0].preserves_rows);
    }

    #[test]
    fn a_dimension_key_that_is_not_unique_may_fan_out() {
        let mut t = tables();
        t.iter_mut()
            .find(|t| t.name == "stores")
            .unwrap()
            .key
            .clear();
        let check = prove_consumer(
            &by_region("left", false, "store_id", "store_id"),
            &fine(),
            &t,
        );
        assert_eq!(check.outcome.unwrap_err().code, "join_may_fan_out");
        // a key that is only part of the join columns does not make it unique either
        let mut t = tables();
        t.iter_mut().find(|t| t.name == "stores").unwrap().key =
            vec!["store_id".into(), "region".into()];
        let check = prove_consumer(
            &by_region("left", false, "store_id", "store_id"),
            &fine(),
            &t,
        );
        assert_eq!(check.outcome.unwrap_err().code, "join_may_fan_out");
    }

    #[test]
    fn a_join_key_outside_the_grain_is_not_moved() {
        let coarse = spec(serde_json::json!({
            "id": "coarse", "fact": "sales", "group_by": ["sales.channel"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }));
        let check = prove_consumer(
            &by_region("left", false, "store_id", "store_id"),
            &coarse,
            &tables(),
        );
        assert_eq!(check.outcome.unwrap_err().code, "join_key_not_in_grain");
        assert!(!check.joins[0].keys_in_grain);
    }

    #[test]
    fn a_join_the_cube_makes_differently_is_not_moved() {
        let mut cube = fine();
        cube.joins = by_region("inner", false, "store_id", "store_id").joins;
        let check = prove_consumer(
            &by_region("left", false, "store_id", "store_id"),
            &cube,
            &tables(),
        );
        assert_eq!(check.outcome.unwrap_err().code, "join_differs_from_cube");
    }

    #[test]
    fn roll_up_and_filter_only_are_told_apart() {
        let by_channel = spec(serde_json::json!({
            "id": "by_channel", "fact": "sales", "group_by": ["sales.channel"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }));
        let check = prove_consumer(&by_channel, &fine(), &tables());
        assert_eq!(check.outcome.unwrap().kind, "roll_up");
        let mut same = fine();
        same.id = "same".into();
        same.filters = vec![serde_json::from_value(
            serde_json::json!({"column": "sales.channel", "op": "=", "value": "web"}),
        )
        .unwrap()];
        let check = prove_consumer(&same, &fine(), &tables());
        assert_eq!(check.outcome.unwrap().kind, "filter_only");
    }

    #[test]
    fn a_roll_up_the_planner_cannot_prove_is_refused_with_its_reason() {
        let distinct = spec(serde_json::json!({
            "id": "d", "fact": "sales", "group_by": ["sales.channel"],
            "measures": [{"name": "buyers", "agg": "count_distinct", "column": "sales.customer_id"}]
        }));
        let check = prove_consumer(&distinct, &fine(), &tables());
        assert_eq!(check.outcome.unwrap_err().code, "no_rollup_proof");
    }

    fn typed(
        map: &'static [(&'static str, &'static str, &'static str)],
    ) -> impl Fn(&str, &str) -> SourceColumn {
        move |table, column| {
            if map.iter().all(|(t, _, _)| *t != table) {
                return SourceColumn::UnknownTable;
            }
            match map.iter().find(|(t, c, _)| *t == table && *c == column) {
                Some((_, _, ty)) => SourceColumn::Present(Some(ty.to_string())),
                None => SourceColumn::Missing,
            }
        }
    }

    const SALES: &[(&str, &str, &str)] = &[
        ("sales", "store_id", "INT64"),
        ("sales", "channel", "STRING"),
        ("sales", "customer_id", "INT64"),
        ("sales", "sold_on", "DATE"),
    ];

    #[test]
    fn storage_is_derived_from_the_grain_and_the_source() {
        let cube = spec(serde_json::json!({
            "id": "c", "fact": "sales",
            "group_by": ["sales.sold_on", "sales.channel", "sales.store_id", "sales.customer_id"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }));
        let s = choose_storage(&cube, &StorageConfig::default(), &tables(), &typed(SALES));
        let p = s.partition_by.unwrap();
        assert_eq!(
            (p.column.as_str(), p.expression.as_str(), p.source),
            ("sales__sold_on", "sales__sold_on", "schema")
        );
        // customer_id (90000) before store_id (5000); channel (3) is not high-cardinality
        let c: Vec<&str> = s.cluster_by.iter().map(|c| c.column.as_str()).collect();
        assert_eq!(c, ["sales__customer_id", "sales__store_id"]);
    }

    #[test]
    fn a_timestamp_partitions_by_day() {
        let cube = spec(serde_json::json!({
            "id": "c", "fact": "sales", "group_by": ["sales.sold_on"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }));
        let s = choose_storage(
            &cube,
            &StorageConfig::default(),
            &tables(),
            &typed(&[("sales", "sold_on", "TIMESTAMP")]),
        );
        assert_eq!(
            s.partition_by.unwrap().expression,
            "TIMESTAMP_TRUNC(sales__sold_on, DAY)"
        );
    }

    #[test]
    fn configured_columns_win_over_derived_ones() {
        let cube = spec(serde_json::json!({
            "id": "c", "fact": "sales",
            "group_by": ["sales.sold_on", "sales.channel", "sales.store_id", "sales.customer_id"],
            "measures": [{"name": "net", "agg": "sum", "column": "sales.amount"}]
        }));
        let config = StorageConfig {
            partition_by: Some("sales.sold_on".into()),
            cluster_by: vec!["channel".into(), "store_id".into(), "missing_col".into()],
        };
        let s = choose_storage(&cube, &config, &tables(), &typed(SALES));
        assert_eq!(s.partition_by.as_ref().unwrap().source, "convention");
        let c: Vec<(&str, &str)> = s
            .cluster_by
            .iter()
            .map(|c| (c.column.as_str(), c.source))
            .collect();
        assert_eq!(
            c,
            [
                ("sales__channel", "convention"),
                ("sales__store_id", "convention")
            ]
        );
        assert!(
            s.notes.iter().any(|n| n.contains("missing_col")),
            "{:?}",
            s.notes
        );
        // a configured partition column outside the grain is not replaced by a derived one
        let config = StorageConfig {
            partition_by: Some("shipped_on".into()),
            cluster_by: Vec::new(),
        };
        let s = choose_storage(&cube, &config, &tables(), &typed(SALES));
        assert!(s.partition_by.is_none());
        assert!(s.notes.iter().any(|n| n.contains("shipped_on")));
    }

    #[test]
    fn clustering_keeps_at_most_four_columns_the_source_has() {
        let cols = ["a", "b", "c", "d", "e", "f"];
        let t: Vec<TableDecl> = vec![serde_json::from_value(serde_json::json!({
            "name": "sales",
            "distinct": {"a": 5000, "b": 4000, "c": 3000, "d": 2000, "e": 1500, "f": 9000}
        }))
        .unwrap()];
        let cube = spec(serde_json::json!({
            "id": "c", "fact": "sales",
            "group_by": cols.iter().map(|c| format!("sales.{c}")).collect::<Vec<_>>(),
            "measures": [{"name": "n", "agg": "count"}]
        }));
        // f is not in the snapshot's table
        let source = |table: &str, column: &str| {
            if table == "sales" && column != "f" {
                SourceColumn::Present(Some("STRING".into()))
            } else if table == "sales" {
                SourceColumn::Missing
            } else {
                SourceColumn::UnknownTable
            }
        };
        let s = choose_storage(&cube, &StorageConfig::default(), &t, &source);
        let c: Vec<&str> = s.cluster_by.iter().map(|c| c.column.as_str()).collect();
        assert_eq!(c, ["sales__a", "sales__b", "sales__c", "sales__d"]);
        // a FLOAT64 column cannot cluster a table
        let source = |_: &str, column: &str| {
            SourceColumn::Present(Some(
                if column == "a" { "FLOAT64" } else { "STRING" }.into(),
            ))
        };
        let s = choose_storage(&cube, &StorageConfig::default(), &t, &source);
        assert!(!s.cluster_by.iter().any(|c| c.column == "sales__a"));
    }

    #[test]
    fn schedules_read_clock_times_and_daily_cron() {
        assert_eq!(parse_schedule("06:30"), Ok(390));
        assert_eq!(parse_schedule("30 6 * * *"), Ok(390));
        assert_eq!(parse_schedule("0 18,6 * * *"), Ok(360));
        assert!(parse_schedule("*/5 * * * *").is_err());
        assert!(parse_schedule("0 6 * * 1").is_err());
        assert!(parse_schedule("25:00").is_err());
        assert!(parse_schedule("soon").is_err());
        assert_eq!(clock(390), "06:30");
    }

    fn node(cube: &str, reads: &[&str], readers: &[(&str, &[&str])]) -> BuildNode {
        BuildNode {
            cube: cube.into(),
            model: format!("m_{cube}"),
            reads: reads.iter().map(|s| s.to_string()).collect(),
            readers: readers
                .iter()
                .map(|(n, t)| (n.to_string(), t.iter().map(|s| s.to_string()).collect()))
                .collect(),
        }
    }

    #[test]
    fn a_cube_is_built_before_its_earliest_consumer() {
        let schedules: BTreeMap<String, String> = [
            ("DAILY".to_string(), "06:00".to_string()),
            ("NIGHTLY".to_string(), "02:00".to_string()),
        ]
        .into();
        let nodes = [
            node("a", &[], &[("r1", &["DAILY"])]),
            node("b", &[], &[("r2", &["NIGHTLY"]), ("r3", &["DAILY"])]),
            node("c", &["a"], &[("r4", &["NIGHTLY"])]),
        ];
        let order = order_builds(&nodes, &schedules);
        assert_eq!(order.basis, "schedule");
        let ids: Vec<&str> = order.steps.iter().map(|s| s.cube.as_str()).collect();
        // a must precede c; c is needed at 02:00, so a is too; b is needed at 02:00 as well
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(order.steps[0].refresh_before.as_deref(), Some("02:00"));
        assert_eq!(order.steps[0].tag.as_deref(), Some("NIGHTLY"));
        assert_eq!(order.steps[1].tag.as_deref(), Some("NIGHTLY"));
        assert_eq!(
            order.steps[2].after,
            Vec::<String>::new()
                .into_iter()
                .chain(["a".to_string()])
                .collect::<Vec<_>>()
        );
        // a later schedule goes last when nothing links the cubes
        let nodes = [
            node("late", &[], &[("r1", &["DAILY"])]),
            node("early", &[], &[("r2", &["NIGHTLY"])]),
        ];
        let order = order_builds(&nodes, &schedules);
        let ids: Vec<&str> = order.steps.iter().map(|s| s.cube.as_str()).collect();
        assert_eq!(ids, ["early", "late"]);
    }

    #[test]
    fn without_schedules_the_order_is_by_dependency_and_says_so() {
        let nodes = [node("b", &["a"], &[("r", &["X"])]), node("a", &[], &[])];
        let order = order_builds(&nodes, &BTreeMap::new());
        assert_eq!(order.basis, "dependency");
        assert!(order.notes.iter().any(|n| n.contains("dependency")));
        let ids: Vec<&str> = order.steps.iter().map(|s| s.cube.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert!(order
            .steps
            .iter()
            .all(|s| s.tag.is_none() && s.refresh_before.is_none()));
    }

    #[test]
    fn an_unreadable_schedule_is_reported_and_not_used() {
        let schedules: BTreeMap<String, String> =
            [("X".to_string(), "every hour".to_string())].into();
        let order = order_builds(&[node("a", &[], &[("r", &["X"])])], &schedules);
        assert_eq!(order.basis, "dependency");
        assert!(order.notes.iter().any(|n| n.contains("tag X")));
    }
}
