//! The tool registry: definitions for `tools/list`, argument checking and one bounded call.
//!
//! A tool is one [`Tool`] value whose `run` function takes the loaded [`Project`] and the checked
//! [`Args`] and returns an [`Answer`] (or a [`ToolError`] that refuses the question with a way
//! forward). The size bound, paging, argument checking and error answers live here, so a tool
//! only builds its answer. Every tool also takes `max_bytes` and `offset`.

use std::borrow::Cow;

use kumosql_pipeline::Pipeline;
use serde_json::{json, Map, Value};

use crate::answer::{
    bytes_wanted, clip, cursor, hard_cap, render_for, Answer, ToolError, DEFAULT_BYTES, MAX_BYTES,
    MIN_BYTES,
};
use crate::json::J;
use crate::project::Project;

pub type Run = fn(&Project, &Args) -> Result<Answer, ToolError>;

/// A tool mode answered entirely from the request, including when only part of a
/// required pair was supplied. Its input budget covers all the listed arguments.
struct Inline {
    inputs: &'static [&'static str],
    max_bytes: u64,
    run: fn(&Args) -> Result<Answer, ToolError>,
}

/// Count compact JSON bytes without allocating a serialized copy of the input.
struct RemainingBytes(u64);

impl std::io::Write for RemainingBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len() as u64)
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A question the asset index answers alone: the index, how principals are shown, the arguments.
pub type AssetRun =
    fn(&kumosql_assets::asset_index::AssetIndex, &str, &Args) -> Result<Answer, ToolError>;

/// One question the server answers.
#[derive(Clone)]
pub struct Tool {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// Argument name and JSON schema, in the order they are listed.
    pub properties: Vec<(&'static str, Value)>,
    pub required: &'static [&'static str],
    /// True for a tool that can reach BigQuery when asked to (it never does so by default).
    pub open_world: bool,
    pub run: Run,
    /// For the asset-index questions: the answer from an index file alone, so they answer with no
    /// project loaded when the server was started with `--asset-index FILE`.
    pub assets: Option<AssetRun>,
}

