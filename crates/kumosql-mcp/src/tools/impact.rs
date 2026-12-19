//! `impact`: what breaks if I change this?
//!
//! The models that break, change values, may change behaviour or break indirectly, nearest first,
//! then the readers that could not be analysed (grouped by reason), and the files to open.
//! `safe_to_delete` is always `unknown`: readers outside the project are not visible.

use std::collections::BTreeMap;

use kumosql_pipeline::{assess_change, ChangeKind, Severity, Via};

use crate::answer::{group_unknown, Answer, Listing, ToolError};
use crate::project::Project;
use crate::reasons::{bare, explain};
use crate::registry::{choice, string, Args, Tool};
use crate::tools::{PAGE, TABLE_ARG};

pub fn tool() -> Tool {
    Tool {
        name: "impact",
        title: "What breaks if I change this",
        description: "What breaks if a column or table is dropped, renamed or its expression changed? Lists the models that break or change, \
nearest first, the readers that could not be analysed, and the files to open. It never says a deletion is safe: readers outside \
the project (query history, dashboards) are not visible.",
        properties: vec![
            ("table", string(TABLE_ARG)),
            ("column", string("A column of the table (optional). Leave out to ask about dropping the whole table.")),
            (
                "change",
                choice(
                    &["drop_column", "rename_column", "change_expression", "drop_table"],
                    "The change (default: drop_column when a column is given, otherwise drop_table).",
                ),
            ),
        ],
        required: &["table"],
        open_world: false,
        run,
        assets: None,
    }
}

pub fn effect(severity: Severity) -> &'static str {
    match severity {
        Severity::Breaks => "breaks",
        Severity::ChangesValues => "values_change",
        Severity::MayChangeBehavior => "behavior_may_change",
        Severity::BreaksIndirectly => "indirect",
    }
}

fn effect_rank(name: &str) -> u8 {
    match name {
        "breaks" => 0,
        "values_change" => 1,
        "behavior_may_change" => 2,
        "indirect" => 3,
        _ => 9,
    }
}

