//! `--format markdown|sarif` for `change-report`, `untangle` and `project-checks`.
//!
//! The command runs as usual and produces its JSON document; this module turns that document
//! into a pull request comment or a SARIF file. Nothing is recomputed, so the Markdown and the
//! SARIF always agree with the JSON they link to, and the output depends on the document only:
//! it is as deterministic as the document is (sorted rows and results, no timestamps, no
//! absolute paths).
//!
//! The building blocks (size cap, `<details>` sections, link sentence, SARIF builder) are in
//! [`kumosql_core::ci_output`] and are shared with `metrics consistency` and `ci-check`.

use std::collections::BTreeMap;

use kumosql_core::ci_output::{
    self, cell, code_cell, details, fit_sections, json_link_sentence, reserve_for, sarif_document,
    sort_results, table, truncation_note, SarifLocation, SarifResult, SarifRule,
};
use serde_json::{json, Value};

use crate::{CliError, ErrorKind, Output, Request, EXIT_OK};

/// What a command prints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputFormat {
    /// The command's JSON document.
    #[default]
    Json,
    /// A pull request comment: a summary table and collapsible details, at most
    /// `max_chars` characters.
    Markdown,
    /// SARIF 2.1.0 for code scanning.
    Sarif,
}

/// A request whose document is printed as Markdown or SARIF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedRequest {
    /// `change-report`, `untangle` or `project-checks`.
    pub request: Request,
    pub format: OutputFormat,
    /// A link to the full JSON document, written into the Markdown.
    pub json_link: Option<String>,
    /// The most characters of the Markdown (default [`ci_output::DEFAULT_MAX_CHARS`]).
    pub max_chars: Option<usize>,
}

fn bad_args(message: &str) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// Check the `--json-link` and `--max-chars` values.
fn check_options(r: &RenderedRequest) -> Result<usize, CliError> {
    if r.format != OutputFormat::Markdown && (r.json_link.is_some() || r.max_chars.is_some()) {
        return Err(bad_args(
            "--json-link and --max-chars are for --format markdown",
        ));
    }
    if let Some(link) = &r.json_link {
        let shaped = (link.starts_with("https://") || link.starts_with("http://"))
            && link.len() <= 2000
            && !link.chars().any(char::is_control);
        if !shaped {
            return Err(bad_args("--json-link must be an http:// or https:// URL"));
        }
    }
    let limit = r.max_chars.unwrap_or(ci_output::DEFAULT_MAX_CHARS);
    if !(ci_output::MIN_MAX_CHARS..=1_000_000).contains(&limit) {
        return Err(bad_args(&format!(
            "--max-chars must be between {} and 1000000",
            ci_output::MIN_MAX_CHARS
        )));
    }
    Ok(limit)
}

/// Run the inner request (with `run_inner`) and print its document in the format asked.
pub(crate) fn run(
    r: &RenderedRequest,
    pretty: bool,
    text: Option<&str>,
    run_inner: fn(&Request, bool, Option<&str>) -> Output,
) -> Output {
    let limit = match check_options(r) {
        Ok(limit) => limit,
        Err(e) => return Output::error(&e, pretty),
    };
    if r.format == OutputFormat::Json {
        return run_inner(&r.request, pretty, text);
    }
    let inner = run_inner(&r.request, false, text);
    // A tripped gate (exit status 3) printed its report in full: render it like a clean run.
    if inner.exit_code != EXIT_OK && inner.exit_code != crate::EXIT_GATE {
        return inner;
    }
    let Ok(doc) = serde_json::from_str::<Value>(&inner.stdout) else {
        return inner;
    };
    let rendered = match r.format {
        OutputFormat::Markdown => markdown(&doc, limit, r.json_link.as_deref()),
        _ => sarif(&doc).map(|v| crate::render(&v, pretty)),
    };
    match rendered {
        Ok(stdout) => Output {
            stdout,
            stderr: inner.stderr,
            exit_code: inner.exit_code,
        },
        Err(e) => Output::error(&e, pretty),
    }
}

