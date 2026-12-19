//! `semantic-parity --model NEW --replaces OLD`: the two sides are models of a project, named
//! the way the other commands name them, with `ref()` already resolved by the project graph.
//!
//! * `--model NEW --replaces OLD` compares two models of one project.
//! * `--model NAME --base REV --head REV` compares one model across two project states (folders
//!   or git revisions, read as `change-report` reads them). `--replaces` names the old model when
//!   it was renamed.
//! * With a compiled graph (`--compiled`), the compiled SQL of each model is read instead of the
//!   raw files.
//! * `--inline-left` / `--inline-right` fold intermediate models into one side as `WITH` tables,
//!   so both sides read the same upstream tables. `all` means every model that only that side
//!   reads. Only plain tables and views are folded: an incremental table, a model with pre or
//!   post operations, a model with an expression that cannot be resolved, or one whose query is
//!   not deterministic is refused with the reason.
//!
//! Names go through [`kumosql_refactor::pipeline_equivalence::resolve_model`], the resolver of
//! `reduce`, `consolidate` and `prove-models`: an exact key, or the one key ending with the name.
//! A name that fits several models is refused and the candidates are listed. Reading a git
//! revision runs `git` read-only on this computer ([`crate::git_input`]); nothing is written.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kumosql_analysis::semantic_parity::ParitySide;
use kumosql_pipeline::{Model, Pipeline, SchemaFile};
use kumosql_refactor::consolidate::{fold_sql, FOLDABLE};
use kumosql_refactor::pipeline_equivalence::{opaque, resolve_model, stored_rows_differ};
use kumosql_refactor::sqltools::{nondeterministic, query_or_error};

use crate::git_input::{load_side, Anchors, Side};
use crate::{CliError, ErrorKind};

/// Which models `semantic-parity` compares, and from which project states.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSelection {
    /// `--model`: the new model.
    pub model: String,
    /// `--replaces`: the old model (required without `--base`/`--head`).
    pub replaces: Option<String>,
    /// `--project`: the project folder (default: the current folder).
    pub project: Option<PathBuf>,
    /// `--base`: the project state the old model is read from, a folder or a git revision.
    pub base: Option<PathBuf>,
    /// `--head`: the project state the new model is read from, a folder or a git revision.
    pub head: Option<PathBuf>,
    /// `--repo`: a folder inside the git repository that revisions are read from.
    pub repo: Option<PathBuf>,
    /// `--compiled`: a compiled Dataform graph; the SQL of each model is read from it.
    pub compiled: Option<PathBuf>,
    /// `--inline-left`: models folded into the old side, or `all`.
    pub inline_left: Vec<String>,
    /// `--inline-right`: models folded into the new side, or `all`.
    pub inline_right: Vec<String>,
}

fn bad(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// The key `name` stands for in `pipeline`, or an error naming the flag. An ambiguous name lists
/// the models it could be.
fn lookup(pipeline: &Pipeline, name: &str, flag: &str) -> Result<String, CliError> {
    if name.trim().is_empty() {
        return Err(bad(format!("{flag} needs a model name")));
    }
    resolve_model(pipeline, name).map_err(|message| {
        let kind = if message.contains("ambiguous") {
            ErrorKind::BadArguments
        } else {
            ErrorKind::NotFound
        };
        CliError::new(kind, format!("{flag}: {message}"))
    })
}

/// A model whose SQL can be compared: a query with nothing masked.
fn comparable<'a>(pipeline: &'a Pipeline, key: &str) -> Result<&'a Model, CliError> {
    let model = &pipeline.models[key];
    if !model.kind.is_query() {
        return Err(bad(format!(
            "{key} is a {}, which has no query to compare",
            model.kind.as_str()
        )));
    }
    if unresolved(model) {
        return Err(bad(format!(
            "{key} uses expressions that cannot be resolved without compiling the project; give --compiled (the output of `dataform compile --json`)"
        )));
    }
    Ok(model)
}

fn unresolved(model: &Model) -> bool {
    !model.masked_expressions.is_empty()
        || model.sql.contains("__sqlx_token_")
        || model.sql.contains("${")
}

/// Every model `key` reads, directly or not (not `key` itself).
fn closure(pipeline: &Pipeline, key: &str) -> BTreeSet<String> {
    let upstream = pipeline.upstream();
    let mut seen = BTreeSet::new();
    let mut pending = vec![key.to_string()];
    while let Some(next) = pending.pop() {
        for parent in upstream.get(&next).into_iter().flatten() {
            if pipeline.models.contains_key(parent) && seen.insert(parent.clone()) {
                pending.push(parent.clone());
            }
        }
    }
    seen.remove(key);
    seen
}

/// Why folding `key` into a reader as a `WITH` table would not return what reading the stored
/// table does, or `None` when it would.
fn refusal(pipeline: &Pipeline, key: &str) -> Option<String> {
    let model = &pipeline.models[key];
    let reason = stored_rows_differ(model);
    if !reason.is_empty() {
        return Some(format!("{key} {reason}"));
    }
    if !FOLDABLE.contains(&model.kind) {
        return Some(format!(
            "{key} is a {}, and only tables and views can be inlined",
            model.kind.as_str()
        ));
    }
    if unresolved(model) {
        return Some(format!(
            "{key} uses expressions that cannot be resolved without compiling the project (give --compiled)"
        ));
    }
    if opaque(model) {
        return Some(format!("{key} could not be read as a plain query"));
    }
    let query = query_or_error(&model.sql).ok()?;
    let volatile = nondeterministic(&query);
    if !volatile.is_empty() {
        return Some(format!(
            "{key} does not return the same rows on every run ({volatile}), so a recomputed copy may differ from the stored table"
        ));
    }
    None
}

