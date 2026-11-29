//! The asset-index questions: `writers`, `readers`, `freshness`, `owner`, `where_defined` and
//! `references` ([`kumosql_assets::asset_index::Asker`]).
//!
//! They read the index file given with `--asset-index FILE` (opened read-only: no call can change
//! it), and then answer even when no project is loaded. Without a file they read an index built in
//! memory from the loaded project ([`crate::context::project_assets`]): its code only, so every
//! answer about reads and loads says no job history was given.
//!
//! Principals from job history are shown as the server was started with `--principals` (default
//! `redact`: people as stable pseudonyms with their domain, service accounts in full). A call's
//! `principals` argument can make one answer stricter, never looser.

use kumosql_assets::answer as assets;
use kumosql_assets::asset_index::{principals, Asker, AssetIndex};
use serde_json::{json, Value};

use crate::answer::{clip, Answer, Listing, ToolError};
use crate::json::J;
use crate::project::Project;
use crate::registry::{boolean, string, Args, Tool};

const TABLE: &str = "A table: table, dataset.table or project.dataset.table (any case).";
/// The next step when there is no index to read.
const START: &str = "Start the server with --asset-index FILE (built by kumosql assets ingest ...), or with a project folder.";

fn principals_arg() -> Value {
    json!({
        "type": "string",
        "enum": principals::MODES,
        "description": "How job-history principals are shown in this answer; it can only be stricter than the server's setting \
    (redact: people as pseudonyms with their domain, service accounts in full; hide: counts by project only).",
    })
}

type Ask = fn(&Asker<'_>, &Args) -> Result<assets::Answer, assets::ToolError>;

/// An answer of `kumosql-assets` as an answer of this server (same fields, counts and lists).
pub fn from_assets(answer: assets::Answer) -> Answer {
    let mut out = Answer::new(answer.summary);
    for (key, value) in answer.fields {
        out.field(&key, J::from(value));
    }
    for (key, value) in answer.counts {
        out.count(&key, J::from(value));
    }
    for (name, listing) in answer.lists {
        let items: Vec<J> = listing
            .items
            .into_iter()
            .map(|item| match (name.as_str(), &item) {
                // what, then why: the order every other answer uses
                ("unknown", Value::Object(map)) => crate::obj! {
                    "what" => J::from(map.get("what").cloned().unwrap_or(Value::Null)),
                    "reason" => J::from(map.get("reason").cloned().unwrap_or(Value::Null)),
                },
                _ => J::from(item),
            })
            .collect();
        let mut out_listing = Listing::new(items)
            .total(listing.total)
            .offset(listing.offset)
            .keep(listing.keep);
        if listing.primary {
            out_listing = out_listing.primary();
        }
        out.lists.insert(name, out_listing);
    }
    out
}

/// A refusal of `kumosql-assets` as a refusal of this server.
pub fn from_assets_error(error: assets::ToolError) -> ToolError {
    let mut out = ToolError::new(error.message);
    for (key, value) in error.extra {
        out = out.with(&key, J::from(value));
    }
    for step in error.next {
        out = out.with_next(step);
    }
    out
}

fn answer_from(
    index: &AssetIndex,
    server_mode: &str,
    args: &Args,
    ask: Ask,
) -> Result<Answer, ToolError> {
    let mode = principals::stricter(server_mode, args.str("principals"));
    let asker = Asker::new(index, &mode, None);
    ask(&asker, args)
        .map(from_assets)
        .map_err(from_assets_error)
}

fn with_project(p: &Project, args: &Args, ask: Ask) -> Result<Answer, ToolError> {
    let built = crate::context::project_assets(p);
    match &*built {
        Ok(index) => answer_from(index, p.inputs.principals(), args, ask),
        Err(problem) => Err(ToolError::new(clip(
            &format!("the asset index could not be built from the project: {problem}"),
            200,
        ))
        .with_next(START)),
    }
}

macro_rules! runners {
    ($run:ident, $assets:ident, $ask:ident) => {
        fn $run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
            with_project(p, args, $ask)
        }

        fn $assets(index: &AssetIndex, mode: &str, args: &Args) -> Result<Answer, ToolError> {
            answer_from(index, mode, args, $ask)
        }
    };
}

fn ask_writers(asker: &Asker<'_>, args: &Args) -> Result<assets::Answer, assets::ToolError> {
    asker.writers(args.str("table").unwrap_or_default(), args.offset())
}

fn ask_readers(asker: &Asker<'_>, args: &Args) -> Result<assets::Answer, assets::ToolError> {
    asker.readers(
        args.str("table").unwrap_or_default(),
        args.str("since"),
        args.flag("outside_project"),
        args.bool("code").unwrap_or(true),
        args.offset(),
    )
}

fn ask_freshness(asker: &Asker<'_>, args: &Args) -> Result<assets::Answer, assets::ToolError> {
    asker.freshness(args.str("table").unwrap_or_default())
}