fn markdown(doc: &Value, limit: usize, link: Option<&str>) -> Result<String, CliError> {
    match doc["schema"].as_str() {
        Some("kumosql/change-report/v1") => Ok(change_report_markdown(doc, limit, link)),
        Some("kumosql/untangle/v1") => Ok(untangle_markdown(doc, limit, link)),
        Some("kumosql/project-checks/v1") => Ok(project_checks_markdown(doc, limit, link)),
        _ => Err(bad_args(
            "--format markdown is not available for this command",
        )),
    }
}

fn sarif(doc: &Value) -> Result<Value, CliError> {
    match doc["schema"].as_str() {
        Some("kumosql/change-report/v1") => Ok(change_report_sarif(doc)),
        Some("kumosql/untangle/v1") => Ok(untangle_sarif(doc)),
        Some("kumosql/project-checks/v1") => Ok(project_checks_sarif(doc)),
        _ => Err(bad_args("--format sarif is not available for this command")),
    }
}

// ================================================================== small readers

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    list(v, key)
        .iter()
        .filter_map(|s| s.as_str().map(str::to_string))
        .collect()
}

/// `a`, `b`, `c` in code spans and `+N` for the rest.
fn names(items: &[String], shown: usize) -> String {
    first_names(items, shown, code_cell)
}

/// The first `shown` items, each written by `cell`, and how many are left out.
fn first_names(items: &[String], shown: usize, cell: impl Fn(&str, usize) -> String) -> String {
    let mut out: Vec<String> = items.iter().take(shown).map(|s| cell(s, 60)).collect();
    if items.len() > shown {
        out.push(format!("+{}", items.len() - shown));
    }
    out.join(", ")
}

fn names_plain(items: &[String], shown: usize) -> String {
    first_names(items, shown, cell)
}

fn number(v: f64) -> String {
    let rounded = (v * 100.0).round() / 100.0;
    if rounded == rounded.trunc() {
        format!("{rounded:.0}")
    } else {
        format!("{rounded}")
    }
}

fn signed(v: f64) -> String {
    let rounded = (v * 100.0).round() / 100.0;
    if rounded > 0.0 {
        format!("+{}", number(rounded))
    } else {
        number(rounded)
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn pascal(code: &str) -> String {
    code.split(['_', '-', '/'])
        .filter(|w| !w.is_empty())
        .map(|w| w[..1].to_uppercase() + &w[1..])
        .collect()
}

/// A table of `rows` that stays within `budget` characters: rows past it are left out whole and
/// counted. Returns the table and the number of rows left out.
fn table_within(headers: &[&str], rows: &[Vec<String>], budget: usize) -> (String, usize) {
    let mut shown = 0usize;
    let mut used = table(headers, &[]).chars().count();
    for row in rows {
        let size = row.iter().map(|c| c.chars().count() + 3).sum::<usize>() + 3;
        if used + size > budget {
            break;
        }
        used += size;
        shown += 1;
    }
    (table(headers, &rows[..shown]), rows.len() - shown)
}

/// What the closing part of a Markdown report names.
struct Closing<'a> {
    /// What a table row is ("model").
    row: &'a str,
    schema: &'a str,
    command: &'a str,
    link: Option<&'a str>,
    limit: usize,
}

/// The Markdown of a report: head, sections and the closing sentence, within the limit.
fn assemble(head: String, sections: &[String], left_out_rows: usize, closing: &Closing) -> String {
    let limit = closing.limit;
    let fitted = fit_sections(head, sections, limit, reserve_for(limit));
    let mut out = fitted.text;
    let left_out = sections.len() - fitted.shown;
    if left_out > 0 {
        out.push_str(&truncation_note(left_out, "detail section"));
    }
    if left_out_rows > 0 {
        out.push_str(&format!(
            "_{left_out_rows} more {}(s) are only in the JSON report._\n\n",
            closing.row
        ));
    }
    out.push_str(&json_link_sentence(
        closing.schema,
        closing.command,
        closing.link,
    ));
    ci_output::hard_limit(out, limit)
}

fn finish_sarif(rules: &[SarifRule], results: &[SarifResult], without_file: usize) -> Value {
    let mut doc = sarif_document(crate::VERSION, rules, results);
    if without_file > 0 {
        // code scanning needs a file for every result: those without one are only counted
        doc["runs"][0]["properties"] = json!({"resultsWithoutFile": without_file});
    }
    doc
}

// ================================================================== change-report

const CLASS_ORDER: [&str; 4] = ["behavior_change", "unclassified", "refactor", "config_only"];

fn class_of(change: &Value) -> &str {
    match text(change, "class") {
        "" => match text(change, "kind") {
            "removed" => "removed",
            _ => "added",
        },
        class => class,
    }
}

fn class_rank(class: &str) -> usize {
    match class {
        "removed" => 0,
        "added" => CLASS_ORDER.len() + 1,
        other => {
            1 + CLASS_ORDER
                .iter()
                .position(|c| *c == other)
                .unwrap_or(CLASS_ORDER.len())
        }
    }
}

fn class_label(class: &str) -> &'static str {
    match class {
        "behavior_change" => "behavior change",
        "unclassified" => "unclassified",
        "refactor" => "refactor",
        "config_only" => "config only",
        "removed" => "removed",
        "added" => "added",
        _ => "other",
    }
}

