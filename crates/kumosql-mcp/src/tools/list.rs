//! `list_tables`: what is in this project, and which tables have this shape?
//!
//! One line per table, `name | kind | reads N (+n src) | read by N | depth N`, with filters and a
//! sort, so an agent no longer opens every file to count things. It reads only the loaded project,
//! and the same call always gives the same list. Assertions and output-less operations are left out
//! unless `kind` names them.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kumosql_pipeline::ModelKind;

use crate::answer::{clip, Answer, Listing, ToolError};
use crate::project::Project;
use crate::reasons::{posix, tail};
use crate::registry::{boolean, choice, integer, string, Args, Tool};

const SORTS: &[&str] = &["name", "readers", "reads", "depth"];
const TAGS_SHOWN: usize = 8;

pub fn tool() -> Tool {
    Tool {
        name: "list_tables",
        title: "List the tables of the project",
        description: "What is in this project, and which tables have this shape? One line per table, 'name | kind | reads N (+n src: sources) | \
read by N | depth N (models above it)', with counts, filters and a sort: the tables nobody reads (max_readers=0), the ones that read two \
or more models (min_reads=2), the deepest (sort=depth), everything under a folder, with a tag or with a word in the name. With no filter \
it is the overview. Reads only the loaded project.",
        properties: vec![
            ("kind", string("Only this kind: table, view, incremental, source, or one the answer lists (assertion and operations are listed only when asked for).")),
            ("tag", string("Only tables with this tag (any case).")),
            ("folder", string("Only models whose file path contains this text, such as 'definitions/alerts'.")),
            ("name_contains", string("Only tables whose name contains this text (any case).")),
            ("min_reads", integer("Only tables that read at least this many other models of the project (sources are not counted).")),
            ("max_reads", integer("Only tables that read at most this many other models.")),
            ("min_readers", integer("Only tables that at least this many models read.")),
            ("max_readers", integer("Only tables that at most this many models read; 0 lists the tables nothing reads.")),
            ("min_depth", integer("Only tables at least this many models above a source (0: reads no other model).")),
            ("count_only", boolean("Answer with the counts only, no lines (a few hundred bytes): for 'how many' questions. Default false.")),
            ("sort", choice(SORTS, "name (default), or readers, reads, depth: largest first, ties by name.")),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

#[derive(Debug, Clone)]
struct Row {
    key: String,
    kind: String,
    tags: Vec<String>,
    path: String,
    reads: usize,
    sources: usize,
    readers: usize,
    depth: usize,
    not_a_table: bool,
}

impl Row {
    fn name(&self) -> String {
        tail(&self.key, 2)
    }

    fn line(&self) -> String {
        let sources = if self.sources > 0 {
            format!("+{}src", self.sources)
        } else {
            String::new()
        };
        format!(
            "{} | {} | reads {}{sources} | read by {} | depth {}",
            self.name(),
            self.kind,
            self.reads,
            self.readers,
            self.depth
        )
    }
}

fn depths(p: &Project) -> HashMap<String, usize> {
    let upstream = p.pipeline.upstream();
    let models: BTreeSet<&String> = p.pipeline.models.keys().collect();
    let mut depth: HashMap<String, usize> = HashMap::new();
    fn visit(
        key: &str,
        upstream: &BTreeMap<String, BTreeSet<String>>,
        models: &BTreeSet<&String>,
        depth: &mut HashMap<String, usize>,
        stack: &mut BTreeSet<String>,
    ) -> usize {
        if let Some(d) = depth.get(key) {
            return *d;
        }
        if !stack.insert(key.to_string()) {
            return 0; // a cycle is a project error reported elsewhere; do not loop
        }
        let value = upstream
            .get(key)
            .map(|parents| {
                parents
                    .iter()
                    .filter(|p| models.contains(p))
                    .map(|p| visit(p, upstream, models, depth, stack) + 1)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        stack.remove(key);
        depth.insert(key.to_string(), value);
        value
    }
    let mut stack = BTreeSet::new();
    for key in &models {
        visit(key, upstream, &models, &mut depth, &mut stack);
    }
    depth
}

fn rows(p: &Project) -> Vec<Row> {
    let depth = depths(p);
    let upstream = p.pipeline.upstream();
    let mut out = Vec::new();
    for key in p.pipeline.models.keys().chain(p.pipeline.sources.keys()) {
        let model = p.pipeline.models.get(key);
        let parents: Vec<&String> = match model {
            Some(_) => upstream
                .get(key)
                .map(|s| s.iter().collect())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        out.push(Row {
            key: key.clone(),
            kind: model
                .map(|m| m.kind.as_str().to_string())
                .unwrap_or_else(|| "source".into()),
            tags: model.map(|m| m.tags.clone()).unwrap_or_default(),
            path: model
                .and_then(|m| m.path.as_deref())
                .map(posix)
                .unwrap_or_default(),
            reads: parents.iter().filter(|parent| p.is_model(parent)).count(),
            sources: parents.iter().filter(|parent| !p.is_model(parent)).count(),
            readers: p.readers(key).len(),
            depth: depth.get(key).copied().unwrap_or(0),
            not_a_table: model.is_some_and(|m| {
                m.kind == ModelKind::Assertion || (m.kind == ModelKind::Operations && !m.has_output)
            }),
        });
    }
    out
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let all = p.memo("list_tables_rows", || rows(p));
    let kind = args
        .str("kind")
        .map(|k| k.trim().to_lowercase())
        .unwrap_or_default();
    let tag = args
        .str("tag")
        .map(|t| t.trim().to_lowercase())
        .unwrap_or_default();
    let folder = args
        .str("folder")
        .map(|f| posix(f.trim()).to_lowercase())
        .unwrap_or_default();
    let word = args
        .str("name_contains")
        .map(|w| w.trim().to_lowercase())
        .unwrap_or_default();
    let limit = |name: &str| args.int(name).map(|v| v.max(0) as usize);
    let (min_reads, max_reads, min_readers, max_readers, min_depth) = (
        limit("min_reads"),
        limit("max_reads"),
        limit("min_readers"),
        limit("max_readers"),
        limit("min_depth"),
    );
    let sort = args.str("sort").unwrap_or("name");
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for row in all.iter().filter(|r| !r.not_a_table) {
        *kinds.entry(row.kind.clone()).or_default() += 1;
    }
    if !kind.is_empty() && !all.iter().any(|r| r.kind.to_lowercase() == kind) {
        let names: BTreeSet<&String> = all.iter().map(|r| &r.kind).collect();
        return Err(ToolError::new(format!(
            "no table of kind {:?} in this project",
            clip(&kind, 40)
        ))
        .with_next(format!(
            "Kinds here: {}.",
            names.into_iter().cloned().collect::<Vec<_>>().join(", ")
        )));
    }
    let keep = |row: &Row| {
        if !kind.is_empty() {
            if row.kind.to_lowercase() != kind {
                return false;
            }
        } else if row.not_a_table {
            return false;
        }
        if !tag.is_empty() && !row.tags.iter().any(|t| t.to_lowercase() == tag) {
            return false;
        }
        if !folder.is_empty() && !row.path.to_lowercase().contains(&folder) {
            return false;
        }
        if !word.is_empty() && !row.name().to_lowercase().contains(&word) {
            return false;
        }
        min_reads.map_or(true, |m| row.reads >= m)
            && max_reads.map_or(true, |m| row.reads <= m)
            && min_readers.map_or(true, |m| row.readers >= m)
            && max_readers.map_or(true, |m| row.readers <= m)
            && min_depth.map_or(true, |m| row.depth >= m)
    };
    let mut matched: Vec<&Row> = all.iter().filter(|r| keep(r)).collect();
    match sort {
        "readers" => matched.sort_by(|a, b| {
            b.readers
                .cmp(&a.readers)
                .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        }),
        "reads" => matched.sort_by(|a, b| {
            b.reads
                .cmp(&a.reads)
                .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        }),
        "depth" => matched.sort_by(|a, b| {
            b.depth
                .cmp(&a.depth)
                .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        }),
        _ => matched.sort_by_key(|a| (a.name().to_lowercase(), a.key.clone())),
    }
    let offset = args.offset();
    let filtered = !kind.is_empty()
        || !tag.is_empty()
        || !folder.is_empty()
        || !word.is_empty()
        || [min_reads, max_reads, min_readers, max_readers, min_depth]
            .iter()
            .any(Option::is_some);
    let sources = kinds.get("source").copied().unwrap_or(0);
    let models: usize = kinds
        .iter()
        .filter(|(k, _)| *k != "source")
        .map(|(_, n)| n)
        .sum();
    let unread = all
        .iter()
        .filter(|r| r.kind != "source" && r.readers == 0 && !r.not_a_table)
        .count();
    let mut answer = Answer::new("");
    answer.count("matches", matched.len());
    answer.count("models", models);
    answer.count("sources", sources);
    answer.count("unread_models", unread);
    if matched.len() == models + sources {
        let mut ordered: Vec<(&String, &usize)> = kinds.iter().collect();
        ordered.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let mut by_kind = crate::json::J::map();
        for (k, n) in ordered {
            by_kind.insert(k, *n);
        }
        answer.count("by_kind", by_kind);
    }
    if !filtered {
        let mut tags: BTreeMap<String, usize> = BTreeMap::new();
        for row in &matched {
            for t in &row.tags {
                *tags.entry(t.clone()).or_default() += 1;
            }
        }
        if !tags.is_empty() {
            let mut ordered: Vec<(String, usize)> = tags.into_iter().collect();
            ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            answer.field(
                "tags",
                ordered
                    .into_iter()
                    .take(TAGS_SHOWN)
                    .map(|(t, n)| format!("{t} {n}"))
                    .collect::<Vec<_>>(),
            );
        }
    }
    let count_only = args.flag("count_only");
    if !count_only {
        let lines: Vec<String> = matched.iter().map(|r| r.line()).collect();
        answer.list("tables", Listing::page(&lines, offset, 200).primary());
    }
    let sort_note = if sort == "name" {
        String::new()
    } else {
        format!(", largest {sort} first")
    };
    answer.summary = if filtered {
        format!(
            "{} of {} tables match{sort_note}.",
            matched.len(),
            models + sources
        )
    } else {
        format!(
            "{models} models and {sources} source{}; {unread} models nothing reads{sort_note}.",
            if sources == 1 { "" } else { "s" }
        )
    };
    if matched.is_empty() {
        answer.next("Loosen a filter; with none, list_tables is the whole overview.");
        return Ok(answer);
    }
    if count_only {
        answer.next("Leave count_only out to see the lines.");
        return Ok(answer);
    }
    answer.next(format!(
        "describe_table table={} says what a table is; impact table=... says what breaks if it changes.",
        matched[0].name()
    ));
    if !filtered {
        answer.next("Narrow it: max_readers=0 (nothing reads them), min_reads=2, sort=depth, folder=..., tag=...");
    }
    Ok(answer)
}