fn via(v: Via) -> &'static str {
    match v {
        Via::OutputColumn => "output_column",
        Via::ConditionOnly => "condition_only",
        Via::ModelDependency => "model_dependency",
    }
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let key = p.need_table(args.str("table").unwrap_or_default())?;
    let column = args.str("column");
    let change = args.str("change").unwrap_or(if column.is_some() {
        "drop_column"
    } else {
        "drop_table"
    });
    if change != "drop_table" && column.is_none() {
        return Err(
            ToolError::new(format!("{change} needs a column")).with_next(format!(
                "Pass column, or ask about dropping the whole table: impact table={key}."
            )),
        );
    }
    if change == "drop_table" && column.is_some() {
        return Err(
            ToolError::new("drop_table takes no column").with_next(format!(
                "Leave out column, or use change=drop_column for {key}.{}.",
                column.unwrap_or_default()
            )),
        );
    }
    let column = match column {
        Some(text) => {
            let (name, path) = p.need_column(&key, text)?;
            Some(
                std::iter::once(name)
                    .chain(path)
                    .collect::<Vec<_>>()
                    .join("."),
            )
        }
        None => None,
    };
    let kind = ChangeKind::parse(change).map_err(|e| ToolError::new(e.to_string()))?;
    let result = assess_change(&p.pipeline, kind, &key, column.as_deref(), &[])
        .map_err(|e| ToolError::new(e.to_string()))?;
    let offset = args.offset();
    let outside = super::boundary::readers(p, &key, column.as_deref());
    let page_outside = outside
        .as_ref()
        .and_then(|readers| readers.as_ref().ok())
        .is_some_and(|readers| readers.items.len() > result.affected.len());

    let mut affected = result.affected.clone();
    affected.sort_by(|a, b| {
        (a.distance, effect_rank(effect(a.severity)), &a.model).cmp(&(
            b.distance,
            effect_rank(effect(b.severity)),
            &b.model,
        ))
    });
    let mut items = Vec::new();
    let mut effects: BTreeMap<&'static str, usize> = BTreeMap::new();
    for a in &affected {
        let mut item = crate::obj! {"model" => a.model.as_str(), "effect" => effect(a.severity), "via" => via(a.via), "depth" => a.distance};
        if let Some(path) = p.file_of(&a.model) {
            item.insert("path", path);
        }
        if !a.columns.is_empty() {
            let mut cols: Vec<String> = a.columns.iter().take(4).cloned().collect();
            if a.columns.len() > 4 {
                cols.push(format!("+{}", a.columns.len() - 4));
            }
            item.insert("columns", cols);
        }
        items.push(item);
        *effects.entry(effect(a.severity)).or_default() += 1;
    }
    let label = match &column {
        Some(c) => format!("{}.{c}", bare(&key)),
        None => bare(&key),
    };

    let mut answer = Answer::new(summary(
        change,
        &label,
        &effects,
        result.unknown.len(),
        result.terminal,
    ));
    answer.field("change", change);
    answer.field(
        "target",
        match &column {
            Some(c) => format!("{key}.{c}"),
            None => key.clone(),
        },
    );
    answer.field(
        "safe_to_delete",
        "unknown (readers outside the project, such as query history and dashboards, are not visible)",
    );
    if !result.target_known {
        answer.field("target_known", false);
    }
    answer.count("affected", affected.len());
    let mut ordered: Vec<(&&str, &usize)> = effects.iter().collect();
    ordered.sort_by_key(|(name, _)| effect_rank(name));
    for (name, n) in ordered {
        answer.count(name, *n);
    }
    answer.count("unknown_readers", result.unknown.len());
    answer.count(
        "max_depth",
        affected.iter().map(|a| a.distance).max().unwrap_or(0),
    );
    let affected_list = Listing::page(&items, if page_outside { 0 } else { offset }, PAGE);
    answer.list(
        "affected",
        if page_outside {
            affected_list
        } else {
            affected_list.primary()
        },
    );
    super::boundary::impact(&mut answer, outside, offset, page_outside);

    let pairs: Vec<(String, String)> = result
        .unknown
        .iter()
        .map(|u| (u.model.clone(), u.reason.clone()))
        .collect();
    group_unknown(&mut answer, &pairs, "reader");
    if !result.complete {
        let reason = result
            .incomplete_reasons
            .first()
            .cloned()
            .unwrap_or_else(|| "analysis_gaps".into());
        answer.unknown("the whole list", explain(&reason));
    }
    if !result.target_known {
        answer.unknown(label.clone(), "the project has no such table or column, so nothing reads it that the analysis can see");
    }
    let mut files: Vec<String> = Vec::new();
    for a in &affected {
        if matches!(
            a.severity,
            Severity::Breaks | Severity::ChangesValues | Severity::MayChangeBehavior
        ) {
            if let Some(path) = p.file_of(&a.model) {
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }
    }
    if !files.is_empty() {
        let mut text = format!(
            "Open {}",
            files.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        );
        if files.len() > 3 {
            text.push_str(&format!(" (+{} more)", files.len() - 3));
        }
        answer.next(format!("{text}."));
    }
    if let (Some(c), Some(first)) = (&column, affected.first()) {
        answer.next(format!(
            "trace_column table={} column=<its column> shows how it reads {c}.",
            first.model
        ));
    }
    if let Some(first) = result.unknown.first() {
        answer.next(format!(
            "describe_table table={} shows why that reader could not be analysed.",
            first.model
        ));
    }
    if affected.is_empty() && result.unknown.is_empty() {
        answer.next(
            "No reader inside the project. Check query history and dashboards before deleting.",
        );
    }
    Ok(answer)
}

fn summary(
    change: &str,
    label: &str,
    effects: &BTreeMap<&'static str, usize>,
    unknown: usize,
    terminal: bool,
) -> String {
    let verb = match change {
        "rename_column" => "Renaming",
        "change_expression" => "Changing the expression of",
        _ => "Dropping",
    };
    let tail = if effects.is_empty() {
        format!(
            "no model reads it{}",
            if terminal {
                "; it is a final output"
            } else {
                ""
            }
        )
    } else {
        let mut parts: Vec<(&&str, &usize)> = effects.iter().collect();
        parts.sort_by_key(|(name, _)| effect_rank(name));
        parts
            .into_iter()
            .map(|(name, n)| format!("{n} {}", name.replace('_', " ")))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let unknown_text = if unknown > 0 {
        format!(
            "; {unknown} reader{} could not be analysed",
            if unknown == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    format!("{verb} {label}: {tail}{unknown_text}.")
}