fn lineage_columns(change: &Value) -> Vec<String> {
    change
        .get("contract")
        .map(|c| strings(c, "lineage_changed"))
        .unwrap_or_default()
}

/// The changes, most important first (removed, behavior changes, unclassified, refactors, config
/// only, added), then by name.
fn ordered_changes(doc: &Value) -> Vec<&Value> {
    let mut changes: Vec<&Value> = list(doc, "changes").iter().collect();
    changes.sort_by(|a, b| {
        class_rank(class_of(a))
            .cmp(&class_rank(class_of(b)))
            .then_with(|| text(a, "model").cmp(text(b, "model")))
    });
    changes
}

fn change_report_markdown(doc: &Value, limit: usize, link: Option<&str>) -> String {
    let changes = ordered_changes(doc);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut external = 0usize;
    for c in &changes {
        *counts.entry(class_label(class_of(c))).or_default() += 1;
        external += list(c, "external_consumers").len();
    }
    let mut head = String::from("## KumoSQL change report\n\n");
    if changes.is_empty() {
        head.push_str("No model changed.\n\n");
    } else {
        let parts: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        head.push_str(&format!(
            "{} changed ({}); {} reached.\n\n",
            plural(changes.len(), "model"),
            parts.join(", "),
            plural(external, "external consumer"),
        ));
    }
    let rows: Vec<Vec<String>> = changes
        .iter()
        .map(|c| {
            let count = list(&c["consumers"], "models").len();
            let complete = c["consumers"]["complete"].as_bool().unwrap_or(true);
            let lineage = lineage_columns(c);
            vec![
                code_cell(text(c, "model"), 80),
                class_label(class_of(c)).to_string(),
                cell(text(&c["verification"], "label"), 30),
                format!("{count}{}", if complete { "" } else { "+" }),
                list(c, "external_consumers").len().to_string(),
                if lineage.is_empty() {
                    "-".into()
                } else {
                    names(&lineage, 3)
                },
            ]
        })
        .collect();
    let mut left_out_rows = 0;
    if !changes.is_empty() {
        let (t, left) = table_within(
            &[
                "Model",
                "Class",
                "Verification",
                "Consumers",
                "External",
                "Changed lineage columns",
            ],
            &rows,
            limit / 2,
        );
        head.push_str(&t);
        head.push('\n');
        left_out_rows = left;
    }
    let mut sections: Vec<String> = changes.iter().map(|c| change_details(c)).collect();
    let findings = list(&doc["metric_consistency"], "findings");
    if !findings.is_empty() {
        let mut body = String::new();
        for f in findings {
            body.push_str(&format!("- {}\n", cell(text(f, "summary"), 300)));
        }
        sections.push(details(
            &format!("Metric consistency: {}", plural(findings.len(), "finding")),
            &body,
        ));
    }
    let unmatched = list(doc, "unmatched_external_consumers");
    if !unmatched.is_empty() {
        let mut body = String::new();
        for u in unmatched.iter().take(30) {
            body.push_str(&format!(
                "- {} ({}) reads `{}`\n",
                code_cell(text(u, "consumer"), 80),
                cell(text(u, "type"), 30),
                cell(text(u, "table"), 80)
            ));
        }
        sections.push(details(
            &format!("Readers of tables in neither snapshot: {}", unmatched.len()),
            &body,
        ));
    }
    assemble(
        head,
        &sections,
        left_out_rows,
        &Closing {
            row: "model",
            schema: "kumosql/change-report/v1",
            command: "kumosql change-report",
            link,
            limit,
        },
    )
}

