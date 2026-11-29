//! Commands over a Dataform project's own files: `sqlx-config` (read and edit the `config {}`
//! blocks, previews unless `--apply`), `check-malloy` (a Malloy model against the grain and
//! profile evidence KumoSQL holds) and `definition-conflicts` (one business term defined several
//! ways). All offline; only `sqlx-config edit --apply` writes project files.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, Subcommand};
use kumosql_pipeline::sqlx_config::{self, CommandError, EditPlan, Written};
use serde_json::{json, Value};

use crate::common::{
    data_dir, emit, emit_json, fail, json_text, Failure, Outcome, ERROR, GATE, OK,
};

// ---------------------------------------------------------------------------------- sqlx-config

#[derive(Args, Debug)]
#[command(after_help = "\
Examples:
  kumosql sqlx-config show PROJECT 'labels.team, tags where type in (table, view)'
  kumosql sqlx-config edit PROJECT 'labels.team = \"finance\" where type in (table, view)'
  kumosql sqlx-config edit PROJECT 'tags += \"finance\"' --plan plan.json   (preview, saves a plan)
  kumosql sqlx-config edit PROJECT --apply --plan plan.json              (writes the plan)

labels.KEY means bigquery.labels.KEY. Assertion files are never edited unless the where clause
names the type (where type in (assertion)). Exit 0 done, 2 a usage error, 3 a file was refused.")]
pub struct SqlxConfigArgs {
    #[command(subcommand)]
    pub command: SqlxConfigCommand,
}

#[derive(Args, Debug, Clone)]
pub struct SqlxCommon {
    /// The Dataform project folder (its definitions/ folder is read).
    pub project: PathBuf,
    /// The command, in one quoted argument.
    pub selector: Option<String>,
    /// Read the command from FILE ('-' for standard input) instead, so no shell can change its quotes.
    #[arg(long, value_name = "FILE")]
    pub command_file: Option<String>,
    /// Only files whose path from the project folder matches GLOB (** crosses folders; repeatable).
    #[arg(long, value_name = "GLOB")]
    pub files: Vec<String>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum SqlxConfigCommand {
    /// Print the files a where clause selects, with the values of the paths named before it (default: type, name, tags, labels). Only prints.
    Show {
        #[command(flatten)]
        common: SqlxCommon,
        /// Print at most this many files (0 for all).
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Plan an edit on every .sqlx file the command selects and print a diff and a summary; only --apply writes (atomically, each file re-read and checked).
    Edit {
        #[command(flatten)]
        common: SqlxCommon,
        /// Without --apply: save the plan here; with --apply: write the changes this saved plan lists.
        #[arg(long, value_name = "FILE")]
        plan: Option<PathBuf>,
        /// Write the changes into the project's files.
        #[arg(long)]
        apply: bool,
        /// One line per changed file instead of the full diff.
        #[arg(long)]
        stat: bool,
        /// Lines of context in the diff.
        #[arg(long, default_value_t = 3)]
        context: usize,
    },
}

fn read_command(common: &SqlxCommon) -> Result<Option<String>, Failure> {
    let Some(file) = &common.command_file else {
        return Ok(common.selector.clone());
    };
    let text = if file == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| fail(format!("sqlx-config: cannot read standard input: {e}")))?;
        text
    } else {
        std::fs::read_to_string(file)
            .map_err(|e| fail(format!("sqlx-config: cannot read {file}: {e}")))?
    };
    Ok(Some(text.trim_start_matches('\u{feff}').to_string()))
}

fn command_error(text: &str, error: &CommandError) -> u8 {
    eprintln!("sqlx-config: {}", error.message);
    if !text.is_empty() && !text.contains('\n') {
        let at = text
            .get(..error.position.min(text.len()))
            .map_or(0, |s| s.chars().count());
        eprintln!("  {text}\n  {}^", " ".repeat(at));
    }
    ERROR
}

fn project_root(project: &Path) -> Result<PathBuf, Failure> {
    if !project.is_dir() {
        return Err(fail(format!(
            "sqlx-config: {} is not a folder",
            project.display()
        )));
    }
    Ok(project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf()))
}

