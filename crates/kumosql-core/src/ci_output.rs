//! Output for pull requests: size-capped Markdown and SARIF 2.1.0.
//!
//! One set of building blocks for every command that prints a pull request comment or a code
//! scanning file: `change-report`, `untangle`, `project-checks`, `metrics consistency` and the
//! redacted `ci-check` comment. Nothing here reads a file or the network: the commands pass in
//! finished text and findings, and the output depends on them only (no clock, no absolute path).
//!
//! # Markdown
//!
//! A report is a head (a summary line and a table), a list of sections (each a self-contained
//! block, usually a `<details>` element) and a closing sentence that links the full JSON document.
//! [`fit_sections`] adds sections in order until the next one would pass the size limit and
//! leaves the rest out whole: a table row or a section is never cut in the middle. The caller
//! then says how many were left out ([`truncation_note`]) and ends with [`json_link_sentence`].
//!
//! # SARIF
//!
//! [`sarif_document`] writes version `2.1.0` with one run: the `kumosql` driver, its rules sorted
//! by id, and the results in the order given. A location is a project-relative path with forward
//! slashes and, when the line is known, a 1-based start line. The `$schema` member is a constant
//! string; nothing is fetched.

use std::collections::BTreeMap;

use serde_json::{json, Value};

/// The most characters of a Markdown report by default. GitHub rejects a comment above 65,536
/// characters; this leaves room for text a workflow adds around it.
pub const DEFAULT_MAX_CHARS: usize = 60_000;
/// The smallest limit accepted: below it not even a head and the closing sentence fit.
pub const MIN_MAX_CHARS: usize = 200;
/// The SARIF version written.
pub const SARIF_VERSION: &str = "2.1.0";
/// The `$schema` member of a SARIF document (written, never fetched).
pub const SARIF_SCHEMA_URL: &str = "https://json.schemastore.org/sarif-2.1.0.json";
/// Where the tool is described in SARIF.
pub const TOOL_INFORMATION_URI: &str = "https://github.com/wojoe-444/KumoSQL-Rust";

/// Room kept for the closing lines by [`fit_sections`] callers.
pub const FOOTER_RESERVE: usize = 700;

// ================================================================== Markdown text helpers

/// `text` cut to `limit` characters, ending in `...` when it was cut.
pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// Text safe inside a code span and a table cell: no backticks, pipes or line breaks, clipped.
pub fn cell(text: &str, limit: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| match c {
            '`' => '\'',
            '|' => '/',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    clip(&flat, limit)
}

/// `cell` inside a code span.
pub fn code_cell(text: &str, limit: usize) -> String {
    format!("`{}`", cell(text, limit))
}

/// A URL made safe as the target of a Markdown link.
pub fn link_target(url: &str) -> String {
    url.replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
}

/// A Markdown table. Cells are written as given: pass them through [`cell`] first.
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = format!("| {} |\n", headers.join(" | "));
    out.push_str(&format!("|{}\n", "---|".repeat(headers.len())));
    for row in rows {
        out.push_str(&format!("| {} |\n", row.join(" | ")));
    }
    out
}

/// A collapsible block: a one-line summary and a body.
pub fn details(summary: &str, body: &str) -> String {
    format!(
        "<details>\n<summary>{}</summary>\n\n{}\n</details>\n\n",
        cell(summary, 200),
        body.trim_end()
    )
}

/// What [`fit_sections`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fitted {
    /// The head and every section that fit.
    pub text: String,
    /// How many sections are in `text`.
    pub shown: usize,
}

/// `head` followed by as many of `sections`, in order, as keep the text, with `reserve`
/// characters for the closing lines, within `limit`. The first section that does not fit ends the
/// list: the rest are left out whole.
pub fn fit_sections(head: String, sections: &[String], limit: usize, reserve: usize) -> Fitted {
    let mut text = head;
    let mut shown = 0usize;
    let mut used = text.chars().count();
    for section in sections {
        let size = section.chars().count();
        if used + size + reserve > limit {
            break;
        }
        text.push_str(section);
        used += size;
        shown += 1;
    }
    Fitted { text, shown }
}