fn change_details(c: &Value) -> String {
    let mut body = String::new();
    let v = &c["verification"];
    body.push_str(&format!(
        "- Verification: **{}**{}\n",
        cell(text(v, "label"), 30),
        match text(v, "reason") {
            "" => String::new(),
            reason => format!(" - {}", cell(reason, 300)),
        }
    ));
    if let Some(evidence) = c.get("class_evidence") {
        body.push_str(&format!(
            "- Class **{}**: {}\n",
            class_label(class_of(c)),
            cell(text(evidence, "reason"), 300)
        ));
    }
    if let Some(file) = c.get("file").and_then(Value::as_str) {
        match c.get("line").and_then(Value::as_u64) {
            Some(line) => body.push_str(&format!("- Source: `{}:{line}`\n", cell(file, 200))),
            None => body.push_str(&format!("- Source: `{}`\n", cell(file, 200))),
        }
    }
    if let Some(contract) = c.get("contract") {
        for (key, label) in [
            ("columns_added", "Columns added"),
            ("columns_removed", "Columns removed"),
            ("lineage_changed", "Lineage changed"),
            ("reads_added", "Reads added"),
            ("reads_removed", "Reads removed"),
        ] {
            let items = strings(contract, key);
            if !items.is_empty() {
                body.push_str(&format!("- {label}: {}\n", names(&items, 12)));
            }
        }
        if contract["columns_reordered"].as_bool() == Some(true) {
            body.push_str("- Columns reordered\n");
        }
    }
    let definition = strings(c, "definition_changed");
    if !definition.is_empty() {
        body.push_str(&format!(
            "- Definition changed: {}\n",
            names(&definition, 12)
        ));
    }
    let consumers = strings(&c["consumers"], "models");
    if !consumers.is_empty() {
        body.push_str(&format!(
            "- Downstream models ({}{}): {}\n",
            consumers.len(),
            if c["consumers"]["complete"].as_bool().unwrap_or(true) {
                ""
            } else {
                ", incomplete"
            },
            names(&consumers, 12)
        ));
    }
    for m in list(&c["overlaps"], "matches").iter().take(5) {
        body.push_str(&format!(
            "- Overlaps with {} ({})\n",
            code_cell(text(m, "table"), 80),
            cell(text(m, "kind"), 40)
        ));
    }
    let external = list(c, "external_consumers");
    for e in external.iter().take(20) {
        let columns = strings(e, "affected_columns");
        body.push_str(&format!(
            "- External consumer {} ({}): {}{}\n",
            code_cell(text(e, "consumer"), 80),
            cell(text(e, "type"), 30),
            cell(text(e, "reason"), 60),
            if columns.is_empty() {
                String::new()
            } else {
                format!("; columns {}", names(&columns, 8))
            }
        ));
    }
    if external.len() > 20 {
        body.push_str(&format!(
            "- ... and {} more external consumer(s) in the JSON report\n",
            external.len() - 20
        ));
    }
    details(
        &format!(
            "{} - {}",
            cell(text(c, "model"), 80),
            class_label(class_of(c))
        ),
        &body,
    )
}