/// `{"type": "string", "description": ...}`.
pub fn string(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

pub fn integer(description: &str) -> Value {
    json!({"type": "integer", "description": description})
}

pub fn number(description: &str) -> Value {
    json!({"type": "number", "description": description})
}

pub fn boolean(description: &str) -> Value {
    json!({"type": "boolean", "description": description})
}

pub fn choice(values: &[&str], description: &str) -> Value {
    json!({"type": "string", "enum": values, "description": description})
}

pub fn strings(description: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": description})
}

fn common() -> Vec<(&'static str, Value)> {
    vec![
        (
            "max_bytes",
            integer(&format!(
                "Size bound of the answer in bytes (default {DEFAULT_BYTES}, from {MIN_BYTES} to {MAX_BYTES}). Raise it to see more of a cut list."
            )),
        ),
        ("offset", integer("Skip this many items of the answer's main list (paging).")),
        (
            "cursor",
            string("The `cursor` of a cut answer of this tool: asks for the next page (instead of `offset`)."),
        ),
    ]
}

impl Tool {
    fn inline(&self, arguments: &Map<String, Value>) -> Option<Inline> {
        use crate::tools::{join_profile, reconcile};
        let mode = match self.name {
            "reconcile_summary" => Inline {
                inputs: &["result"],
                max_bytes: reconcile::MAX_RESULT_BYTES,
                run: reconcile::inline_summary,
            },
            "join_profile" => Inline {
                inputs: &["left_rows", "right_rows"],
                max_bytes: join_profile::MAX_INLINE_BYTES,
                run: join_profile::inline_join,
            },
            _ => return None,
        };
        mode.inputs
            .iter()
            .any(|key| arguments.contains_key(*key))
            .then_some(mode)
    }

    /// The `tools/list` entry: read-only; closed-world unless the tool can reach BigQuery on request.
    pub fn definition(&self) -> Value {
        let mut properties = Map::new();
        for (name, schema) in self.properties.iter().chain(common().iter()) {
            properties.insert(name.to_string(), schema.clone());
        }
        json!({
            "name": self.name,
            "title": self.title,
            "description": format!(
                "{} Answer size: at most {MAX_BYTES} bytes (default {DEFAULT_BYTES}, `max_bytes` asks for less or more, from {MIN_BYTES}); a cut answer says `truncated: true` and gives a `cursor` for the next part, and cites files and action keys under `references`.",
                self.description
            ),
            "_meta": {"kumosql/response_bytes": {"default": DEFAULT_BYTES, "min": MIN_BYTES, "max": MAX_BYTES}},
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": self.required,
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": self.open_world,
            },
        })
    }

    /// The arguments, or a [`ToolError`] that names the mistake.
    pub fn check(&self, arguments: Option<&Value>) -> Result<Args, ToolError> {
        let empty = Map::new();
        let map = match arguments {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(map)) => map,
            Some(_) => return Err(ToolError::new("arguments must be an object")),
        };
        let all: Vec<(&'static str, Value)> =
            self.properties.iter().cloned().chain(common()).collect();
        for name in map.keys() {
            if !all.iter().any(|(n, _)| n == name) {
                let names: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
                return Err(
                    ToolError::new(format!("unknown argument {:?}", clip(name, 40)))
                        .with_next(format!("Arguments of {}: {}.", self.name, names.join(", "))),
                );
            }
        }
        for name in self.required {
            let missing = match map.get(*name) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                _ => false,
            };
            if missing {
                let description = all
                    .iter()
                    .find(|(n, _)| n == name)
                    .and_then(|(_, s)| s.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return Err(ToolError::new(format!("missing argument {name:?}"))
                    .with_next(format!("Pass {name}: {description}").trim().to_string()));
            }
        }
        for (name, value) in map {
            let spec = &all
                .iter()
                .find(|(n, _)| n == name)
                .expect("checked above")
                .1;
            let kind = spec.get("type").and_then(Value::as_str).unwrap_or("");
            let ok = match kind {
                "object" => value.is_object(),
                "string" => value.is_string(),
                "integer" => value.is_i64() || value.is_u64(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                "array" if spec["items"]["type"] == "object" => value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_object)),
                "array" => value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_string)),
                _ => true,
            };
            if !ok {
                let what = match kind {
                    "object" => "an object",
                    "string" => "a string",
                    "integer" => "an integer",
                    "number" => "a number",
                    "boolean" => "true or false",
                    "array" if spec["items"]["type"] == "object" => "a list of objects",
                    _ => "a list of strings",
                };
                return Err(ToolError::new(format!("argument {name:?} must be {what}")));
            }
            if let Some(allowed) = spec.get("enum").and_then(Value::as_array) {
                if !allowed.contains(value) {
                    let names: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
                    return Err(ToolError::new(format!(
                        "argument {name:?} must be one of: {}",
                        names.join(", ")
                    )));
                }
            }
        }
        // Enforce the combined limit before cloning the argument map.
        if let Some(mode) = self.inline(map) {
            let mut budget = RemainingBytes(mode.max_bytes);
            for value in mode.inputs.iter().filter_map(|name| map.get(*name)) {
                serde_json::to_writer(&mut budget, value).map_err(|_| {
                    ToolError::new(format!(
                        "inline input exceeds {} bytes of compact JSON",
                        mode.max_bytes
                    ))
                })?;
            }
        }
        let mut map = map.clone();
        if let Some(token) = map.get("cursor").and_then(Value::as_str) {
            if map.contains_key("offset") {
                return Err(ToolError::new("pass cursor or offset, not both"));
            }
            match cursor::decode(self.name, token) {
                Some(('o', offset)) => {
                    map.insert("offset".into(), json!(offset));
                }
                Some((_, bytes)) => {
                    let wanted = map.get("max_bytes").and_then(Value::as_u64).unwrap_or(0);
                    map.insert("max_bytes".into(), json!(wanted.max(bytes as u64)));
                }
                None => {
                    return Err(ToolError::new(format!(
                        "cursor is not one that {} gave",
                        self.name
                    ))
                    .with_next("Ask the question again without cursor."))
                }
            }
        }
        Ok(Args { map })
    }
}

/// Checked arguments of one call.
#[derive(Debug, Clone, Default)]
pub struct Args {
    pub map: Map<String, Value>,
}