/// The reserve to pass to [`fit_sections`] for `limit`.
pub fn reserve_for(limit: usize) -> usize {
    FOOTER_RESERVE.min(limit / 2)
}

/// The note that sections were left out: `left_out` of `what` (a singular noun, "cluster").
pub fn truncation_note(left_out: usize, what: &str) -> String {
    format!(
        "_Output truncated to fit a pull request comment: {left_out} more {what}(s) are not shown._\n\n"
    )
}

/// The sentence that names the full report: a link to `link` when given, else the JSON document
/// and the command that writes it.
pub fn json_link_sentence(schema: &str, command: &str, link: Option<&str>) -> String {
    match link {
        Some(url) => format!("Full report: [{schema} JSON]({}).\n", link_target(url)),
        None => format!(
            "The full report is the `{schema}` JSON document: run `{command} --format json`.\n"
        ),
    }
}

/// `text` cut to `limit` characters if it is longer (the last resort: a caller that fits its
/// sections never reaches it).
pub fn hard_limit(text: String, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text;
    }
    let mut out: String = text.chars().take(limit.saturating_sub(40)).collect();
    out.push_str("\n\n_Output truncated._\n");
    out
}

/// `text` cut to `limit` characters at the last complete line, with `note` appended.
pub fn cap_at_line(text: String, limit: usize, note: &str) -> String {
    if text.chars().count() <= limit {
        return text;
    }
    let keep: String = text
        .chars()
        .take(limit.saturating_sub(note.chars().count()))
        .collect();
    let cut = keep
        .rsplit_once('\n')
        .map(|(head, _)| head.to_string())
        .unwrap_or(keep);
    cut + note
}

// ================================================================== SARIF

/// A SARIF rule (a kind of finding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SarifRule {
    pub id: String,
    pub name: String,
    pub short: String,
    pub full: Option<String>,
    /// `error`, `warning` or `note`.
    pub level: String,
}

/// A place in a file. `line` is 1-based; without one the finding is about the whole file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SarifLocation {
    pub uri: String,
    pub line: Option<u32>,
}

impl SarifLocation {
    /// A location with the path normalized to forward slashes.
    pub fn new(path: &str, line: Option<u32>) -> Self {
        SarifLocation {
            uri: path.replace('\\', "/"),
            line: line.map(|l| l.max(1)),
        }
    }

    fn to_json(&self) -> Value {
        let mut physical = json!({
            "artifactLocation": {"uri": self.uri, "uriBaseId": "%SRCROOT%"}
        });
        if let Some(line) = self.line {
            physical["region"] = json!({"startLine": line});
        }
        json!({"physicalLocation": physical})
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq)]
pub struct SarifResult {
    pub rule_id: String,
    /// `error`, `warning` or `note`.
    pub level: String,
    pub message: String,
    /// One stable id for code scanning to match a finding across runs: (name, value).
    pub fingerprint: Option<(String, String)>,
    /// Extra data, written as `properties`.
    pub properties: Option<Value>,
    pub locations: Vec<SarifLocation>,
    /// Related places, each with a short message.
    pub related: Vec<(SarifLocation, String)>,
}

impl SarifResult {
    fn sort_key(&self) -> (String, Vec<SarifLocation>, String, String) {
        (
            self.rule_id.clone(),
            self.locations.clone(),
            self.message.clone(),
            self.fingerprint
                .as_ref()
                .map(|f| f.1.clone())
                .unwrap_or_default(),
        )
    }

    fn to_json(&self) -> Value {
        let mut result = json!({
            "ruleId": self.rule_id,
            "level": self.level,
            "message": {"text": self.message},
        });
        if let Some((name, value)) = &self.fingerprint {
            let mut prints = BTreeMap::new();
            prints.insert(name.clone(), value.clone());
            result["partialFingerprints"] = json!(prints);
        }
        if let Some(properties) = &self.properties {
            result["properties"] = properties.clone();
        }
        if !self.locations.is_empty() {
            result["locations"] =
                Value::Array(self.locations.iter().map(|l| l.to_json()).collect());
        }
        if !self.related.is_empty() {
            result["relatedLocations"] = Value::Array(
                self.related
                    .iter()
                    .map(|(l, text)| {
                        let mut value = l.to_json();
                        value["message"] = json!({"text": text});
                        value
                    })
                    .collect(),
            );
        }
        result
    }
}