fn ask_owner(asker: &Asker<'_>, args: &Args) -> Result<assets::Answer, assets::ToolError> {
    asker.owner(args.str("table").unwrap_or_default())
}

fn ask_where_defined(asker: &Asker<'_>, args: &Args) -> Result<assets::Answer, assets::ToolError> {
    asker.where_defined(
        args.str("column").unwrap_or_default(),
        args.str("table"),
        args.offset(),
    )
}

fn ask_references(asker: &Asker<'_>, args: &Args) -> Result<assets::Answer, assets::ToolError> {
    asker.references(
        args.str("name").unwrap_or_default(),
        args.str("kind"),
        args.bool("generated").unwrap_or(true),
        args.flag("exact"),
        args.offset(),
    )
}

runners!(writers_run, writers_assets, ask_writers);
runners!(readers_run, readers_assets, ask_readers);
runners!(freshness_run, freshness_assets, ask_freshness);
runners!(owner_run, owner_assets, ask_owner);
runners!(where_defined_run, where_defined_assets, ask_where_defined);
runners!(references_run, references_assets, ask_references);

/// The six questions, in `tools/list` order.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "writers",
            title: "What writes this table?",
            description: "The models, job files, boundary producers and job-history principals that write a table, each with its origin \
(declared, parsed, observed), first and last seen and a confidence, plus the files that define it and when they last changed in git. \
Lists the job history it could not see.",
            properties: vec![("table", string(TABLE)), ("principals", principals_arg())],
            required: &["table"],
            open_world: false,
            run: writers_run,
            assets: Some(writers_assets),
        },
        Tool {
            name: "readers",
            title: "Who reads this table?",
            description: "Principals and projects that read a table in job history (since a time; only those outside the table's own project \
with outside_project=true), and the models, job files, workbooks and dbt exposures that read it in code. Names each project whose job \
history is not in the index or not accessible, because a read is logged only in the project that runs it.",
            properties: vec![
                ("table", string(TABLE)),
                ("since", string("Only reads since then: 90d, 12w, 6m, 24h, or a date such as 2026-09-01.")),
                ("outside_project", boolean("Only readers that run outside the table's own project.")),
                ("code", boolean("Include readers in code (default true).")),
                ("principals", principals_arg()),
            ],
            required: &["table"],
            open_world: false,
            run: readers_run,
            assets: Some(readers_assets),
        },
        Tool {
            name: "freshness",
            title: "How fresh is this table?",
            description: "When a table was last loaded according to job history, the typical interval between loads, whether it is late, the \
last failed attempt and who loads it. A view answers with the loads of the tables it reads. Says which loads cannot be seen.",
            properties: vec![("table", string(TABLE)), ("principals", principals_arg())],
            required: &["table"],
            open_world: false,
            run: freshness_run,
            assets: Some(freshness_assets),
        },
        Tool {
            name: "owner",
            title: "Who owns this table?",
            description: "Declared owners (dbt meta.owner or group, a SQLX labels.owner or team, a job manifest, CODEOWNERS) first, then weaker \
signals: who writes it in job history and who last changed its file in git (names only).",
            properties: vec![("table", string(TABLE)), ("principals", principals_arg())],
            required: &["table"],
            open_world: false,
            run: owner_run,
            assets: Some(owner_assets),
        },
        Tool {
            name: "where_defined",
            title: "Where is this column defined?",
            description: "The tables that compute a column (with the columns it is built from), declare it (schema files, columns configs, docs) \
or pass it through unchanged. Give column as name or table.name.",
            properties: vec![
                ("column", string("A column name, or table.column to look in one table.")),
                ("table", string("Only this table (optional).")),
            ],
            required: &["column"],
            open_world: false,
            run: where_defined_run,
            assets: Some(where_defined_assets),
        },
        Tool {
            name: "references",
            title: "Where is this table named?",
            description: "Every place a table is named in the ingested code, docs, YAML and Markdown: Dataform and dbt refs and sources, \
hard-coded qualified names, config and YAML names, Markdown links, headings and inline code, file names and workbook data sources, with \
file, line and column; generated files are marked. exact=true adds character offsets and name parts (for a rename).",
            properties: vec![
                ("name", string("The table: table, dataset.table or project.dataset.table.")),
                (
                    "kind",
                    string("Only references of this kind (framework_ref, framework_source, qualified_name, partial_name, config_name, yaml_name, \
yaml_key, markdown_link, markdown_heading, markdown_code, file_name, workbook_relation)."),
                ),
                ("generated", boolean("Include generated files such as dbt's target/ (default true).")),
                ("exact", boolean("Add offset, length, name parts and the file's sha256 to each reference.")),
            ],
            required: &["name"],
            open_world: false,
            run: references_run,
            assets: Some(references_assets),
        },
    ]
}