fn change_rules() -> Vec<SarifRule> {
    let rule = |id: &str, short: &str, level: &str| SarifRule {
        id: id.into(),
        name: pascal(id),
        short: short.into(),
        full: None,
        level: level.into(),
    };
    vec![
        rule(
            "change-report/behavior-change",
            "The change alters what a model returns",
            "warning",
        ),
        rule(
            "change-report/unclassified-change",
            "A changed model the analysis could not classify",
            "note",
        ),
        rule(
            "change-report/model-removed",
            "A model was removed; its readers may break",
            "warning",
        ),
        rule(
            "change-report/external-consumer",
            "A reader outside the project is affected by the change",
            "warning",
        ),
        rule(
            "change-report/metric-consistency",
            "A metric is new or now defined differently from the rest of its cluster",
            "warning",
        ),
    ]
}

fn change_report_sarif(doc: &Value) -> Value {
    let mut results = Vec::new();
    let mut without_file = 0usize;
    let mut files: BTreeMap<&str, SarifLocation> = BTreeMap::new();
    for c in list(doc, "changes") {
        let model = text(c, "model");
        let location = c.get("file").and_then(Value::as_str).map(|f| {
            SarifLocation::new(f, c.get("line").and_then(Value::as_u64).map(|l| l as u32))
        });
        if let Some(l) = &location {
            files.insert(model, l.clone());
        }
        let mut found: Vec<(&str, &str, String)> = Vec::new();
        let kind = text(c, "kind");
        let reason = cell(text(&c["class_evidence"], "reason"), 300);
        if kind == "removed" {
            found.push((
                "change-report/model-removed",
                "warning",
                format!(
                    "{model} was removed; {} downstream model(s) read it",
                    list(&c["consumers"], "models").len()
                ),
            ));
        }
        match text(c, "class") {
            "behavior_change" => found.push((
                "change-report/behavior-change",
                "warning",
                format!("{model}: behavior change. {reason}"),
            )),
            "unclassified" => found.push((
                "change-report/unclassified-change",
                "note",
                format!("{model}: the change could not be classified. {reason}"),
            )),
            _ => {}
        }
        let external = list(c, "external_consumers");
        if !external.is_empty() {
            let consumers: Vec<String> = external
                .iter()
                .map(|e| cell(text(e, "consumer"), 60))
                .collect();
            found.push((
                "change-report/external-consumer",
                "warning",
                format!(
                    "{model} reaches {} external consumer(s): {}{}",
                    external.len(),
                    consumers
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    if external.len() > 5 { ", ..." } else { "" }
                ),
            ));
        }
        for (rule_id, level, message) in found {
            let Some(l) = &location else {
                without_file += 1;
                continue;
            };
            results.push(SarifResult {
                rule_id: rule_id.into(),
                level: level.into(),
                message,
                fingerprint: Some(("kumosqlChange/v1".into(), format!("{rule_id}|{model}"))),
                properties: Some(json!({"model": model, "kind": kind, "class": text(c, "class")})),
                locations: vec![l.clone()],
                related: vec![],
            });
        }
    }
    for f in list(&doc["metric_consistency"], "findings") {
        let metric = &f["metric"];
        let model = text(metric, "model");
        let Some(l) = files.get(model) else {
            without_file += 1;
            continue;
        };
        results.push(SarifResult {
            rule_id: "change-report/metric-consistency".into(),
            level: "warning".into(),
            message: cell(text(f, "summary"), 300),
            fingerprint: Some((
                "kumosqlChange/v1".into(),
                format!(
                    "metric|{}|{model}|{}",
                    text(f, "cluster"),
                    text(metric, "column")
                ),
            )),
            properties: Some(json!({"cluster": text(f, "cluster"), "kind": text(f, "kind")})),
            locations: vec![l.clone()],
            related: vec![],
        });
    }
    sort_results(&mut results);
    finish_sarif(&change_rules(), &results, without_file)
}

// ================================================================== untangle

