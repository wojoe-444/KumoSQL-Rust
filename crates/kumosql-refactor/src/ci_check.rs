//! Render a change report as a code review check result and comment.
//!
//! Input is the change report shape of [`crate::change_report`]; output is
//! `{check_name, conclusion, summary}` plus a markdown comment. The policy is conservative:
//! `success` needs positive evidence for every change; anything unknown, unproven, incomplete or
//! malformed is `neutral`, and only a failed check (or unproven, when asked) is `failure`.

use serde_json::{json, Value};

pub const CHECK_NAME: &str = "KumoSQL change report";
pub const MARKER: &str = "<!-- kumosql-change-report -->";
/// The platform limit is 65536; leave headroom.
pub const MAX_COMMENT_CHARS: usize = kumosql_core::ci_output::DEFAULT_MAX_CHARS;
pub const MAX_OVERLAP_ROWS: usize = 8;
const LABELS: &[&str] = &[
    "proven",
    "planner_checked",
    "unproven",
    "failed",
    "unchanged",
];

fn label_text(label: &str) -> &'static str {
    match label {
        "proven" => "Proven",
        "planner_checked" => "Planner checked",
        "unproven" => "Unproven",
        "failed" => "Failed",
        "unchanged" => "Unchanged",
        _ => "Unknown",
    }
}

fn basis_text(basis: &str) -> Option<&'static str> {
    match basis {
        "measured" => Some("measured"),
        "estimate" => Some("estimate"),
        "upper_bound" => Some("upper bound"),
        _ => None,
    }
}

fn label(change: &Value) -> &str {
    change
        .get("verification")
        .and_then(|v| v.get("label"))
        .and_then(Value::as_str)
        .filter(|l| LABELS.contains(l))
        .unwrap_or("unknown")
}

fn changes(report: Option<&Value>) -> Option<&Vec<Value>> {
    report?.get("changes")?.as_array()
}

fn diagnostics(report: Option<&Value>) -> Vec<&Value> {
    report
        .and_then(|r| r.get("diagnostics"))
        .and_then(Value::as_array)
        .map(|d| d.iter().filter(|x| x.is_object()).collect())
        .unwrap_or_default()
}

fn incomplete(change: &Value) -> bool {
    change.get("consumers").and_then(|c| c.get("complete")) != Some(&Value::Bool(true))
}

/// `success`, `neutral` or `failure`.
pub fn conclude(report: Option<&Value>, fail_on_unproven: bool) -> &'static str {
    let Some(changes) = changes(report) else {
        return "neutral";
    };
    let labels: Vec<&str> = changes.iter().map(label).collect();
    if labels.contains(&"failed") || (fail_on_unproven && labels.contains(&"unproven")) {
        return "failure";
    }
    if !diagnostics(report).is_empty() {
        return "neutral";
    }
    for (change, label) in changes.iter().zip(&labels) {
        if *label != "proven" && *label != "unchanged" {
            return "neutral";
        }
        if *label == "proven" && incomplete(change) {
            return "neutral";
        }
    }
    "success"
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

pub fn summarize(report: Option<&Value>) -> String {
    let Some(changes) = changes(report) else {
        return "No readable change report; nothing was verified".into();
    };
    let labels: Vec<&str> = changes.iter().map(label).collect();
    let changed = labels.iter().filter(|l| **l != "unchanged").count();
    let mut parts = vec![format!("{changed} changed model{}", plural(changed))];
    for key in ["proven", "planner_checked", "unproven", "failed", "unknown"] {
        let n = labels.iter().filter(|l| **l == key).count();
        if n > 0 {
            parts.push(format!("{n} {}", label_text(key).to_lowercase()));
        }
    }
    let n = diagnostics(report).len();
    if n > 0 {
        parts.push(format!("{n} diagnostic{}", plural(n)));
    }
    parts.join(" · ")
}

pub fn build_check(report: Option<&Value>, fail_on_unproven: bool) -> Value {
    json!({"check_name": CHECK_NAME, "conclusion": conclude(report, fail_on_unproven), "summary": summarize(report)})
}

fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn cell_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => cell(s),
        Some(other) => cell(&crate::util::py_str(other)),
    }
}

fn money(cost: Option<&Value>) -> String {
    let Some(cost) = cost.and_then(Value::as_object) else {
        return "unavailable".into();
    };
    let basis = cost
        .get("basis")
        .and_then(Value::as_str)
        .and_then(basis_text);
    let before = cost.get("before").and_then(Value::as_f64);
    let after = cost.get("after").and_then(Value::as_f64);
    match (basis, before, after) {
        (Some(b), Some(x), Some(y)) => format!(
            "{} to {} ({b})",
            crate::util::fmt_g(x),
            crate::util::fmt_g(y)
        ),
        _ => "unavailable".into(),
    }
}

/// The figures of a change's `cost_estimate`: money when both sides have it, else the bytes read.
/// An added or removed model has one side only.
fn estimate(change: &Value) -> Option<String> {
    let sides = change.get("cost_estimate")?;
    let figure = |side: &str, field: &str| sides.get(side)?.get(field)?.get("value")?.as_f64();
    let kind = change.get("kind").and_then(Value::as_str);
    let text = |field: &str, show: &dyn Fn(f64) -> String| match kind {
        Some("added") => Some(format!("new: {}", show(figure("after", field)?))),
        Some("removed") => Some(format!("removed: {}", show(figure("before", field)?))),
        _ => Some(format!(
            "{} to {}",
            show(figure("before", field)?),
            show(figure("after", field)?)
        )),
    };
    let money = |value: f64| format!("${}", crate::util::fmt_g(crate::util::round_to(value, 6)));
    text("money", &money)
        .or_else(|| text("bytes", &size))
        .map(|figures| format!("{figures} (estimate)"))
}

/// A byte count in the largest binary unit it fills.
fn size(bytes: f64) -> String {
    let mut value = bytes;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    format!(
        "{} {unit}",
        crate::util::fmt_g(crate::util::round_to(value, 2))
    )
}

/// The cost cell: the figures the caller supplied, else the estimate.
fn cost_text(change: &Value) -> String {
    let supplied = change.get("cost");
    let given = supplied
        .and_then(|cost| cost.get("basis"))
        .and_then(Value::as_str)
        .is_some_and(|basis| basis_text(basis).is_some());
    if given {
        return money(supplied);
    }
    estimate(change).unwrap_or_else(|| money(supplied))
}

fn names(cons: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    cons.get(key)
        .and_then(Value::as_array)
        .map(|m| m.iter().map(crate::util::py_str).collect())
        .unwrap_or_default()
}