impl Args {
    pub fn from_value(value: Value) -> Args {
        Args {
            map: value.as_object().cloned().unwrap_or_default(),
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.map.get(name).is_some_and(|v| !v.is_null())
    }

    /// A string argument; an empty or blank one counts as absent.
    pub fn str(&self, name: &str) -> Option<&str> {
        self.map
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn bool(&self, name: &str) -> Option<bool> {
        self.map.get(name).and_then(Value::as_bool)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.bool(name).unwrap_or(false)
    }

    pub fn int(&self, name: &str) -> Option<i64> {
        self.map.get(name).and_then(Value::as_i64)
    }

    pub fn num(&self, name: &str) -> Option<f64> {
        self.map.get(name).and_then(Value::as_f64)
    }

    pub fn strings(&self, name: &str) -> Option<Vec<String>> {
        self.map.get(name).and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
    }

    pub fn offset(&self) -> usize {
        self.int("offset").unwrap_or(0).max(0) as usize
    }

    pub fn max_bytes(&self) -> usize {
        bytes_wanted(self.int("max_bytes"))
    }
}

/// Run one tool call: the bounded answer, and whether it is an error. A panic inside a tool is
/// answered as an error that says where it was raised ([`crate::failure`]); the server keeps
/// running.
pub fn call(tool: &Tool, project: &Project, arguments: Option<&Value>) -> (J, bool) {
    if let Some(reply) = call_inline(tool, arguments) {
        return reply;
    }
    let log = project.ui_log();
    finish(tool, arguments, log.as_deref(), |args| {
        let mut answer = (tool.run)(project, args)?;
        cite_targets(project, args, &mut answer);
        restore_masked(project, &mut answer);
        Ok(answer)
    })
}

/// Run one checked tool call without touching `ui.log`, populating `references`, rendering with
/// the tool's cursor salt, capping to `max_bytes`, and isolating panics.
///
/// Returns `Err(Ok(tool_error))` when the tool itself refuses the request, or `Err(Err(place))`
/// when a panic is caught (where `place` is a crate-relative `file:line`).
pub fn run_bounded(
    tool: &Tool,
    project: &Project,
    args: &Args,
) -> Result<J, Result<ToolError, String>> {
    let max_bytes = args.max_bytes();
    let salt = tool.name;
    match crate::failure::guarded(|| {
        let mut answer = (tool.run)(project, args)?;
        cite_targets(project, args, &mut answer);
        restore_masked(project, &mut answer);
        Ok(render_for(&answer, max_bytes, salt))
    }) {
        Ok(Ok(body)) => Ok(hard_cap(body, max_bytes)),
        Ok(Err(error)) => Err(Ok(error)),
        Err(place) => Err(Err(place)),
    }
}

/// [`run_bounded`] for an asset-index question answered from an index file alone. `None` when the
/// tool needs a loaded project.
pub fn run_assets_bounded(
    tool: &Tool,
    index: &kumosql_assets::asset_index::AssetIndex,
    principals: &str,
    args: &Args,
) -> Option<Result<J, Result<ToolError, String>>> {
    let run = tool.assets?;
    let max_bytes = args.max_bytes();
    let answered = crate::failure::guarded(|| {
        run(index, principals, args).map(|answer| render_for(&answer, max_bytes, tool.name))
    });
    Some(match answered {
        Ok(Ok(body)) => Ok(hard_cap(body, max_bytes)),
        Ok(Err(error)) => Err(Ok(error)),
        Err(place) => Err(Err(place)),
    })
}

/// The tables the question named are always cited: their action key and project-relative file.
fn cite_targets(project: &Project, args: &Args, answer: &mut Answer) {
    for name in ["table", "left_table", "right_table"] {
        if let Some(key) = args.str(name).and_then(|t| project.resolve(t).0) {
            answer.reference(&key, project.file_of(&key));
        }
    }
}

/// Name masked Dataform expressions by their text, as the CLI does: an answer never shows the
/// placeholder that stands for one.
fn restore_masked(project: &Project, answer: &mut Answer) {
    fn text(pipeline: &Pipeline, value: &mut String) {
        if let Cow::Owned(restored) = pipeline.restore_masked_text(value) {
            *value = restored;
        }
    }
    fn walk(pipeline: &Pipeline, value: &mut J) {
        match value {
            J::Str(value) => text(pipeline, value),
            J::List(items) => items.iter_mut().for_each(|v| walk(pipeline, v)),
            J::Map(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(mut key, mut v)| {
                        text(pipeline, &mut key);
                        walk(pipeline, &mut v);
                        (key, v)
                    })
                    .collect();
            }
            J::Null | J::Bool(_) | J::Int(_) | J::UInt(_) | J::Float(_) => {}
        }
    }
    let pipeline = &project.pipeline;
    if pipeline.masked_names.is_empty() {
        return;
    }
    text(pipeline, &mut answer.summary);
    let values = answer.fields.values_mut().chain(answer.counts.values_mut());
    values.for_each(|v| walk(pipeline, v));
    for listing in answer.lists.values_mut() {
        listing.items.iter_mut().for_each(|v| walk(pipeline, v));
    }
}

/// Handle an explicit result before fetching a project or resolving its log path.
/// Even null and invalid results must stay on this path for argument checking.
pub(crate) fn call_inline(tool: &Tool, arguments: Option<&Value>) -> Option<(J, bool)> {
    let mode = tool.inline(arguments?.as_object()?)?;
    Some(finish(tool, arguments, None, mode.run))
}

/// [`call`] for an asset-index question answered from an index file alone (`--asset-index`).
pub fn call_assets(
    tool: &Tool,
    index: &kumosql_assets::asset_index::AssetIndex,
    principals: &str,
    arguments: Option<&Value>,
    log: Option<&std::path::Path>,
) -> (J, bool) {
    let Some(run) = tool.assets else {
        return (
            ToolError::new(format!("{} needs a loaded project", tool.name)).body(),
            true,
        );
    };
    finish(tool, arguments, log, |args| run(index, principals, args))
}

pub(crate) fn finish(
    tool: &Tool,
    arguments: Option<&Value>,
    log: Option<&std::path::Path>,
    run: impl FnOnce(&Args) -> Result<Answer, ToolError>,
) -> (J, bool) {
    let args = match tool.check(arguments) {
        Ok(args) => args,
        Err(error) => return (error.body(), true),
    };
    let max_bytes = args.max_bytes();
    let salt = tool.name;
    match crate::failure::guarded(|| run(&args).map(|answer| render_for(&answer, max_bytes, salt)))
    {
        Ok(Ok(body)) => (hard_cap(body, max_bytes), false),
        Ok(Err(error)) => (hard_cap(error.body(), max_bytes), true),
        Err(place) => (crate::failure::answer(tool.name, &place, log), true),
    }
}
