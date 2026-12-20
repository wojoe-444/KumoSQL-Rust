//! `describe_table`: what is this table?
//!
//! Its kind and file, its grain (with where the grain comes from), whether its rows can be
//! compared, one line per column (`name = meaning`, or `name = ? (reason)`), the conditions of
//! its own query once each, the tables it reads and the tables that read it, unused columns,
//! the facts its query proves (never-NULL columns, unique sets, row count), the parse check, the
//! project checks that concern it and whether a saved data profile exists.

use std::collections::BTreeSet;

use kumosql_analysis::data_profile::{same_table, KeyObservation};
use kumosql_pipeline::ColumnRef;

use crate::answer::{clip, group_unknown, Answer, Listing, ToolError};
use crate::facts;
use crate::json::J;
use crate::project::Project;
use crate::reasons::{bare, explain, short_meaning};
use crate::registry::{string, Args, Tool};
use crate::tools::{filter_text, PAGE, TABLE_ARG};

pub fn tool() -> Tool {
    Tool {
        name: "describe_table",
        title: "Describe a table",
        description: "What is this table? Its grain (what one row is) and where the grain comes from, the rows it keeps, what each column \
holds, the tables it reads and who reads it, the facts its query proves (never-NULL columns, unique column sets, row count), \
whether KumoSQL reads its SQL as BigQuery does, and whether a saved data profile exists. Use it before reading any SQL.",
        properties: vec![("table", string(TABLE_ARG))],
        required: &["table"],
        open_world: false,
        run,
        assets: None,
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let key = p.need_table(args.str("table").unwrap_or_default())?;
    let readers = p.readers(&key);
    if !p.is_model(&key) {
        let mut answer = describe_source(p, &key, &readers, args.offset());
        super::boundary::describe(p, &key, &mut answer);
        return Ok(answer);
    }
    let model = &p.pipeline.models[&key];
    let profile = p.profile_of(&key);
    let reads = p.reads(&key);
    let outputs = p.pipeline.output_columns(&key);
    let offset = args.offset();

    let mut columns = Vec::new();
    let mut unknown_columns: Vec<(String, String)> = Vec::new();
    let names: Vec<String> = if outputs.is_empty() {
        profile
            .as_ref()
            .map(|pr| pr.attributes.iter().map(|a| a.column.clone()).collect())
            .unwrap_or_default()
    } else {
        outputs.clone()
    };
    for name in &names {
        let attribute = profile.as_ref().and_then(|pr| pr.attribute(name));
        match attribute.filter(|a| a.is_known()) {
            Some(a) => columns.push(clip(
                &format!(
                    "{name} = {}",
                    short_meaning(a.meaning.as_deref().unwrap_or(""))
                ),
                110,
            )),
            None => {
                let reason = attribute
                    .and_then(|a| a.reason.clone())
                    .unwrap_or_else(|| "unknown".into());
                columns.push(format!("{name} = ? ({reason})"));
                unknown_columns.push((name.clone(), reason));
            }
        }
    }
    let (own_filters, filters_unknown) = own_filters(p, &key, &outputs);
    let unused = p.dead_columns_of(&key);

    let mut answer = Answer::new("");
    answer.field("table", key.as_str());
    answer.field("kind", model.kind.as_str());
    if let Some(file) = p.file_of(&key) {
        answer.field("file", file);
    }
    if !model.tags.is_empty() {
        answer.field("tags", model.tags.clone());
    }
    if let Some(role) = p.role_of(&key).filter(|r| r.role != "unknown") {
        answer.field(
            "role",
            format!("{} ({} confidence)", role.role, role.confidence),
        );
    }
    let grain = profile
        .as_ref()
        .map(|pr| pr.grain.clone())
        .unwrap_or_default();
    if grain.known() && grain.keys.is_empty() {
        answer.field("grain", "single row");
    } else if grain.known() {
        answer.field("grain", grain.keys.clone());
    } else {
        answer.field("grain", J::Null);
    }
    answer.field("grain_status", grain.status.as_str());
    if let Some(origin) = p.grain_origin(&key, &grain) {
        answer.field("grain_origin", origin);
    }
    answer.field(
        "rows_comparable",
        profile
            .as_ref()
            .map(|pr| pr.row_scope.comparable)
            .unwrap_or(false),
    );
    let saved = p.saved_profile(&key);
    match &saved {
        Some(row) => answer.field(
            "data_profile",
            crate::obj! {
                "rows" => J::from(&row["row_count"]),
                "columns" => J::from(&row["columns"]),
                "generated" => J::from(&row["generated_at"]),
                "read" => format!("kumosql://data-profile/{}/summary.md", row["name"].as_str().unwrap_or_default()),
            },
        ),
        None => answer.field("data_profile", "none saved"),
    }
    let notes = kumosql_pipeline::project_checks::table_notes(&p.pipeline, &key);
    if !notes.is_empty() {
        answer.field(
            "project_check",
            clip(
                &notes.iter().take(2).cloned().collect::<Vec<_>>().join("; "),
                260,
            ),
        );
    }
    if let Some(note) = definition_note_for(p, &key, &names) {
        // columns another model defines differently
        answer.field("definition_conflicts", note);
    }
    let misread = parse_warning(p, &key);
    if let Some(warning) = &misread {
        answer.field("parse_warning", warning.as_str());
    }
    answer.count("columns", columns.len());
    answer.count("meaning_unknown", unknown_columns.len());
    answer.count("reads", reads.len());
    answer.count("read_by", readers.len());
    answer.count("own_filters", own_filters.len());
    answer.count("unused_columns", unused.len());
    answer.list("columns", Listing::page(&columns, offset, PAGE).primary());
    answer.list("own_filters", Listing::page(&own_filters, 0, PAGE));
    answer.list("reads", Listing::page(&reads, 0, PAGE));
    answer.list("read_by", Listing::page(&readers, 0, PAGE));
    answer.list("unused_columns", Listing::page(&unused, 0, PAGE));
    let model_facts = facts::model_facts(p, &key);
    let grain_keys = grain.known().then_some(grain.keys.as_slice());
    let fact_lines: Vec<String> = model_facts
        .lines(grain_keys)
        .into_iter()
        .filter(|line| {
            // a set of columns that is only the grain is not repeated: the grain field says it
            !(grain.known() && line.starts_with("unique: (") && line.ends_with("(declared)") && {
                let inner = line
                    .trim_start_matches("unique: (")
                    .split(')')
                    .next()
                    .unwrap_or("");
                let set: BTreeSet<String> = inner.split(", ").map(|c| c.to_lowercase()).collect();
                set == grain
                    .keys
                    .iter()
                    .map(|c| c.to_lowercase())
                    .collect::<BTreeSet<_>>()
            })
        })
        .map(|l| clip(&l, 200))
        .collect();
    answer.list("facts", Listing::new(fact_lines).optional());
    column_notes(p, &key, &names, &mut answer);

    if !grain.known() {
        let mut reason = explain(grain.reason.as_deref().unwrap_or("grain_unknown"));
        if let Some(proven) = model_facts.proven_key() {
            reason.push_str(&format!(
                "; its query does prove ({}) unique",
                proven.join(", ")
            ));
        }
        answer.unknown("grain", reason);
    }
    if !unknown_columns.is_empty() {
        group_unknown(&mut answer, &unknown_columns, "column meaning");
    }
    if let Some(pr) = profile.as_ref().filter(|pr| !pr.row_scope.comparable) {
        answer.unknown(
            "rows kept",
            explain(pr.row_scope.reason.as_deref().unwrap_or("unknown")),
        );
    }
    if filters_unknown {
        answer.unknown(
            "row filters",
            "the conditions of some columns could not be worked out",
        );
    }
    if saved.is_none() {
        let note = if p.load_saved_profiles_and_equivalences {
            "no saved data profile; profile_table table=... project=... run=true reads the table to make one"
        } else {
            "no saved data profile is loaded in offline mode"
        };
        answer.unknown("value statistics", note);
    }
    answer.summary = summary(
        &key,
        model.kind.as_str(),
        &grain,
        columns.len(),
        unknown_columns.len(),
        reads.len(),
        readers.len(),
    );
    if misread.is_some() {
        answer.summary.push_str(" Warning: KumoSQL may read its SQL differently from BigQuery, so these answers may be wrong (see parse_warning).");
    }
    if let Some((name, _)) = unknown_columns.first() {
        answer.next(format!(
            "trace_column table={key} column={name} shows how far its source can be followed."
        ));
    }
    if !readers.is_empty() {
        answer.next(format!(
            "impact table={key} lists what a change to it breaks."
        ));
    } else if unknown_columns.is_empty() {
        answer.next("Nothing in the project reads it: it is an output. impact table=... column=... lists a column's readers.");
    }
    if let Some(file) = p.file_of(&key) {
        answer.next(format!("Open {file} for its SQL."));
    }
    super::boundary::describe(p, &key, &mut answer);
    Ok(answer)
}

fn summary(
    key: &str,
    kind: &str,
    grain: &kumosql_analysis::Grain,
    columns: usize,
    unknown: usize,
    reads: usize,
    readers: usize,
) -> String {
    let shape = if grain.known() && !grain.keys.is_empty() {
        format!("one row per {}", grain.keys.join(", "))
    } else if grain.known() {
        "a single row".into()
    } else {
        "grain unknown".into()
    };
    let meaning = if unknown == 0 {
        "all column meanings known".to_string()
    } else {
        format!("{unknown} of {columns} column meanings unknown")
    };
    format!(
        "{} ({kind}): {shape}; {columns} columns, {meaning}; reads {reads}, read by {readers}.",
        bare(key)
    )
}

/// The conditions in the model's own query, each once, however many columns they limit.
fn own_filters(p: &Project, key: &str, outputs: &[String]) -> (Vec<String>, bool) {
    let records = p.records();
    let mut seen: Vec<String> = Vec::new();
    let mut unknown = false;
    for name in outputs {
        let Some(record) = records.get(&ColumnRef::new(key, name.as_str())) else {
            continue;
        };
        match &record.filters {
            None => unknown = true,
            Some(found) => {
                for f in found {
                    let text = filter_text(f);
                    if !seen.contains(&text) {
                        seen.push(text);
                    }
                }
            }
        }
    }
    (seen, unknown)
}

/// One short line naming the columns of `key` that other tables define differently
/// ([`crate::context::definition_report`]), or `None`.
pub fn definition_note(p: &Project, key: &str) -> Option<String> {
    let outputs = p.pipeline.output_columns(key);
    definition_note_for(p, key, &outputs)
}

fn definition_note_for(p: &Project, key: &str, outputs: &[String]) -> Option<String> {
    const LIMIT: usize = 4;
    let report = crate::context::definition_report_for(p, outputs);
    let found: Vec<_> = report
        .conflicts()
        .into_iter()
        .filter(|term| {
            term.definitions
                .iter()
                .any(|e| e.members().iter().any(|m| m.table == key))
        })
        .collect();
    let first = found.first()?;
    let mut names: Vec<String> = found
        .iter()
        .take(LIMIT)
        .map(|t| format!("{} ({} ways)", t.term, t.definitions.len()))
        .collect();
    if found.len() > LIMIT {
        names.push(format!("+{} more", found.len() - LIMIT));
    }
    Some(clip(
        &format!(
            "defined differently in other tables: {}; find_existing term={} shows how",
            names.join(", "),
            first.term
        ),
        200,
    ))
}

/// The parse check of a model's SQL, once per model.
pub fn parse_warning(p: &Project, key: &str) -> Option<String> {
    let cache = p.memo("parse_warnings", || {
        std::sync::Mutex::new(std::collections::HashMap::<String, Option<String>>::new())
    });
    if let Some(found) = cache.lock().ok().and_then(|m| m.get(key).cloned()) {
        return found;
    }
    let found = p.pipeline.model_query(key).and_then(|query| {
        let check = crate::parsecheck::check(query);
        check.misreads.first().map(|m| clip(m, 240))
    });
    if let Ok(mut map) = cache.lock() {
        map.insert(key.to_string(), found.clone());
    }
    found
}

/// Declared column facts (description, time zone, unit, scale) and the ones written but unreadable.
fn column_notes(p: &Project, key: &str, columns: &[String], answer: &mut Answer) {
    let mut lines = Vec::new();
    if let Some(docs) = p.pipeline.column_docs.get(key) {
        for name in columns {
            let Some((_, attributes)) = docs.iter().find(|(c, _)| c.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            let parts: Vec<String> = attributes
                .iter()
                .map(|(attribute, text)| {
                    if attribute == "description" {
                        clip(text, 80)
                    } else {
                        format!("{attribute}={}", clip(text, 30))
                    }
                })
                .collect();
            if !parts.is_empty() {
                lines.push(clip(&format!("{name}: {}", parts.join("; ")), 140));
            }
        }
    }
    answer.list("column_notes", Listing::new(lines).optional());
    if let Some(unread) = p.pipeline.column_doc_unread.get(key) {
        let pairs: Vec<(String, String)> = unread
            .iter()
            .map(|u| {
                (
                    u.column.clone(),
                    format!(
                        "not read: {} (in {}); it is written but needs the code to run",
                        u.reason,
                        crate::reasons::posix(&u.file)
                    ),
                )
            })
            .collect();
        group_unknown(answer, &pairs, "declared column fact");
    }
}

/// The best saved measurement of a table's key: unique first, then the fewest columns, newest.
pub fn best_measurement(
    observations: &[KeyObservation],
    names: &[String],
) -> Option<KeyObservation> {
    observations
        .iter()
        .filter(|o| {
            names.iter().any(|n| same_table(&o.table, n))
                && o.rows > 0
                && (o.unique() || o.near_key())
        })
        .min_by(|a, b| {
            (!a.unique(), a.columns.len())
                .cmp(&(!b.unique(), b.columns.len()))
                .then_with(|| b.generated_at.cmp(&a.generated_at))
        })
        .cloned()
}

fn describe_source(p: &Project, key: &str, readers: &[String], offset: usize) -> Answer {
    let columns: Vec<String> = p
        .pipeline
        .source_schema
        .get(key)
        .map(|c| c.iter().map(|(n, t)| format!("{n} {t}")).collect())
        .unwrap_or_default();
    let known = if columns.is_empty() {
        "no".to_string()
    } else {
        columns.len().to_string()
    };
    let mut answer = Answer::new(format!(
        "{} is a source: the project reads it but does not build it; {known} columns known, read by {}.",
        bare(key),
        readers.len()
    ));
    answer.field("table", key);
    answer.field("kind", "source");
    let notes = kumosql_pipeline::project_checks::table_notes(&p.pipeline, key);
    if !notes.is_empty() {
        answer.field("project_check", clip(&notes.join("; "), 260));
    }
    answer.count("columns", columns.len());
    answer.count("read_by", readers.len());
    answer.list("columns", Listing::page(&columns, offset, PAGE).primary());
    answer.list("read_by", Listing::page(readers, 0, PAGE));
    let names: Vec<String> = p.columns_of(key);
    column_notes(p, key, &names, &mut answer);
    let claim = p.grain_claim(key).cloned();
    let near = if claim.is_none() {
        best_measurement(
            &p.key_observations(),
            &[key.to_string(), p.physical_name(key)],
        )
    } else {
        None
    };
    if let Some(claim) = claim {
        answer.field("grain", claim.keys.clone());
        answer.field("grain_status", "declared");
        answer.field("grain_origin", claim.origin.clone());
        answer.unknown(
            "row filters",
            "the project does not define this table, so they are not known",
        );
    } else if let Some(near) = near {
        answer.field(
            "grain_assumed",
            clip(
                &format!(
                    "{} on ({}): {}; from the saved {} of {}, an assumption, not a declared grain",
                    if near.unique() { "unique" } else { "near-key" },
                    near.columns.join(", "),
                    near.counts(),
                    near.source.replace('_', " "),
                    near.generated_at.chars().take(10).collect::<String>()
                ),
                220,
            ),
        );
        answer.unknown("grain", "no key is declared for this table; the saved measurement above is the nearest, not certain");
        answer.unknown(
            "row filters",
            "the project does not define this table, so they are not known",
        );
    } else {
        answer.unknown(
            "grain and row filters",
            "the project does not define this table, so they are not known",
        );
    }
    if columns.is_empty() {
        let note = if p.load_saved_profiles_and_equivalences {
            "no source schema was given (--source-schema) and no schema snapshot lists it"
        } else {
            "no source schema was given (--schema)"
        };
        answer.unknown("columns", note);
    }
    if !readers.is_empty() {
        answer.next(format!(
            "impact table={key} lists what a change to it breaks."
        ));
    }
    if p.load_saved_profiles_and_equivalences {
        answer.next(format!("profile_table table={key} plans a profile of its values (nothing is sent without project=...)."));
    }
    answer
}