/// Order results by rule, file, line and message: the same findings always come out in the same
/// order, whatever order the analysis found them in.
pub fn sort_results(results: &mut [SarifResult]) {
    results.sort_by_key(SarifResult::sort_key);
}

/// A SARIF 2.1.0 document with one run. Rules are sorted by id (one entry per id); results are
/// written in the order given (see [`sort_results`]). `tool_version` is the KumoSQL version.
pub fn sarif_document(tool_version: &str, rules: &[SarifRule], results: &[SarifResult]) -> Value {
    let mut by_id: BTreeMap<&str, &SarifRule> = BTreeMap::new();
    for rule in rules {
        by_id.entry(rule.id.as_str()).or_insert(rule);
    }
    let rules: Vec<Value> = by_id
        .values()
        .map(|rule| {
            let mut value = json!({
                "id": rule.id,
                "name": rule.name,
                "shortDescription": {"text": rule.short},
                "defaultConfiguration": {"level": rule.level},
            });
            if let Some(full) = &rule.full {
                value["fullDescription"] = json!({"text": full});
            }
            value
        })
        .collect();
    json!({
        "$schema": SARIF_SCHEMA_URL,
        "version": SARIF_VERSION,
        "runs": [{
            "tool": {"driver": {
                "name": "kumosql",
                "informationUri": TOOL_INFORMATION_URI,
                "version": tool_version,
                "rules": rules,
            }},
            "results": results.iter().map(SarifResult::to_json).collect::<Vec<_>>(),
        }]
    })
}