/// The SQL of `target` with the requested models folded in, and the models folded.
fn inlined(
    pipeline: &Pipeline,
    target: &str,
    requested: &[String],
    only_here: &BTreeSet<String>,
    flag: &str,
) -> Result<(String, Vec<String>), CliError> {
    let sql = pipeline.models[target].sql.clone();
    if requested.is_empty() {
        return Ok((sql, Vec::new()));
    }
    let reads = closure(pipeline, target);
    let mut members: BTreeSet<String> = BTreeSet::new();
    for name in requested {
        if name.trim().eq_ignore_ascii_case("all") {
            members.extend(only_here.iter().cloned());
            continue;
        }
        let key = lookup(pipeline, name, flag)?;
        if key == target {
            return Err(bad(format!("{flag}: {key} is the model being compared")));
        }
        if !reads.contains(&key) {
            return Err(bad(format!("{flag}: {target} does not read {key}")));
        }
        members.insert(key);
    }
    if members.is_empty() {
        return Ok((sql, Vec::new()));
    }
    for key in &members {
        if let Some(reason) = refusal(pipeline, key) {
            return Err(bad(format!("{flag}: cannot inline {reason}")));
        }
        let read_by_target_or_member = std::iter::once(target)
            .chain(members.iter().map(String::as_str))
            .any(|reader| {
                reader != key
                    && pipeline
                        .upstream()
                        .get(reader)
                        .is_some_and(|parents| parents.contains(key))
            });
        if !read_by_target_or_member {
            return Err(bad(format!(
                "{flag}: {key} is read only through models that are not inlined; inline them too"
            )));
        }
    }
    let ordered: Vec<String> = pipeline
        .topological_order()
        .iter()
        .filter(|k| members.contains(*k))
        .cloned()
        .collect();
    let folded = fold_sql(pipeline, &ordered, target)
        .map_err(|e| bad(format!("{flag}: cannot inline into {target}: {e}")))?;
    Ok((folded, ordered))
}

fn side_of(side: &Side, key: &str, sql: String, inlined: Vec<String>) -> ParitySide {
    ParitySide {
        model: key.to_string(),
        file: side.pipeline.models[key].path.clone(),
        sql,
        revision: side.source.revision.clone(),
        inlined,
    }
}

/// Resolve both sides of `selection`. The first is the old (legacy) side, the second the new.
pub(crate) fn resolve(
    selection: &ModelSelection,
    schema: Option<&SchemaFile>,
) -> Result<(ParitySide, ParitySide), CliError> {
    let by_revision = selection.base.is_some() || selection.head.is_some();
    let old_name = match (&selection.replaces, by_revision) {
        (Some(name), _) => name.as_str(),
        (None, true) => selection.model.as_str(),
        (None, false) => {
            return Err(bad(
                "--model needs --replaces (the model it replaces) or --base/--head (the same model in two states)",
            ));
        }
    };
    let project: &Path = selection.project.as_deref().unwrap_or(Path::new("."));
    let (base_spec, head_spec): (&Path, &Path) = if by_revision {
        (
            selection.base.as_deref().unwrap_or(project),
            selection.head.as_deref().unwrap_or(project),
        )
    } else {
        (project, project)
    };
    let anchors = Anchors::new(selection.repo.as_deref(), &[base_spec, head_spec]);
    let compiled = selection.compiled.as_deref();
    let left = load_side(base_spec, &anchors, schema, compiled)?;
    let right_loaded = if by_revision {
        Some(load_side(head_spec, &anchors, schema, compiled)?)
    } else {
        None
    };
    let right = right_loaded.as_ref().unwrap_or(&left);
    let (left_pipe, right_pipe) = (&left.pipeline, &right.pipeline);

    let left_key = lookup(left_pipe, old_name, "--replaces")?;
    let right_key = lookup(right_pipe, &selection.model, "--model")?;
    comparable(left_pipe, &left_key)?;
    comparable(right_pipe, &right_key)?;

    let left_reads = closure(left_pipe, &left_key);
    let right_reads = closure(right_pipe, &right_key);
    let only_left: BTreeSet<String> = left_reads
        .iter()
        .filter(|k| !right_reads.contains(*k) && **k != right_key)
        .cloned()
        .collect();
    let only_right: BTreeSet<String> = right_reads
        .iter()
        .filter(|k| !left_reads.contains(*k) && **k != left_key)
        .cloned()
        .collect();
    let (left_sql, left_inlined) = inlined(
        left_pipe,
        &left_key,
        &selection.inline_left,
        &only_left,
        "--inline-left",
    )?;
    let (right_sql, right_inlined) = inlined(
        right_pipe,
        &right_key,
        &selection.inline_right,
        &only_right,
        "--inline-right",
    )?;
    Ok((
        side_of(&left, &left_key, left_sql, left_inlined),
        side_of(right, &right_key, right_sql, right_inlined),
    ))
}