fn written_json(items: &[Written]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|w| json!({"path": w.path, "ok": w.ok, "reason": w.reason}))
            .collect(),
    )
}

fn summary_lines(plan: &EditPlan, written: Option<&[Written]>) -> Vec<String> {
    let s = plan.summary();
    let n = |key: &str| s[key].as_u64().unwrap_or(0);
    let place = if plan.root.join("definitions").is_dir() {
        "definitions/"
    } else {
        "the project folder"
    };
    let globs = if plan.globs.is_empty() {
        String::new()
    } else {
        format!(", matching {}", plan.globs.join(", "))
    };
    let mut lines = vec![
        format!("command: {}", plan.command.text),
        format!("  files read          {:>6}  (.sqlx under {place}{globs})", n("files")),
        format!("  matched             {:>6}", n("matched")),
        format!("  changed             {:>6}", n("changed")),
        format!(
            "  already as asked    {:>6}  (no-op: left byte-identical)",
            n("unchanged")
        ),
        format!("  skipped: assertion  {:>6}  (assertion files are edited only when the where clause names type assertion)", n("skipped_assertion")),
    ];
    if n("skipped_labels_type") > 0 {
        lines.push(format!(
            "  skipped: no labels  {:>6}  (labels apply to {} only)",
            n("skipped_labels_type"),
            sqlx_config::LABEL_TYPES.join(", ")
        ));
    }
    lines.push(format!("  refused             {:>6}", n("refused")));
    let refused = plan.refused();
    for result in refused.iter().take(50) {
        lines.push(format!("    {}: {}", result.path, result.reason));
    }
    if refused.len() > 50 {
        lines.push(format!(
            "    ... {} more (see --json or the plan file)",
            refused.len() - 50
        ));
    }
    if n("inline_assertions_kept") > 0 {
        lines.push(format!(
            "  inline assertions blocks in changed files left as they were: {}",
            n("inline_assertions_kept")
        ));
    }
    for problem in &plan.problems {
        lines.push(format!("  not read: {problem}"));
    }
    if let Some(written) = written {
        lines.push(format!(
            "  written             {:>6}",
            written.iter().filter(|w| w.ok).count()
        ));
        for failure in written.iter().filter(|w| !w.ok) {
            lines.push(format!(
                "    NOT WRITTEN {}: {}",
                failure.path, failure.reason
            ));
        }
    }
    lines
}

pub fn sqlx_config_cmd(args: &SqlxConfigArgs) -> Outcome {
    match &args.command {
        SqlxConfigCommand::Show { common, limit } => sqlx_show(common, *limit),
        SqlxConfigCommand::Edit {
            common,
            plan,
            apply,
            stat,
            context,
        } => sqlx_edit(common, plan.as_deref(), *apply, *stat, *context),
    }
}

fn sqlx_show(common: &SqlxCommon, limit: usize) -> Outcome {
    let text = read_command(common)?.unwrap_or_default();
    let root = project_root(&common.project)?;
    let command = match sqlx_config::parse_command(&text, true) {
        Ok(c) => c,
        Err(e) => return Ok(command_error(&text, &e)),
    };
    let (rows, read, problems) = sqlx_config::show_project(&root, &command, &common.files);
    if common.json {
        let rows: Vec<Value> = rows
            .iter()
            .map(|r| {
                json!({"path": r.path, "action_type": r.action_type,
                       "values": r.values.iter().map(|(n, v)| json!([n, v])).collect::<Vec<_>>(),
                       "status": r.status, "reason": r.reason})
            })
            .collect();
        emit_json(
            &json!({"files_read": read, "rows": rows, "not_read": problems}),
            None,
        )?;
        return Ok(OK);
    }
    let limit = if limit > 0 { limit } else { rows.len() };
    let mut out = String::new();
    for row in rows.iter().take(limit) {
        if row.status != "matched" {
            out.push_str(&format!("{}  {}: {}\n", row.path, row.status, row.reason));
            continue;
        }
        let values: Vec<String> = row.values.iter().map(|(n, v)| format!("{n}={v}")).collect();
        out.push_str(&format!("{}  {}\n", row.path, values.join("  ")));
    }
    if rows.len() > limit {
        out.push_str(&format!(
            "... {} more (--limit 0 prints all)\n",
            rows.len() - limit
        ));
    }
    let unknown = rows.iter().filter(|r| r.status != "matched").count();
    out.push_str(&format!(
        "{} of {read} files selected",
        rows.len() - unknown
    ));
    if unknown > 0 {
        out.push_str(&format!(", {unknown} undecided or unreadable"));
    }
    for problem in &problems {
        out.push_str(&format!("\nnot read: {problem}"));
    }
    out.push('\n');
    emit(&out, None)?;
    Ok(OK)
}