fn untangle_markdown(doc: &Value, limit: usize, link: Option<&str>) -> String {
    let mut head = String::from("## KumoSQL untangle\n\n");
    let models = list(doc, "models").len();
    let findings = list(doc, "findings");
    head.push_str(&format!(
        "Score **{}** over {}; {} listed{}.\n\n",
        number(doc["total_score"].as_f64().unwrap_or(0.0)),
        plural(models, "model"),
        plural(findings.len(), "finding"),
        match doc["findings_summary"]["total"].as_u64() {
            Some(total) if total as usize != findings.len() => format!(" of {total}"),
            _ => String::new(),
        }
    ));
    let compare = doc.get("compare_report").filter(|c| c.is_object());
    if let Some(diff) = doc.get("diff").filter(|d| d.is_object()) {
        let delta = diff["total_delta"].as_f64().unwrap_or(0.0);
        head.push_str(&format!(
            "Compared: {} to {} ({}, {}).\n\n",
            number(diff["before_total"].as_f64().unwrap_or(0.0)),
            number(diff["after_total"].as_f64().unwrap_or(0.0)),
            signed(delta),
            if diff["improved"].as_bool() == Some(true) {
                "improved"
            } else if delta > 0.0 {
                "regressed"
            } else {
                "unchanged"
            },
        ));
    }
    let after: BTreeMap<&str, f64> = compare
        .map(|c| list(c, "axes"))
        .unwrap_or(&[])
        .iter()
        .map(|a| (text(a, "axis"), a["weighted_total"].as_f64().unwrap_or(0.0)))
        .collect();
    let mut axes: Vec<&Value> = list(doc, "axes").iter().collect();
    axes.sort_by_key(|a| text(a, "axis"));
    let rows: Vec<Vec<String>> = axes
        .iter()
        .map(|a| {
            let name = text(a, "axis");
            let before = a["weighted_total"].as_f64().unwrap_or(0.0);
            let mut row = vec![
                name.to_string(),
                number(a["weight"].as_f64().unwrap_or(1.0)),
                number(before),
            ];
            if compare.is_some() {
                let now = after.get(name).copied().unwrap_or(0.0);
                row.push(number(now));
                row.push(signed(now - before));
            }
            row
        })
        .collect();
    if !rows.is_empty() {
        let headers: &[&str] = if compare.is_some() {
            &["Axis", "Weight", "Before", "After", "Delta"]
        } else {
            &["Axis", "Weight", "Score"]
        };
        head.push_str(&table(headers, &rows));
        head.push('\n');
    }
    if let Some(cycles) = doc.get("cycles").filter(|c| c.is_object()) {
        head.push_str(&format!(
            "Dependency cycles: {} true, {} benign.\n\n",
            list(cycles, "true_cycles").len(),
            list(cycles, "benign").len()
        ));
    }
    let mut by_kind: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for f in findings {
        by_kind.entry(text(f, "kind")).or_default().push(f);
    }
    let mut sections = Vec::new();
    for (kind, items) in &by_kind {
        let mut body = String::new();
        for f in items.iter().take(25) {
            body.push_str(&format!(
                "- {} (penalty {}): {}\n",
                names(&strings(f, "models"), 4),
                number(f["penalty"].as_f64().unwrap_or(0.0)),
                cell(text(f, "detail"), 200)
            ));
        }
        if items.len() > 25 {
            body.push_str(&format!(
                "- ... and {} more in the JSON report\n",
                items.len() - 25
            ));
        }
        sections.push(details(&format!("{kind}: {}", items.len()), &body));
    }
    let deltas = list(&doc["diff"], "group_deltas");
    if !deltas.is_empty() {
        let rows: Vec<Vec<String>> = deltas
            .iter()
            .take(30)
            .map(|d| {
                vec![
                    cell(text(d, "by"), 20),
                    code_cell(text(d, "group"), 60),
                    number(d["before_score"].as_f64().unwrap_or(0.0)),
                    number(d["after_score"].as_f64().unwrap_or(0.0)),
                    signed(d["delta"].as_f64().unwrap_or(0.0)),
                ]
            })
            .collect();
        sections.push(details(
            "Score change per group",
            &table(&["By", "Group", "Before", "After", "Delta"], &rows),
        ));
    }
    assemble(
        head,
        &sections,
        0,
        &Closing {
            row: "finding",
            schema: "kumosql/untangle/v1",
            command: "kumosql untangle",
            link,
            limit,
        },
    )
}