fn consumers_text(change: &Value) -> String {
    let Some(cons) = change.get("consumers").and_then(Value::as_object) else {
        return "Unknown".into();
    };
    let (models, assertions) = (names(cons, "models"), names(cons, "assertions"));
    let mut text = if models.is_empty() && assertions.is_empty() {
        "none found".to_string()
    } else if models.is_empty() {
        String::new()
    } else {
        models.join(", ")
    };
    if !assertions.is_empty() {
        if !text.is_empty() {
            text.push_str("; ");
        }
        text.push_str(&format!("assertions: {}", assertions.join(", ")));
    }
    // readers outside the project, when a usage export was given
    let outside: std::collections::BTreeSet<&str> = change
        .get("external_consumers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|reader| reader.get("consumer")?.as_str())
        .collect();
    if !outside.is_empty() {
        let outside: Vec<&str> = outside.into_iter().collect();
        text = format!(
            "{}outside the project: {}",
            if models.is_empty() && assertions.is_empty() {
                String::new()
            } else {
                format!("{text}; ")
            },
            outside.join(", ")
        );
    }
    if cons.get("complete") == Some(&Value::Bool(true)) {
        text
    } else {
        // the reason codes, when the report gives them
        let codes: Vec<String> = cons
            .get("incomplete_reasons")
            .and_then(Value::as_array)
            .map(|r| {
                r.iter()
                    .filter_map(|r| r.get("code").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if codes.is_empty() {
            format!("{text} (list may be incomplete)")
        } else {
            format!("{text} (list may be incomplete: {})", codes.join(", "))
        }
    }
}

fn overlap_lines(shown: &[&Value]) -> Vec<String> {
    let entries: Vec<(String, &Value)> = shown
        .iter()
        .filter_map(|c| {
            let section = c.get("overlaps")?;
            Some((
                c.get("model")
                    .map(crate::util::py_str)
                    .unwrap_or_else(|| "?".into()),
                section,
            ))
        })
        .collect();
    if entries.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        "#### Already done elsewhere (advisory)".to_string(),
        String::new(),
        "Existing tables that may already provide the same attributes. This never blocks the check.".into(),
        String::new(),
    ];
    for (model, section) in entries {
        let mut summary = section
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if summary.is_empty() {
            summary = "The comparison could not be completed; no tables were compared".into();
        }
        lines.push(format!("**`{}`**: {}", cell(&model), cell(&summary)));
        let matches: Vec<&Value> = section
            .get("matches")
            .and_then(Value::as_array)
            .map(|m| m.iter().filter(|x| x.is_object()).collect())
            .unwrap_or_default();
        if !matches.is_empty() {
            lines.push(String::new());
            lines.push("| Existing table | Match | Checks | Role | Note |".into());
            lines.push("| --- | --- | --- | --- | --- |".into());
            for m in matches.iter().take(MAX_OVERLAP_ROWS) {
                let mut notes = Vec::new();
                if m.get("retiring").is_some_and(crate::util::truthy) {
                    notes.push("retired in this change");
                }
                if m.get("in_this_change").is_some_and(crate::util::truthy) {
                    notes.push("also new or edited in this change");
                }
                let kind = match m.get("kind").and_then(Value::as_str).unwrap_or("?") {
                    "same_meaning" => "Same meaning".to_string(),
                    "contains" => "Contains".to_string(),
                    "partial" => "Partial".to_string(),
                    "known_columns_match" => "Known columns only".to_string(),
                    other => other.to_string(),
                };
                let checks: Vec<String> = m
                    .get("checks")
                    .and_then(Value::as_array)
                    .map(|c| {
                        c.iter()
                            .filter(|x| x.is_object())
                            .map(|x| {
                                format!(
                                    "{}: {}",
                                    crate::util::py_str(&x["kind"]),
                                    crate::util::py_str(&x["outcome"])
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let role = match m
                    .get("role")
                    .filter(|r| r.get("role").is_some_and(crate::util::truthy))
                {
                    Some(role) => format!(
                        "{} ({} confidence)",
                        crate::util::py_str(&role["role"]),
                        crate::util::py_str(&role["confidence"])
                    ),
                    None => "unknown".into(),
                };
                lines.push(format!(
                    "| {} | {} ({}) | {} | {} | {} |",
                    cell_of(m.get("table")),
                    kind,
                    cell_of(m.get("confidence")),
                    cell(&if checks.is_empty() {
                        "none".to_string()
                    } else {
                        checks.join(", ")
                    }),
                    cell(&role),
                    cell(&notes.join("; "))
                ));
            }
            if matches.len() > MAX_OVERLAP_ROWS {
                lines.push(format!(
                    "\n_{} more not shown._",
                    matches.len() - MAX_OVERLAP_ROWS
                ));
            }
        }
        let unknown: Vec<&Value> = section
            .get("unknown")
            .and_then(Value::as_array)
            .map(|u| u.iter().filter(|x| x.is_object()).collect())
            .unwrap_or_default();
        if !unknown.is_empty() {
            let names: Vec<String> = unknown
                .iter()
                .take(MAX_OVERLAP_ROWS)
                .map(|u| format!("`{}`", cell_of(u.get("table"))))
                .collect();
            lines.push(String::new());
            lines.push(format!(
                "Could not be compared ({}): {}{}",
                unknown.len(),
                names.join(", "),
                if unknown.len() > MAX_OVERLAP_ROWS {
                    " and more"
                } else {
                    ""
                }
            ));
        }
        lines.push(String::new());
    }
    lines
}

fn cap(text: String) -> String {
    kumosql_core::ci_output::cap_at_line(
        text,
        MAX_COMMENT_CHARS,
        "\n\n_Comment shortened; see the full report artifact._\n",
    )
}

/// The markdown comment for a report (a missing report is never a pass).
pub fn render_comment(report: Option<&Value>, fail_on_unproven: bool) -> String {
    let check = build_check(report, fail_on_unproven);
    let conclusion = check["conclusion"].as_str().unwrap_or("neutral");
    let icon = match conclusion {
        "success" => "Passed",
        "failure" => "Failed",
        _ => "Needs attention",
    };
    let mut lines = vec![
        MARKER.to_string(),
        format!("### {CHECK_NAME}: {icon}"),
        String::new(),
        check["summary"].as_str().unwrap_or("").to_string(),
        String::new(),
    ];
    let Some(changes) = changes(report) else {
        lines.push(
            "The report was missing or unreadable, so no evidence is shown. This is not a pass."
                .into(),
        );
        return cap(lines.join("\n") + "\n");
    };
    let report = report.expect("changes imply a report");
    let base = report.get("base").filter(|v| crate::util::truthy(v));
    let head = report.get("head").filter(|v| crate::util::truthy(v));
    if base.is_some() || head.is_some() {
        lines.push(format!(
            "Comparing `{}` to `{}`.",
            cell_of(report.get("base")),
            cell_of(report.get("head"))
        ));
        lines.push(String::new());
    }
    let mut shown: Vec<&Value> = changes.iter().filter(|c| label(c) != "unchanged").collect();
    if shown.is_empty() {
        lines.push("No model definitions changed.".into());
        lines.push(String::new());
    } else {
        lines.push("| Model | Evidence | Reason | Cost | Consumers |".into());
        lines.push("| --- | --- | --- | --- | --- |".into());
        let order = |l: &str| {
            ["failed", "unknown", "unproven", "planner_checked", "proven"]
                .iter()
                .position(|x| *x == l)
                .unwrap_or(0)
        };
        shown.sort_by_key(|c| order(label(c)));
        for c in &shown {
            let reason = c
                .get("verification")
                .and_then(|v| v.get("reason"))
                .map(|r| cell_of(Some(r)))
                .unwrap_or_default();
            lines.push(format!(
                "| {} | {} | {} | {} | {} |",
                c.get("model")
                    .map(|m| cell_of(Some(m)))
                    .unwrap_or_else(|| "?".into()),
                label_text(label(c)),
                reason,
                cell(&cost_text(c)),
                cell(&consumers_text(c))
            ));
        }
        lines.push(String::new());
    }
    lines.extend(overlap_lines(&shown));
    let unchanged = changes.len() - shown.len();
    if unchanged > 0 {
        lines.push(format!("{unchanged} model{} unchanged.", plural(unchanged)));
        lines.push(String::new());
    }
    let diags = diagnostics(Some(report));
    if !diags.is_empty() {
        lines.push("#### Could not be analyzed".into());
        lines.push(String::new());
        for d in diags {
            lines.push(format!(
                "- `{}`: {}",
                cell_of(d.get("asset")),
                cell_of(d.get("message"))
            ));
        }
        lines.push(String::new());
    }
    if conclusion != "success" {
        lines.push(
            "Anything not proven is shown as such; missing evidence is never counted as a pass."
                .into(),
        );
    }
    cap(lines.join("\n").trim_end().to_string() + "\n")
}

/// The report inside `data` (`{report: ...}` or the report itself).
pub fn report_of(data: &Value) -> Option<&Value> {
    if !data.is_object() {
        return None;
    }
    Some(data.get("report").unwrap_or(data))
}
