//! `clean_query`: tidy a query with KumoSQL's verified rewrites, and say only what changed.
//!
//! The cleanup rules (`remove_trivial_predicates`, `remove_redundant_parentheses`,
//! `deduplicate_ctes`, `remove_unused_ctes`, `remove_redundant_distinct`, and on request
//! `inline_single_use_ctes`) behind one call. Every change is checked by the equivalence prover and
//! an independent checker. The answer is a small unified diff (one line of context), not the whole
//! query; for a short draft the cleaned text itself is included.
//!
//! * `cleaned`: something changed and every change was proven to keep the query's meaning;
//! * `already_clean`: the rules found nothing to change;
//! * `unproven`: something would change but a proof was not established: **no diff is offered**;
//! * `cannot_clean`: the text does not parse, a rule failed, or the time cap was reached.
//!
//! Read-only: the file a `table` is read from is never written.

use std::path::PathBuf;

use similar::TextDiff;

use crate::answer::{clip, Answer, Listing, ToolError};
use crate::project::Project;
use crate::registry::{boolean, integer, string, Args, Tool};
use crate::tools::compare::{run_capped, time_limit, MAX_SECONDS};

const MAX_TEXT: usize = 100_000;
const DEFAULT_SECONDS: i64 = 20;
const PAGE: usize = 60;
const INLINE_LIMIT: usize = 1200;
pub const SAFE_RULES: &[&str] = &[
    "remove_trivial_predicates",
    "remove_redundant_parentheses",
    "deduplicate_ctes",
    "remove_unused_ctes",
    "remove_redundant_distinct",
];

pub fn tool() -> Tool {
    Tool {
        name: "clean_query",
        title: "Clean up a query",
        description: "Tidy a query with KumoSQL's verified rewrites (always-true filters, redundant parentheses, duplicate or unused CTEs, \
redundant DISTINCT; single-use CTE inlining only on request) and get back a small diff of what changed, each change proven to keep the \
query's meaning. Pass sql (a draft) or table (a model of the project, read from its file; the file is never written). A change that \
cannot be proven is reported, never offered.",
        properties: vec![
            ("sql", string("The query text to clean (a draft; Dataform ${...} is left as written).")),
            ("table", string("Instead of sql: a model of the project, whose own file is cleaned.")),
            ("inline_ctes", boolean("Also inline CTEs used once as subqueries (reprints the query; default false).")),
            ("time_limit", integer(&format!("Seconds the proofs may take (default {DEFAULT_SECONDS}, from 1 to {MAX_SECONDS})."))),
        ],
        required: &[],
        open_world: false,
        run,
        assets: None,
    }
}

/// What the diagnostics a rule leaves mean for an agent.
fn explain(code: &str) -> &'static str {
    match code {
        "sqlx_expression_kept" => "a ${...} expression other than ref(), resolve() or self() compiles to arbitrary SQL, so the rule does not touch that statement",
        "pipe_syntax_kept" => "pipe syntax (|>) is read through a translation, so it is not rewritten",
        "templated_sql_kept" => "a Jinja tag ({{ ... }}) is not SQL, so it is not rewritten",
        "recovered_parse" => "the text only parsed in recovery mode",
        _ => "see the rule diagnostics of the rewrite rules",
    }
}

/// The rules to apply, in the product's canonical order.
pub fn chosen_rules(inline_ctes: bool) -> Vec<String> {
    kumosql_rewrite::canonical_rule_order()
        .into_iter()
        .filter(|r| {
            SAFE_RULES.contains(&r.as_str()) || (inline_ctes && r == "inline_single_use_ctes")
        })
        .collect()
}

/// A unified diff with one line of context, whitespace kept, paths written with `/`.
pub fn unified(before: &str, after: &str, name: &str) -> Vec<String> {
    // both texts end in a newline, so the diff carries no "no newline at end of file" markers
    let end = |t: &str| {
        if t.ends_with('\n') {
            t.to_string()
        } else {
            format!("{t}\n")
        }
    };
    let (before, after) = (end(before), end(after));
    let diff = TextDiff::from_lines(&before, &after);
    let text = diff
        .unified_diff()
        .context_radius(1)
        .header(&format!("a/{name}"), &format!("b/{name}"))
        .to_string();
    text.lines().map(str::to_string).collect()
}