const UNTANGLE_KINDS: [(&str, &str, &str); 10] = [
    (
        "exact_duplicate",
        "warning",
        "The same SELECT appears in several models",
    ),
    (
        "near_duplicate",
        "warning",
        "Nearly the same SELECT appears in several models",
    ),
    (
        "repeated_expression",
        "warning",
        "The same expression is repeated in several models",
    ),
    (
        "repeated_case_ladder",
        "warning",
        "The same CASE ladder is repeated in several models",
    ),
    (
        "shared_join_shape",
        "note",
        "Several models join the same tables the same way",
    ),
    (
        "wrapper_model",
        "note",
        "A model only reshapes another model",
    ),
    ("report_chain", "warning", "Reports are built on reports"),
    (
        "diamond_drift",
        "warning",
        "Two branches of a diamond filter the shared rows differently",
    ),
    (
        "excess_depth",
        "warning",
        "A chain of models is deeper than the threshold",
    ),
    ("orphan_model", "note", "Nothing reads this model"),
];

fn untangle_sarif(doc: &Value) -> Value {
    let paths: BTreeMap<&str, &str> = list(doc, "models")
        .iter()
        .filter_map(|m| Some((text(m, "model"), m.get("path")?.as_str()?)))
        .collect();
    let rules: Vec<SarifRule> = UNTANGLE_KINDS
        .iter()
        .map(|(kind, level, short)| SarifRule {
            id: format!("untangle/{kind}"),
            name: pascal(kind),
            short: (*short).into(),
            full: None,
            level: (*level).into(),
        })
        .collect();
    let mut results = Vec::new();
    let mut without_file = 0usize;
    for f in list(doc, "findings") {
        let kind = text(f, "kind");
        let models = strings(f, "models");
        let mut locations: Vec<SarifLocation> = Vec::new();
        for m in &models {
            if let Some(path) = paths.get(m.as_str()) {
                let l = SarifLocation::new(path, None);
                if !locations.contains(&l) {
                    locations.push(l);
                }
            }
        }
        if locations.is_empty() {
            without_file += 1;
            continue;
        }
        let level = UNTANGLE_KINDS
            .iter()
            .find(|(k, _, _)| *k == kind)
            .map_or("warning", |(_, level, _)| level);
        let primary = locations.remove(0);
        results.push(SarifResult {
            rule_id: format!("untangle/{kind}"),
            level: level.into(),
            message: format!(
                "{}: {}",
                names_plain(&models, 4),
                cell(text(f, "detail"), 300)
            ),
            fingerprint: f
                .get("fingerprint")
                .and_then(Value::as_str)
                .map(|p| ("kumosqlFinding/v1".to_string(), p.to_string())),
            properties: Some(json!({"kind": kind, "penalty": f["penalty"], "models": models})),
            locations: vec![primary],
            related: locations
                .into_iter()
                .take(10)
                .map(|l| (l, "also affected".to_string()))
                .collect(),
        });
    }
    sort_results(&mut results);
    finish_sarif(&rules, &results, without_file)
}

// ================================================================== project-checks

fn finding_place(f: &Value) -> Option<(String, Option<u32>)> {
    let join = &f["join_key"];
    if let Some(file) = join.get("file").and_then(Value::as_str) {
        return Some((file.to_string(), join["line"].as_u64().map(|l| l as u32)));
    }
    f.get("file")
        .and_then(Value::as_str)
        .map(|file| (file.to_string(), None))
}