fn sqlx_edit(
    common: &SqlxCommon,
    plan_file: Option<&Path>,
    apply: bool,
    stat: bool,
    context: usize,
) -> Outcome {
    let text = read_command(common)?;
    let root = project_root(&common.project)?;
    if let (true, Some(plan_file)) = (apply, plan_file) {
        let saved =
            sqlx_config::load_plan(plan_file).map_err(|e| fail(format!("sqlx-config: {e}")))?;
        let planned = saved.get("project").and_then(Value::as_str).unwrap_or("");
        let planned_root = Path::new(planned)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(planned));
        if planned_root != root {
            return Err(fail(format!(
                "sqlx-config: the plan was made for {planned}, not {}",
                root.display()
            )));
        }
        let command_text = saved.get("command").and_then(Value::as_str).unwrap_or("");
        if let Some(text) = &text {
            if text.trim() != command_text {
                return Err(fail(
                    "sqlx-config: the command differs from the plan's; leave it out to apply the plan",
                ));
            }
        }
        let (written, _) = match sqlx_config::apply_saved_plan(&root, &saved) {
            Ok(done) => done,
            Err(e) => return Ok(command_error(command_text, &e)),
        };
        if common.json {
            emit_json(&json!({"applied": written_json(&written)}), None)?;
        } else {
            let mut out = format!("applied the plan {}: {command_text}\n", plan_file.display());
            for item in &written {
                if item.ok {
                    out.push_str(&format!("  written     {}\n", item.path));
                } else {
                    out.push_str(&format!("  NOT WRITTEN {}: {}\n", item.path, item.reason));
                }
            }
            out.push_str(&format!(
                "  {} of {} planned files written\n",
                written.iter().filter(|w| w.ok).count(),
                written.len()
            ));
            emit(&out, None)?;
        }
        return Ok(if written.iter().all(|w| w.ok) {
            OK
        } else {
            GATE
        });
    }
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Err(fail(
            "sqlx-config: give the command (for example 'labels.team = \"finance\" where type in (table, view)')",
        ));
    };
    let command = match sqlx_config::parse_command(&text, false) {
        Ok(c) => c,
        Err(e) => return Ok(command_error(&text, &e)),
    };
    let plan = sqlx_config::plan_edit(&root, &command, &common.files, context);
    let written = apply.then(|| sqlx_config::apply_plan(&plan));
    if let Some(path) = plan_file {
        emit(&json_text(&plan.to_json()), Some(path)).map_err(|e| {
            fail(format!(
                "sqlx-config: the plan could not be saved in {} ({})",
                path.display(),
                e.message
            ))
        })?;
    }
    if common.json {
        let mut out = plan.to_json();
        if let Some(written) = &written {
            out["applied"] = written_json(written);
        }
        emit_json(&out, None)?;
    } else {
        let mut out = String::new();
        for result in plan.changed() {
            if stat {
                let added = result
                    .diff
                    .lines()
                    .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                    .count();
                let removed = result
                    .diff
                    .lines()
                    .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                    .count();
                out.push_str(&format!(
                    "{}  +{added} -{removed}  {}\n",
                    result.path,
                    result.notes.join("; ")
                ));
            } else {
                out.push_str(&result.diff);
                if !result.diff.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        out.push_str(&summary_lines(&plan, written.as_deref()).join("\n"));
        out.push('\n');
        if written.is_none() {
            match plan_file {
                Some(path) => out.push_str(&format!(
                    "PREVIEW: nothing was written. The plan is saved; to write exactly it: kumosql sqlx-config edit {} --apply --plan {}\n",
                    common.project.display(),
                    path.display()
                )),
                None => out.push_str(
                    "PREVIEW: nothing was written. Add --apply to write, or --plan FILE to save this plan first.\n",
                ),
            }
        }
        emit(&out, None)?;
    }
    let failed = written.as_ref().is_some_and(|w| !w.iter().all(|x| x.ok));
    Ok(if !plan.refused().is_empty() || failed {
        GATE
    } else {
        OK
    })
}

// ---------------------------------------------------------------------------------- shared

/// The project as the agent server loads it: a Dataform folder, a folder of `.sql` files or a
/// compiled graph, with the optional source schema, column attributes and Markdown docs.
fn load_project(
    project: &Path,
    source_schema: Option<&Path>,
    column_attributes: Option<&Path>,
    docs: &[PathBuf],
) -> Result<kumosql_pipeline::Pipeline, String> {
    if !project.exists() {
        return Err(format!("no such project: {}", project.display()));
    }
    let options = kumosql_mcp::Options {
        source: Some(kumosql_mcp::Source::from_path(project)),
        source_schema: source_schema.map(Path::to_path_buf),
        column_attributes: column_attributes.map(Path::to_path_buf),
        ..kumosql_mcp::Options::default()
    };
    kumosql_mcp::index::load(&options, docs)
}

fn project_folder_of(project: &Path) -> PathBuf {
    if project.is_file() {
        project.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        project.to_path_buf()
    }
}

// ---------------------------------------------------------------------------------- check-malloy

#[derive(Args, Debug)]
pub struct CheckMalloyArgs {
    /// A .malloy file or a folder of .malloy files.
    pub path: PathBuf,
    /// Dataform project folder, folder of .sql files, or compiled graph JSON whose grain and columns are the evidence.
    #[arg(long, value_name = "DIR")]
    pub project: Option<PathBuf>,
    /// With --project: JSON mapping of source tables to columns, e.g. {"p.d.t": {"id": "INT64"}}.
    #[arg(long, value_name = "FILE", requires = "project")]
    pub source_schema: Option<PathBuf>,
    /// Column lists of the warehouse tables (INFORMATION_SCHEMA.COLUMNS shape, CSV or JSON lines).
    #[arg(long, value_name = "FILE")]
    pub schema_snapshot: Option<PathBuf>,
    /// Folder of saved data profiles and join profiles (default: data-profiles in the KumoSQL data folder).
    #[arg(long, value_name = "DIR")]
    pub profiles: Option<PathBuf>,
    /// Declare the grain of a table (repeatable); shown as declared, never derived.
    #[arg(long = "assume-grain", value_name = "TABLE=COLUMN[,COLUMN]")]
    pub assume_grain: Vec<String>,
    /// With --project: folder of Markdown docs whose 'Primary key:' lines state a table's grain (repeatable).
    #[arg(long, value_name = "DIR", requires = "project")]
    pub docs: Vec<PathBuf>,
    /// With --project: declared column facts; a declared scale marks a ratio column.
    #[arg(long, value_name = "FILE", requires = "project")]
    pub column_attributes: Option<PathBuf>,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

/// The saved key measurements (data profiles and join profiles) of a profiles folder.
fn key_observations(dir: &Path) -> Vec<kumosql_analysis::data_profile::KeyObservation> {
    use kumosql_analysis::data_profile;
    let mut observations = Vec::new();
    for row in data_profile::list_profiles(dir) {
        if let Some(name) = row["name"].as_str() {
            if let Ok(profile) = data_profile::load_profile(name, dir) {
                observations.extend(data_profile::observations_from_profile(&profile, name));
            }
        }
    }
    for record in data_profile::load_joins(dir) {
        observations.extend(data_profile::observations_from_join(&record));
    }
    observations
}

/// The grain the project shows or states for table `key`, with where it comes from in words;
/// never a Malloy key.
fn grain_of(p: &kumosql_mcp::Project, key: &str) -> Option<(Vec<String>, String)> {
    let keys_text = |keys: &[String]| {
        if keys.is_empty() {
            "a single row".to_string()
        } else {
            keys.join(", ")
        }
    };
    if p.is_model(key) {
        let profile = p.profiles().get(key)?;
        let grain = &profile.grain;
        if !grain.known() {
            return None;
        }
        let name = kumosql_mcp::reasons::bare(key);
        let keys = keys_text(&grain.keys);
        let origin = if grain.status == kumosql_analysis::table_profile::GrainStatus::Derived {
            format!("the query of model {name}, whose grain is ({keys})")
        } else {
            format!(
                "{} ({keys})",
                p.grain_origin(key, grain)
                    .unwrap_or_else(|| "a declared grain".into())
            )
        };
        return Some((grain.keys.clone(), origin));
    }
    let claim = p.grain_claim(key)?;
    Some((
        claim.keys.clone(),
        format!("{} ({})", claim.origin, keys_text(&claim.keys)),
    ))
}

pub fn check_malloy(args: &CheckMalloyArgs) -> Outcome {
    use kumosql_pipeline::malloy_check::{
        check, import_loader, read_files, Evidence, ImportLoader, KeyMeasurement,
    };
    let assumed = kumosql_mcp::parse_assumed_grain(&args.assume_grain)
        .map_err(|e| fail(format!("--assume-grain: {e}")))?;
    let files = read_files(&args.path).map_err(|e| fail(format!("check-malloy: {e}")))?;
    let snapshot = match &args.schema_snapshot {
        Some(path) => Some(
            kumosql_types::load_schema_snapshot(path, None)
                .map_err(|e| fail(format!("check-malloy: --schema-snapshot: {e}")))?,
        ),
        None => None,
    };
    let profiles_dir = args
        .profiles
        .clone()
        .unwrap_or_else(kumosql_mcp::default_profiles_dir);
    let project = match &args.project {
        Some(path) => {
            let pipeline = load_project(
                path,
                args.source_schema.as_deref(),
                args.column_attributes.as_deref(),
                &args.docs,
            )
            .map_err(|e| fail(format!("check-malloy: --project: {e}")))?;
            let settings = kumosql_mcp::Settings {
                root: Some(project_folder_of(path)),
                profiles_dir: profiles_dir.clone(),
                assume_grain: assumed.clone(),
                schema_snapshot: None,
                docs: args.docs.clone(),
                malloy: Vec::new(),
                warehouse: None,
                duckdb_cli: None,
            };
            Some(kumosql_mcp::Project::new(pipeline, Arc::new(settings)))
        }
        None => None,
    };
    let observations = key_observations(&profiles_dir);
    let ratio = project.as_ref().map(kumosql_mcp::context::ratio_context);
    let measured = |names: &[String], columns: &[String]| {
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let columns: Vec<&str> = columns.iter().map(String::as_str).collect();
        let (kind, found) = kumosql_analysis::data_profile::lookup(&observations, &names, &columns);
        let o = found?;
        Some(KeyMeasurement {
            kind,
            source: if o.source == "join_profile" {
                "join_profile".into()
            } else {
                "data_profile".into()
            },
            generated_at: o.generated_at.clone(),
            columns: o.columns.clone(),
            rows: o.rows,
            counts: o.counts(),
            null_rows: o.null_rows,
        })
    };
    let mut evidence = Evidence {
        pipeline: project.as_ref().map(|p| &p.pipeline),
        project_label: args
            .project
            .as_ref()
            .map(|p| project_folder_of(p).display().to_string()),
        snapshot: snapshot.as_ref(),
        measured: Some(Box::new(measured)),
        measurements: observations.len(),
        ratio_context: ratio
            .as_ref()
            .map(|r| r as &dyn kumosql_types::ratio_check::RatioContext),
        surface: "cli".into(),
        ..Evidence::default()
    };
    match &project {
        Some(p) => evidence.grain = Some(Box::new(move |key: &str| grain_of(p, key))),
        None => evidence.assumed = assumed.into_iter().collect(),
    }
    let base = if args.path.is_dir() {
        args.path.clone()
    } else {
        args.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    };
    let loader = import_loader(&base);
    let loader: ImportLoader<'_> = &loader;
    let report = check(&files, &evidence, Some(loader));
    if args.json {
        emit_json(&report.to_json(), None)?;
    } else {
        let text = report.to_text();
        emit(
            &if text.ends_with('\n') {
                text
            } else {
                format!("{text}\n")
            },
            None,
        )?;
    }
    Ok(if report.contradicted() { GATE } else { OK })
}

// ---------------------------------------------------------------------------------- definition-conflicts

#[derive(Args, Debug)]
pub struct DefinitionConflictsArgs {
    /// Dataform project folder, folder of .sql files or compiled graph JSON.
    #[arg(long, value_name = "DIR")]
    pub project: PathBuf,
    /// Folder of .malloy files whose dimensions and measures are definitions too (repeatable).
    #[arg(long, value_name = "DIR")]
    pub malloy: Vec<PathBuf>,
    /// JSON object of source table columns, as for pipeline-report.
    #[arg(long, value_name = "FILE")]
    pub source_schema: Option<PathBuf>,
    /// JSON list of saved equivalence entries to show on conflicts (default: the data folder's).
    #[arg(long, value_name = "FILE")]
    pub equivalences: Option<PathBuf>,
    /// Also compare key-like and housekeeping names (id, *_id, created_at, _loaded_at...).
    #[arg(long)]
    pub include_keys: bool,
    /// Group simple variants of a name: revenue_usd, total_revenue and revenue are one term.
    #[arg(long)]
    pub variants: bool,
    /// Only this term, with every definition even when they agree (repeatable).
    #[arg(long, value_name = "NAME")]
    pub term: Vec<String>,
    /// Conflicts shown in the text listing (--json lists all).
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

/// A JSON value as text: a string without its quotes.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("{n} {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

fn conflicts_text(report: &kumosql_pipeline::definition_conflicts::Report, limit: usize) -> String {
    use kumosql_pipeline::definition_conflicts::{entry_line, short, DEFINITIONS_SHOWN};
    let counts = report.counts();
    let n = |k: &str| counts[k].as_u64().unwrap_or(0) as usize;
    let s = |k: &str| if n(k) == 1 { "" } else { "s" };
    let mut lines = vec![format!(
        "{} term{} with several definitions ({} computed, {} pass-through), of {} name{} used in more than one table; {} key-like name{} skipped.",
        n("conflicts"), s("conflicts"), n("computed"), n("passthrough"),
        n("terms_in_several_tables"), s("terms_in_several_tables"),
        n("key_like_skipped"), s("key_like_skipped")
    )];
    let conflicts = report.conflicts();
    for (number, term) in conflicts.iter().take(limit).enumerate() {
        lines.push(String::new());
        lines.push(format!(
            "{}. {}: {} definitions in {} tables ({})",
            number + 1,
            term.term,
            term.definitions.len(),
            term.tables(),
            term.tier().unwrap_or("")
        ));
        for entry in term.definitions.iter().take(DEFINITIONS_SHOWN) {
            lines.push(format!("   {}", entry_line(entry, 8, 120)));
        }
        if term.definitions.len() > DEFINITIONS_SHOWN {
            lines.push(format!(
                "   ... {} more definitions (--json lists them all)",
                term.definitions.len() - DEFINITIONS_SHOWN
            ));
        }
        if term.generic() {
            lines.push("   nearly every table has its own definition: more likely a generic name than one business term".into());
        }
        for item in term.differences.iter().take(DEFINITIONS_SHOWN - 1) {
            lines.push(format!(
                "   {} vs {}: {}",
                text_of(&item["between"][0]),
                text_of(&item["between"][1]),
                text_of(&item["text"])
            ));
        }
        for item in term.declared.iter().take(3) {
            lines.push(format!("   saved: {}", item["text"].as_str().unwrap_or("")));
        }
        if !term.unknown.is_empty() {
            let names: Vec<String> = term
                .unknown
                .iter()
                .take(3)
                .map(|m| short(&m.table))
                .collect();
            lines.push(format!(
                "   {} more definition(s) could not be read: {}",
                term.unknown.len(),
                names.join(", ")
            ));
        }
    }
    if conflicts.len() > limit {
        lines.push(format!(
            "\n... {} more; --limit {} or --json lists them all.",
            conflicts.len() - limit,
            conflicts.len()
        ));
    }
    if n("unchecked") > 0 {
        lines.push(format!(
            "\n{} name(s) in several tables could not be compared: a definition's meaning is unknown.",
            n("unchecked")
        ));
    }
    for (what, reason) in report.unknown.iter().take(5) {
        lines.push(format!("not read: {what}: {reason}"));
    }
    lines.join("\n")
}

pub fn definition_conflicts(args: &DefinitionConflictsArgs) -> Outcome {
    use kumosql_pipeline::definition_conflicts::{
        entry_line, find_conflicts, malloy_definitions, model_definitions, read_malloy_folders,
        Options,
    };
    let equivalences: Vec<Value> = match &args.equivalences {
        Some(path) => {
            let value = crate::common::read_json(path, "--equivalences")?;
            match value {
                Value::Array(items) => items,
                _ => return Err(fail("--equivalences: expected a JSON list of entries")),
            }
        }
        None => kumosql_analysis::equivalences::load_all(&data_dir())
            .iter()
            .map(|e| e.to_json())
            .collect(),
    };
    let pipeline = load_project(&args.project, args.source_schema.as_deref(), None, &[])
        .map_err(|e| fail(format!("definition-conflicts: {e}")))?;
    let settings = kumosql_mcp::Settings {
        root: Some(project_folder_of(&args.project)),
        profiles_dir: kumosql_mcp::default_profiles_dir(),
        malloy: args.malloy.clone(),
        ..kumosql_mcp::Settings::default()
    };
    let project = kumosql_mcp::Project::new(pipeline, Arc::new(settings));
    let profiles = kumosql_mcp::context::ProjectProfiles(&project);
    let mut definitions = model_definitions(&project.pipeline, &profiles);
    let folders: Vec<&Path> = args.malloy.iter().map(PathBuf::as_path).collect();
    let (sources, unknown) = if folders.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        read_malloy_folders(&folders)
    };
    definitions.extend(malloy_definitions(&project.pipeline, &sources, &profiles));
    let options = Options {
        include_keys: args.include_keys,
        variants: args.variants,
        equivalences,
        only: (!args.term.is_empty()).then(|| args.term.clone()),
    };
    let report = find_conflicts(definitions, &options, unknown);
    if args.json {
        let mut data = report.to_json(None);
        if !args.term.is_empty() {
            data["terms"] = Value::Array(report.terms.values().map(|t| t.to_json()).collect());
        }
        emit_json(&data, None)?;
    } else if !args.term.is_empty() {
        let mut lines = Vec::new();
        for term in report.terms.values() {
            lines.push(format!(
                "{}: {} in {} tables",
                term.term,
                plural(term.definitions.len(), "definition"),
                term.tables()
            ));
            for entry in &term.definitions {
                lines.push(format!("   {}", entry_line(entry, 8, 120)));
            }
            for item in &term.differences {
                lines.push(format!(
                    "   {} vs {}: {}",
                    text_of(&item["between"][0]),
                    text_of(&item["between"][1]),
                    text_of(&item["text"])
                ));
            }
            for item in term.declared.iter().take(3) {
                lines.push(format!("   saved: {}", item["text"].as_str().unwrap_or("")));
            }
        }
        if report.terms.is_empty() {
            lines.push("No model or Malloy field has that name.".into());
        }
        emit(&format!("{}\n", lines.join("\n")), None)?;
    } else {
        emit(&format!("{}\n", conflicts_text(&report, args.limit)), None)?;
    }
    Ok(OK)
}