/// The file text of model `key` and its path in the project; a refusal when it cannot be read from
/// inside the project folder.
fn model_text(p: &Project, key: &str) -> Result<(String, String), ToolError> {
    let Some(model) = p.pipeline.models.get(key) else {
        return Err(ToolError::new(format!(
            "{} is a source: the project does not build it, so it has no query to clean",
            crate::reasons::bare(key)
        )));
    };
    let (Some(path), Some(root)) = (&model.path, p.root()) else {
        return Err(
            ToolError::new("this project's files are not available to read")
                .with_next("Pass the query as sql=... instead."),
        );
    };
    let shown = crate::reasons::posix(path);
    let full: PathBuf = root.join(&shown);
    if !crate::cache::is_inside(&full, root) || !full.is_file() {
        return Err(ToolError::new(format!(
            "cannot read {} from the project folder",
            clip(&shown, 80)
        ))
        .with_next("Pass the query as sql=... instead."));
    }
    let bytes = std::fs::read(&full)
        .map_err(|_| ToolError::new(format!("cannot read {}", clip(&shown, 80))))?;
    Ok((kumosql_pipeline::decode_text(&bytes), shown))
}

struct Cleaned {
    sql: String,
    success: bool,
    status: String,
    changes: Vec<(String, usize)>,
    reasons: Vec<String>,
    left_as_written: Vec<String>,
}