fn project_checks_markdown(doc: &Value, limit: usize, link: Option<&str>) -> String {
    let findings = list(doc, "findings");
    let mut head = String::from("## KumoSQL project checks\n\n");
    if findings.is_empty() {
        head.push_str("No finding.\n\n");
    } else {
        head.push_str(&format!("{}.\n\n", plural(findings.len(), "finding")));
    }
    let mut summary: Vec<&Value> = list(doc, "summary")
        .iter()
        .filter(|s| s["count"].as_u64().unwrap_or(0) > 0)
        .collect();
    summary.sort_by_key(|s| text(s, "check"));
    let rows: Vec<Vec<String>> = summary
        .iter()
        .map(|s| {
            vec![
                code_cell(text(s, "check"), 60),
                s["count"].as_u64().unwrap_or(0).to_string(),
                cell(text(s, "what"), 150),
            ]
        })
        .collect();
    let mut left_out_rows = 0;
    if !rows.is_empty() {
        let (t, left) = table_within(&["Check", "Findings", "Meaning"], &rows, limit / 2);
        head.push_str(&t);
        head.push('\n');
        left_out_rows = left;
    }
    let mut sections = Vec::new();
    for s in &summary {
        let check = text(s, "check");
        let mut items: Vec<&Value> = findings
            .iter()
            .filter(|f| text(f, "check") == check)
            .collect();
        items.sort_by_key(|f| {
            (
                finding_place(f),
                text(f, "table").to_string(),
                text(f, "line").to_string(),
            )
        });
        let mut body = format!("Fix: {}\n\n", cell(text(s, "fix"), 300));
        for f in items.iter().take(30) {
            let place = match finding_place(f) {
                Some((file, Some(line))) => format!("`{}:{line}` ", cell(&file, 200)),
                Some((file, None)) => format!("`{}` ", cell(&file, 200)),
                None => String::new(),
            };
            body.push_str(&format!("- {place}{}\n", cell(text(f, "line"), 300)));
        }
        if items.len() > 30 {
            body.push_str(&format!(
                "- ... and {} more in the JSON report\n",
                items.len() - 30
            ));
        }
        sections.push(details(&format!("{check}: {}", items.len()), &body));
    }
    assemble(
        head,
        &sections,
        left_out_rows,
        &Closing {
            row: "check",
            schema: "kumosql/project-checks/v1",
            command: "kumosql project-checks",
            link,
            limit,
        },
    )
}

fn project_checks_level(f: &Value) -> &'static str {
    match f["join_key"]["severity"].as_str() {
        Some("error") => "error",
        Some(_) => "warning",
        None => match text(f, "check") {
            "partition_filter_required" | "declared_and_built" | "defined_twice" => "error",
            "ratio_reaggregated" | "partition_check_incomplete" | "time_zone_default" => "note",
            _ => "warning",
        },
    }
}

fn project_checks_sarif(doc: &Value) -> Value {
    let mut rules: Vec<SarifRule> = list(doc, "summary")
        .iter()
        .map(|s| SarifRule {
            id: text(s, "check").to_string(),
            name: pascal(text(s, "check")),
            short: cell(text(s, "what"), 200),
            full: Some(format!("Fix: {}", cell(text(s, "fix"), 400))),
            level: "warning".into(),
        })
        .collect();
    let mut results = Vec::new();
    let mut without_file = 0usize;
    for f in list(doc, "findings") {
        let Some((file, line)) = finding_place(f) else {
            without_file += 1;
            continue;
        };
        let check = text(f, "check");
        if !rules.iter().any(|r| r.id == check) {
            rules.push(SarifRule {
                id: check.to_string(),
                name: pascal(check),
                short: check.to_string(),
                full: None,
                level: "warning".into(),
            });
        }
        results.push(SarifResult {
            rule_id: check.to_string(),
            level: project_checks_level(f).into(),
            message: cell(text(f, "line"), 400),
            fingerprint: Some((
                "kumosqlProjectCheck/v1".into(),
                format!(
                    "{check}|{}|{}",
                    text(f, "table"),
                    strings(f, "related").join(",")
                ),
            )),
            properties: Some(json!({"table": text(f, "table")})),
            locations: vec![SarifLocation::new(&file, line)],
            related: vec![],
        });
    }
    sort_results(&mut results);
    finish_sarif(&rules, &results, without_file)
}