/// Check the parts of a SARIF document that code scanning requires: version, one run, the
/// driver name, rule ids, and for every result a known rule, a level, a message and locations
/// that carry a relative URI (and, when present, a start line of at least 1). The error says
/// which member is wrong.
pub fn check_sarif_shape(doc: &Value) -> Result<(), String> {
    fn text<'a>(v: &'a Value, what: &str) -> Result<&'a str, String> {
        v.as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("{what} must be a non-empty string"))
    }
    if doc["version"] != SARIF_VERSION {
        return Err("version must be 2.1.0".into());
    }
    text(&doc["$schema"], "$schema")?;
    let runs = doc["runs"].as_array().ok_or("runs must be an array")?;
    if runs.len() != 1 {
        return Err("runs must hold exactly one run".into());
    }
    let run = &runs[0];
    let driver = &run["tool"]["driver"];
    text(&driver["name"], "tool.driver.name")?;
    let mut ids = Vec::new();
    for rule in driver["rules"].as_array().ok_or("rules must be an array")? {
        ids.push(text(&rule["id"], "rule id")?.to_string());
    }
    if ids.windows(2).any(|w| w[0] >= w[1]) {
        return Err("rules must be sorted by id, one entry per id".into());
    }
    let places = |v: &Value, what: &str| -> Result<(), String> {
        for place in v
            .as_array()
            .ok_or_else(|| format!("{what} must be an array"))?
        {
            let physical = &place["physicalLocation"];
            let uri = text(&physical["artifactLocation"]["uri"], "artifactLocation.uri")?;
            if uri.contains('\\') || uri.starts_with('/') || uri.contains(':') {
                return Err(format!(
                    "uri {uri} must be a relative path with forward slashes"
                ));
            }
            if let Some(region) = physical.get("region") {
                if region["startLine"].as_u64().is_none_or(|l| l < 1) {
                    return Err("region.startLine must be an integer of at least 1".into());
                }
            }
        }
        Ok(())
    };
    for result in run["results"]
        .as_array()
        .ok_or("results must be an array")?
    {
        let rule = text(&result["ruleId"], "ruleId")?;
        if !ids.iter().any(|id| id == rule) {
            return Err(format!("ruleId {rule} has no rule"));
        }
        if !matches!(
            result["level"].as_str(),
            Some("error" | "warning" | "note" | "none")
        ) {
            return Err("level must be error, warning, note or none".into());
        }
        text(&result["message"]["text"], "message.text")?;
        if let Some(locations) = result.get("locations") {
            places(locations, "locations")?;
        }
        if let Some(related) = result.get("relatedLocations") {
            places(related, "relatedLocations")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str) -> SarifRule {
        SarifRule {
            id: id.into(),
            name: "Name".into(),
            short: "short".into(),
            full: None,
            level: "warning".into(),
        }
    }

    fn result(rule_id: &str, uri: &str, line: Option<u32>, message: &str) -> SarifResult {
        SarifResult {
            rule_id: rule_id.into(),
            level: "warning".into(),
            message: message.into(),
            fingerprint: None,
            properties: None,
            locations: vec![SarifLocation::new(uri, line)],
            related: vec![],
        }
    }

    #[test]
    fn sections_are_cut_whole_never_mid_row() {
        let sections: Vec<String> = (0..10)
            .map(|i| format!("section {i}\n{}\n", "x".repeat(100)))
            .collect();
        let fitted = fit_sections("head\n\n".into(), &sections, 400, 50);
        assert!(fitted.shown < 10 && fitted.shown > 0);
        assert!(fitted.text.chars().count() + 50 <= 400);
        assert!(fitted.text.ends_with("x\n"));
        assert_eq!(fitted.text.matches("section ").count(), fitted.shown);
    }

    #[test]
    fn cell_removes_what_breaks_a_table() {
        assert_eq!(cell("a|b`c\nd", 20), "a/b'c d");
        assert_eq!(clip("abcdefghij", 6), "abc...");
    }

    #[test]
    fn link_sentence_links_or_names_the_artifact() {
        let linked = json_link_sentence(
            "kumosql/x/v1",
            "kumosql x",
            Some("https://e.test/a b(1).json"),
        );
        assert_eq!(
            linked,
            "Full report: [kumosql/x/v1 JSON](https://e.test/a%20b%281%29.json).\n"
        );
        let named = json_link_sentence("kumosql/x/v1", "kumosql x", None);
        assert!(named.contains("`kumosql/x/v1` JSON document") && named.contains("--format json"));
    }

    #[test]
    fn sarif_document_is_sorted_and_valid() {
        let mut results = vec![
            result("b-rule", "z/two.sqlx", Some(4), "second"),
            result("a-rule", "y\\one.sqlx", None, "first"),
            result("a-rule", "y/one.sqlx", Some(0), "first"),
        ];
        sort_results(&mut results);
        let doc = sarif_document(
            "1.2.3",
            &[rule("b-rule"), rule("a-rule"), rule("a-rule")],
            &results,
        );
        check_sarif_shape(&doc).unwrap();
        let rules = doc["runs"][0]["tool"]["driver"]["rules"]
            .as_array()
            .unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0]["id"], "a-rule");
        let out = doc["runs"][0]["results"].as_array().unwrap();
        // no line sorts before a line; backslashes became slashes
        assert_eq!(
            out[0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "y/one.sqlx"
        );
        assert!(out[0]["locations"][0]["physicalLocation"]
            .get("region")
            .is_none());
        assert_eq!(
            out[1]["locations"][0]["physicalLocation"]["region"]["startLine"],
            1
        );
        assert_eq!(doc["runs"][0]["tool"]["driver"]["version"], "1.2.3");
    }

    #[test]
    fn shape_check_rejects_a_result_without_a_rule_and_an_absolute_path() {
        let results = vec![result("missing", "a.sqlx", Some(1), "m")];
        let doc = sarif_document("1", &[rule("other")], &results);
        assert!(check_sarif_shape(&doc).unwrap_err().contains("no rule"));
        let results = vec![result("r", "/abs/a.sqlx", Some(1), "m")];
        let doc = sarif_document("1", &[rule("r")], &results);
        assert!(check_sarif_shape(&doc).is_err());
    }

    #[test]
    fn cap_at_line_cuts_at_a_line_and_adds_the_note() {
        let text = "aaaa\nbbbb\ncccc\n".to_string();
        let out = cap_at_line(text, 12, "\n_n_\n");
        assert_eq!(out, "aaaa\n_n_\n");
    }
}