fn clean_text(text: &str, rules: &[String]) -> Result<Cleaned, String> {
    let result = kumosql_rewrite::apply_rules(rules, text).map_err(|e| e.to_string())?;
    let mut reasons: Vec<String> = Vec::new();
    for detail in &result.verification.details {
        let text = clip(
            detail.split_once(": ").map(|(_, r)| r).unwrap_or(detail),
            200,
        );
        if !reasons.contains(&text) {
            reasons.push(text);
        }
    }
    reasons.truncate(3);
    if reasons.is_empty() && !result.success() {
        reasons.push(clip(&result.verification.reason, 200));
    }
    let mut left = Vec::new();
    for step in &result.steps {
        for d in &step.diagnostics {
            if !left.contains(&d.code) {
                left.push(d.code.clone());
            }
        }
    }
    Ok(Cleaned {
        success: result.success(),
        status: result.verification.status.as_str().to_string(),
        changes: result
            .steps
            .iter()
            .filter(|s| s.changes > 0)
            .map(|s| (s.rule.clone(), s.changes))
            .collect(),
        reasons,
        left_as_written: left,
        sql: result.sql,
    })
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let (sql, table) = (args.str("sql"), args.str("table"));
    if sql.is_some() == table.is_some() {
        return Err(ToolError::new("pass exactly one of sql and table")
            .with_next("sql=... cleans a draft; table=... cleans a model's own file."));
    }
    let seconds = time_limit(args, DEFAULT_SECONDS)?;
    let (text, name) = match table {
        Some(t) => {
            let key = p.need_table(t)?;
            model_text(p, &key)?
        }
        None => (sql.unwrap_or_default().to_string(), "draft.sql".to_string()),
    };
    if text.len() > MAX_TEXT {
        return Err(ToolError::new(
            "the query is too long (100,000 characters at most)",
        ));
    }
    let rules = chosen_rules(args.flag("inline_ctes"));
    let began = std::time::Instant::now();
    let (input, chosen) = (text.clone(), rules.clone());
    let outcome = run_capped(seconds, move || clean_text(&input, &chosen));
    let took = began.elapsed().as_secs_f64();
    let mut answer = Answer::new("");
    answer.count("seconds", (took * 10.0).round() / 10.0);
    answer.count("rules_tried", rules.len());
    let out = match outcome {
        Ok(Ok(out)) => out,
        Ok(Err(error)) => {
            answer.summary = format!("Cannot clean: {}.", clip(&error, 160));
            answer.field("verdict", "cannot_clean");
            answer.unknown(
                "whether the rules change anything safely",
                "the rewrite stopped with an error",
            );
            answer.next(
                "Fix the syntax and ask again; the text must be one SELECT or a Dataform file.",
            );
            return Ok(answer);
        }
        Err(failure) => {
            answer.summary = if failure == "timeout" {
                format!("Cannot clean: the check did not finish in {seconds} s.")
            } else {
                "Cannot clean: the check failed.".into()
            };
            answer.field("verdict", "cannot_clean");
            answer.unknown(
                "whether the rules change anything safely",
                if failure == "timeout" {
                    "no result within the time cap"
                } else {
                    "the rewrite stopped with an error"
                },
            );
            answer.next(format!(
                "Pass a larger time_limit (at most {MAX_SECONDS}) or clean a smaller piece."
            ));
            return Ok(answer);
        }
    };
    let changed = out.sql != text;
    if changed && out.success {
        let diff = unified(&text, &out.sql, &name);
        let total: usize = out.changes.iter().map(|(_, n)| n).sum();
        answer.summary = format!(
            "Cleaned: {total} change{}, every one proven to keep the query's meaning.",
            crate::answer::plural(total)
        );
        answer.field("verdict", "cleaned");
        answer.field(
            "changes",
            out.changes
                .iter()
                .map(|(r, n)| format!("{r} x{n}"))
                .collect::<Vec<_>>(),
        );
        answer.count("diff_lines", diff.len());
        // lines are kept as written (indentation included): a diff that cannot be applied is of no use
        let listing = Listing::page(&diff, args.offset(), PAGE).primary();
        answer.list("diff", listing);
        if sql.is_some() && out.sql.chars().count() <= INLINE_LIMIT {
            answer.field("cleaned_sql", out.sql.as_str());
            answer.next("Apply the diff to the original, or take cleaned_sql.");
        } else {
            answer.next("Apply the diff to the original; nothing was written.");
        }
    } else if !changed && out.success {
        answer.field("verdict", "already_clean");
        if out.left_as_written.is_empty() {
            answer.summary = "Already clean: the rules found nothing to change.".into();
        } else {
            answer.summary = "Nothing changed, but some rules left the text as written.".into();
            answer.unknown(
                "whether the text is clean",
                format!(
                    "rules left it as written ({}): {}",
                    out.left_as_written.join(", "),
                    explain(&out.left_as_written[0])
                ),
            );
        }
        answer.next("check_query looks for ties and join fan-out, which cleanup does not touch.");
    } else if changed {
        answer.summary = "A change is possible but could not be proven to keep the query's meaning, so none is offered.".into();
        answer.field("verdict", "unproven");
        let reason = if out.reasons.is_empty() {
            out.status.clone()
        } else {
            out.reasons.join("; ")
        };
        answer.unknown("whether the rewrite keeps the query's meaning", reason);
        answer.next("Edit the query by hand and use compare_queries to check the edit.");
    } else {
        answer.summary = "Cannot clean: a rule could not run on this text.".into();
        answer.field("verdict", "cannot_clean");
        let reason = if out.reasons.is_empty() {
            out.status.clone()
        } else {
            out.reasons.join("; ")
        };
        answer.unknown("whether the rules apply", reason);
        answer
            .next("Fix the syntax and ask again; the text must be one SELECT or a Dataform file.");
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_have_one_line_of_context() {
        let diff = unified(
            "SELECT a\nFROM t\nWHERE 1 = 1 AND a > 2\nORDER BY a\n",
            "SELECT a\nFROM t\nWHERE a > 2\nORDER BY a\n",
            "draft.sql",
        );
        assert_eq!(diff[0], "--- a/draft.sql");
        assert_eq!(diff[1], "+++ b/draft.sql");
        assert!(diff.iter().any(|l| l == "-WHERE 1 = 1 AND a > 2"));
        assert!(diff.iter().any(|l| l == "+WHERE a > 2"));
        assert!(!diff.iter().any(|l| l == " SELECT a"), "{diff:?}");
    }

    #[test]
    fn safe_rules_in_canonical_order() {
        let rules = chosen_rules(false);
        assert_eq!(rules.len(), SAFE_RULES.len());
        assert!(chosen_rules(true).contains(&"inline_single_use_ctes".to_string()));
    }
}
