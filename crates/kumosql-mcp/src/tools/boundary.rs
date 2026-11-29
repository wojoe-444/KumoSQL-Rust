//! Outside producers and readers declared through `--boundary`.

use std::collections::{BTreeSet, VecDeque};

use kumosql_pipeline::boundary::{Producer, Readers};
use kumosql_pipeline::ColumnRef;

use crate::answer::{group_unknown, Answer, Listing};
use crate::json::J;
use crate::project::Project;
use crate::tools::PAGE;

fn built_by(producer: &Producer) -> String {
    let label = producer.label();
    if producer.url.is_empty() {
        label
    } else {
        format!("{label} ({})", producer.url)
    }
}

pub(super) fn describe(p: &Project, key: &str, answer: &mut Answer) {
    let Some(boundary) = p.boundary() else {
        return;
    };
    let boundary = match boundary.as_ref() {
        Ok(boundary) => boundary,
        Err(error) => {
            answer.unknown(
                "builders and readers outside the project",
                boundary_error(error),
            );
            return;
        }
    };
    if let Some(producer) = boundary.producer_of(key) {
        answer.field("built_outside_the_project", built_by(producer));
        if producer.sqls.is_empty() {
            answer.unknown("what the outside job reads", producer.no_sql_reason());
        } else {
            let tables: Vec<_> = boundary
                .trace_producer(&p.pipeline, key)
                .into_iter()
                .flat_map(|(_, reads, _)| reads.into_iter().map(|c| c.table))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            answer.list("outside_reads", Listing::page(&tables, 0, PAGE));
        }
    } else if p.pipeline.sources.contains_key(key) && !p.is_model(key) {
        answer.unknown(
            "who builds it",
            "the boundary file does not name a producer for this source",
        );
    }
    let readers = boundary.readers(&p.pipeline, key, None);
    let names: Vec<_> = readers
        .items
        .iter()
        .map(|item| item.consumer.as_str())
        .collect();
    answer.count("read_by_outside_project", names.len());
    answer.list("read_by_outside_project", Listing::page(&names, 0, PAGE));
    group_unknown(answer, &readers.unknown, "outside reader");
    if !names.is_empty() {
        answer.next(format!(
            "impact table={key} column=<column> says which outside readers use a column."
        ));
    }
}

pub(super) fn trace<'a>(
    p: &Project,
    columns: impl IntoIterator<Item = &'a ColumnRef>,
    answer: &mut Answer,
) {
    let Some(boundary) = p.boundary() else {
        return;
    };
    let boundary = match boundary.as_ref() {
        Ok(boundary) => boundary,
        Err(error) => {
            answer.unknown("where the sources come from", boundary_error(error));
            return;
        }
    };
    let mut queue: VecDeque<_> = columns.into_iter().cloned().collect();
    let mut seen = BTreeSet::new();
    let mut items = Vec::new();
    let mut unknown = Vec::new();
    let mut first_file = None;
    while let Some(column) = queue.pop_front() {
        if !seen.insert((column.table.clone(), column.dotted().to_ascii_lowercase())) {
            continue;
        }
        if items.len() == PAGE {
            answer.unknown(
                "remaining outside columns",
                "the boundary trace reached its step limit",
            );
            break;
        }
        let Some(producer) = boundary.producer_of(&column.table) else {
            if p.is_model(&column.table) {
                queue.extend(p.pipeline.trace_column(&column).sources);
            } else if p.pipeline.sources.contains_key(&column.table) {
                unknown.push((
                    column.to_string(),
                    "the boundary file names no producer for its table".into(),
                ));
            }
            continue;
        };
        let mut item =
            crate::obj! {"source" => column.to_string(), "built_by" => built_by(producer)};
        if let Some(sql) = producer.sqls.first() {
            item.insert("file", sql.path.as_str());
            first_file.get_or_insert(sql.path.as_str());
            let mut matched = false;
            let mut reads = BTreeSet::new();
            for (output, sources, _) in boundary.trace_producer(&p.pipeline, &column.table) {
                if output.dotted().eq_ignore_ascii_case(&column.dotted()) {
                    matched = true;
                    reads.extend(sources);
                }
            }
            if matched {
                item.insert(
                    "reads",
                    reads.iter().map(ToString::to_string).collect::<Vec<_>>(),
                );
                queue.extend(reads);
            } else {
                unknown.push((
                    column.to_string(),
                    "the outside SQL does not show how this column is built".into(),
                ));
            }
        } else {
            unknown.push((column.to_string(), producer.no_sql_reason()));
        }
        items.push(item);
    }
    if !items.is_empty() {
        answer.count("built_outside_the_project", items.len());
        answer.list("outside_the_project", Listing::page(&items, 0, PAGE));
    }
    group_unknown(answer, &unknown, "outside column");
    if let Some(file) = first_file {
        answer.next(format!("Open {file} to see how the outside job builds it."));
    }
}

pub(super) fn readers(
    p: &Project,
    key: &str,
    column: Option<&str>,
) -> Option<Result<Readers, String>> {
    p.boundary().map(|boundary| {
        boundary
            .as_ref()
            .as_ref()
            .map(|boundary| boundary.readers(&p.pipeline, key, column))
            .map_err(Clone::clone)
    })
}

pub(super) fn impact(
    answer: &mut Answer,
    outside: Option<Result<Readers, String>>,
    offset: usize,
    primary: bool,
) {
    let Some(outside) = outside else {
        return;
    };
    let readers = match outside {
        Ok(outside) => outside,
        Err(error) => {
            answer.unknown("readers outside the project", boundary_error(&error));
            return;
        }
    };
    answer.field(
        "safe_to_delete",
        "unknown (only the outside readers named in the boundary file were checked)",
    );
    answer.count("outside_readers", readers.items.len());
    let items: Vec<J> = readers.items.iter().map(|item| {
        crate::obj! {
            "name" => item.consumer.as_str(), "kind" => item.kind.as_str(), "how" => item.how.as_str(),
            "evidence" => vec![item.evidence.clone()], "columns" => item.columns.clone(),
        }
    }).collect();
    let listing = Listing::page(&items, if primary { offset } else { 0 }, PAGE);
    answer.list(
        "readers_outside_project",
        if primary { listing.primary() } else { listing },
    );
    group_unknown(answer, &readers.unknown, "outside reader");
    if let Some(first) = readers.items.first() {
        answer.next(format!(
            "Open {} to see how {} uses it.",
            first.evidence, first.consumer
        ));
    }
}

fn boundary_error(error: &str) -> String {
    format!("the boundary file was not applied: {error}")
}
