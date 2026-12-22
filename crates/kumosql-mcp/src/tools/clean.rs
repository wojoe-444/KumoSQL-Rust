//! `clean_query` and `rewrite_query`: verified edits. `format_query`: checked layout changes.
//!
//! The cleanup rules (`remove_trivial_predicates`, `remove_redundant_parentheses`,
//! `deduplicate_ctes`, `remove_unused_ctes`, `prune_unused_cte_columns`,
//! `remove_redundant_distinct`, and on request `inline_single_use_ctes`) behind one call. Every change is checked by the equivalence prover and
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

use crate::answer::{clip, render, Answer, Listing, ToolError};
use crate::project::Project;
use crate::registry::{boolean, integer, string, strings, Args, Tool};
use crate::tools::compare::{run_capped, time_limit, MAX_SECONDS};

const MAX_TEXT: usize = 100_000;
const DEFAULT_SECONDS: i64 = 20;
const PAGE: usize = 60;
pub const SAFE_RULES: &[&str] = &[
    "remove_trivial_predicates",
    "remove_redundant_parentheses",
    "deduplicate_ctes",
    "remove_unused_ctes",
    "prune_unused_cte_columns",
    "remove_redundant_distinct",
];

pub fn tool() -> Tool {
    Tool {
        name: "clean_query",
        title: "Clean up a query",
        description: "Tidy a query with KumoSQL's verified rewrites (always-true filters, redundant parentheses, duplicate or unused CTEs, unused CTE columns, \
redundant DISTINCT; single-use CTE inlining only on request) and get back a small diff of what changed, each change proven to keep the \
query's meaning. Pass sql (a draft) or table (a model of the project, read from its file; the file is never written). A change that \
cannot be proven is reported, never offered.",
        properties: vec![
            ("sql", string("Inline SQL or Dataform SQLX. No project required. References are left as written.")),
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

pub fn rewrite_tool() -> Tool {
    Tool {
        name: "rewrite_query",
        title: "Rewrite SQL or SQLX",
        description: "Apply verified rewrite rules in order to inline SQL or SQLX. Defaults to clean_query's safe rules. Returns only verified changes. No project required.",
        properties: vec![
            ("sql", string("The SQL or Dataform SQLX text.")),
            ("rules", strings("Optional list of distinct rules in order: remove_trivial_predicates, remove_redundant_parentheses, deduplicate_ctes, remove_unused_ctes, prune_unused_cte_columns, remove_redundant_distinct, inline_single_use_ctes, lift_subqueries. For layout use format_query.")),
            ("facts", string("Optional JSON object mapping table names to {unique_keys, not_null, functional_dependencies} (the format of the CLI rewrite --facts). Declaring facts authorizes the proofs that rest on them; the project's own column names and types are always used.")),
            ("time_limit", integer(&format!("Seconds for verification (default {DEFAULT_SECONDS}, from 1 to {MAX_SECONDS})."))),
        ],
        required: &["sql"],
        open_world: false,
        run: rewrite,
        assets: None,
    }
}

pub fn fix_tool() -> Tool {
    Tool {
        name: "fix_query",
        title: "Fix SQLFluff diagnostics",
        description: "Edit inline SQL or SQLX using SQLFluff codes and available project schemas. Returns fixed_sql when it fits and a paged diff. Review edits before applying. No files are written.",
        properties: vec![
            ("sql", string("SQL or Dataform SQLX.")),
            ("rules", strings("Select RF02, ST09, AM04, AM06, ST03, ST11, AM05, ST05. Defaults to all.")),
            ("unique_keys", string("Optional JSON mapping tables to lists of guaranteed unique column sets.")),
            ("time_limit", integer("Seconds allowed for editing.")),
        ],
        required: &["sql"],
        open_world: false,
        run: fix_query,
        assets: None,
    }
}

fn fix_query(project: &Project, args: &Args) -> Result<Answer, ToolError> {
    let text = args
        .str("sql")
        .ok_or_else(|| ToolError::new("supply SQL to fix"))?;
    if text.len() > MAX_TEXT {
        return Err(ToolError::new("the query is too long"));
    }
    let rules = args.strings("rules").unwrap_or_default();
    let keys = args
        .str("unique_keys")
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| ToolError::new("invalid unique keys"))?
        .unwrap_or_default();
    let catalog = project.column_types().catalog.clone();
    let input = text.to_string();
    let result = run_capped(time_limit(args, DEFAULT_SECONDS)?, move || {
        let codes = rules.iter().map(String::as_str).collect::<Vec<_>>();
        kumosql_rewrite::fix_sql(&input, &codes, &catalog, &keys)
    })
    .map_err(|_| ToolError::new("could not finish fixing the query"))?
    .map_err(|e| ToolError::new(e.to_string()))?;
    let mut answer = Answer::new(if result.changed {
        "Review the proposed SQLFluff fixes."
    } else {
        "No edits applied."
    });
    answer.field("applied", serde_json::json!(result.applied));
    output(
        &mut answer,
        args,
        text,
        &result.sql,
        "draft.sql",
        Some("fixed_sql"),
    );
    Ok(answer)
}

pub fn format_tool() -> Tool {
    Tool {
        name: "format_query",
        title: "Format SQL or SQLX",
        description: "Format inline SQL or Dataform SQLX. Preserves SQLX blocks and literal references. No project required. Returns formatted_sql when it fits and a paged diff for changes.",
        properties: vec![
            ("sql", string("The SQL or Dataform SQLX text.")),
            ("time_limit", integer(&format!("Seconds for formatting (default {DEFAULT_SECONDS}, from 1 to {MAX_SECONDS})."))),
        ],
        required: &["sql"],
        open_world: false,
        run: format_query,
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
    let bytes = kumosql_core::fs_paths::read(&full)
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
    /// The rules whose step was not kept, each as `rule: why` (never the query).
    skipped: Vec<String>,
    /// A rule was skipped because the prover could not settle it (not because it failed to run).
    unproven: bool,
}

/// What the prover may use: the column names and types the project declares, and any table facts
/// the caller passes. Declared facts authorize the proofs that rest on them only when the caller
/// passes them in this call; the project's own declarations are not authorization.
fn proof_options(
    p: &Project,
    args: &Args,
) -> Result<kumosql_rewrite::IncrementalOptions, ToolError> {
    let mut schema = kumosql_prover::ProverSchema::new();
    for (name, table) in &crate::tools::compare::project_facts(p).schema.tables {
        schema.add_table(
            name,
            kumosql_prover::TableSchema::new(table.columns.clone()).with_types(&table.types),
        );
    }
    let mut authorized = false;
    if let Some(text) = args.str("facts") {
        if text.len() > MAX_TEXT {
            return Err(ToolError::new("the facts are too long"));
        }
        schema.add_table_facts_json(text).map_err(|_| {
            ToolError::new("facts must be a JSON object mapping table names to {unique_keys, not_null, functional_dependencies}")
        })?;
        authorized = true;
    }
    // every prover option is listed: a new one does not compile until it is placed
    let kumosql_prover::ProveOptions {
        ignore_row_order,
        compare_names,
        schema: _,
        counterexamples,
        conditional,
        search,
        oracle,
        oracle_seeds,
        extended_syntax,
        timeout,
        same_tie_breaking,
    } = kumosql_prover::ProveOptions::default();
    Ok(kumosql_rewrite::IncrementalOptions {
        prove: kumosql_prover::ProveOptions {
            ignore_row_order,
            compare_names,
            schema: (!schema.is_empty()).then_some(schema),
            counterexamples,
            conditional,
            search,
            oracle,
            oracle_seeds,
            extended_syntax,
            timeout,
            same_tie_breaking,
        },
        policy: kumosql_prover::admission::AdmissionPolicy {
            authorized_facts: authorized,
            accept_error_scope: false,
            authorized_column_types: false,
        },
        admit_execution: false,
        congruence: false,
    })
}

fn clean_text(
    text: &str,
    rules: &[String],
    options: &kumosql_rewrite::IncrementalOptions,
) -> Result<Cleaned, String> {
    let incremental = kumosql_rewrite::apply_rules_incremental(rules, text, options)
        .map_err(|e| e.to_string())?;
    let skipped: Vec<String> = incremental
        .skipped
        .iter()
        .map(|s| match &s.unknown_reason {
            Some(r) => format!("{}: {} ({})", s.rule, s.reason, r.resolution.detail),
            None => format!("{}: {}", s.rule, s.reason),
        })
        .collect();
    let unproven = incremental
        .skipped
        .iter()
        .any(|s| s.status != kumosql_rewrite::SkipStatus::Failed);
    let result = incremental.pipeline;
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
        skipped,
        unproven,
        sql: result.sql,
    })
}

fn run(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    apply(p, args, chosen_rules(args.flag("inline_ctes")), false)
}

fn rewrite(p: &Project, args: &Args) -> Result<Answer, ToolError> {
    let rules = args.strings("rules").unwrap_or_else(|| chosen_rules(false));
    if rules.is_empty()
        || rules.iter().enumerate().any(|(i, rule)| {
            rule == "format_sql"
                || kumosql_rewrite::get_rule(rule).is_err()
                || rules[..i].contains(rule)
        })
    {
        return Err(
            ToolError::new("pass a nonempty list of distinct rewrite rules")
                .with_next("Omit rules for the cleanup defaults. Use format_query for layout."),
        );
    }
    apply(p, args, rules, true)
}

fn apply(p: &Project, args: &Args, rules: Vec<String>, rewrite: bool) -> Result<Answer, ToolError> {
    let failure_verdict = if rewrite {
        "cannot_rewrite"
    } else {
        "cannot_clean"
    };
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
    let options = proof_options(p, args)?;
    let began = std::time::Instant::now();
    let (input, chosen) = (text.clone(), rules.clone());
    let outcome = run_capped(seconds, move || clean_text(&input, &chosen, &options));
    let took = began.elapsed().as_secs_f64();
    let mut answer = Answer::new("");
    answer.count("seconds", (took * 10.0).round() / 10.0);
    answer.count("rules_tried", rules.len());
    let out = match outcome {
        Ok(Ok(out)) => out,
        Ok(Err(error)) => {
            answer.summary = format!("Cannot clean: {}.", clip(&error, 160));
            answer.field("verdict", failure_verdict);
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
            answer.field("verdict", failure_verdict);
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
        let total: usize = out.changes.iter().map(|(_, n)| n).sum();
        answer.summary = format!(
            "{} with {total} change{}, every one proven to keep the query's meaning.",
            if rewrite { "Rewritten" } else { "Cleaned" },
            crate::answer::plural(total)
        );
        answer.field("verdict", if rewrite { "rewritten" } else { "cleaned" });
        if !out.skipped.is_empty() {
            answer.field("skipped_rules", out.skipped.clone());
            answer.next("Some rules were skipped because their change could not be proven; the rest are applied. See skipped_rules.");
        }
        answer.field(
            "changes",
            out.changes
                .iter()
                .map(|(r, n)| format!("{r} x{n}"))
                .collect::<Vec<_>>(),
        );
        let field = if rewrite {
            "rewritten_sql"
        } else {
            "cleaned_sql"
        };
        output(
            &mut answer,
            args,
            &text,
            &out.sql,
            &name,
            sql.map(|_| field),
        );
    } else if !changed && out.success {
        answer.field(
            "verdict",
            if rewrite {
                "unchanged"
            } else {
                "already_clean"
            },
        );
        if out.left_as_written.is_empty() {
            answer.summary = "The rules found nothing to change.".into();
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
    } else if changed || out.unproven {
        answer.summary = "A change is possible but could not be proven to keep the query's meaning, so none is offered.".into();
        answer.field("verdict", "unproven");
        let reason = if !out.skipped.is_empty() {
            answer.field("skipped_rules", out.skipped.clone());
            out.skipped.join("; ")
        } else if out.reasons.is_empty() {
            out.status.clone()
        } else {
            out.reasons.join("; ")
        };
        answer.unknown("whether the rewrite keeps the query's meaning", reason);
        answer.next("Edit the query by hand and use compare_queries to check the edit.");
    } else {
        answer.summary = "Cannot clean: a rule could not run on this text.".into();
        answer.field("verdict", failure_verdict);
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

/// Never let the renderer truncate or collapse whitespace inside a SQL string.
fn output(
    answer: &mut Answer,
    args: &Args,
    before: &str,
    after: &str,
    name: &str,
    field: Option<&str>,
) {
    if before != after {
        let diff = unified(before, after, name);
        answer.count("diff_lines", diff.len());
        answer.list("diff", Listing::page(&diff, args.offset(), PAGE).primary());
        answer.next("Apply the diff to the original. Nothing was written.");
    } else {
        answer.next("Keep the original text.");
    }
    if let Some(key) = field.filter(|_| args.offset() == 0 && after.len() < args.max_bytes()) {
        answer.field(key, after);
        if render(answer, args.max_bytes()).get(key) != answer.fields.get(key) {
            answer.fields.shift_remove(key);
        }
    }
}

fn format_query(_: &Project, args: &Args) -> Result<Answer, ToolError> {
    let text = args
        .str("sql")
        .ok_or_else(|| ToolError::new("supply SQL to format"))?;
    if text.len() > MAX_TEXT {
        return Err(ToolError::new(
            "the query is too long (100,000 characters at most)",
        ));
    }
    let seconds = time_limit(args, DEFAULT_SECONDS)?;
    let input = text.to_string();
    let mut answer = Answer::new("");
    match run_capped(seconds, move || format_text(&input)) {
        Ok(Some(formatted)) => {
            if formatted == text {
                answer.summary = "Already formatted.".into();
                answer.field("verdict", "already_formatted");
            } else {
                answer.summary = "Formatted the SQL and verified the layout change.".into();
                answer.field("verdict", "formatted");
            }
            output(
                &mut answer,
                args,
                text,
                &formatted,
                "draft.sql",
                Some("formatted_sql"),
            );
        }
        failure => {
            answer.summary = "Cannot safely format this input.".into();
            answer.field("verdict", "cannot_format");
            answer.unknown(
                "layout",
                if matches!(failure, Err("timeout")) {
                    "formatting exceeded the time limit"
                } else {
                    "the SQL could not be parsed or the layout change could not be verified"
                },
            );
            answer.next("Check the syntax and replace dynamic SQLX expressions with compiled SQL.");
        }
    }
    Ok(answer)
}

fn format_text(text: &str) -> Option<String> {
    use kumosql_sql::sqlx::{
        mask_sqlx, restore_sqlx, split_sqlx_sections, with_preserved_whitespace,
    };

    let mut result = String::new();
    let mut has_sql = false;
    for section in split_sqlx_sections(text).ok()? {
        if section.is_block() || section.text.trim().is_empty() {
            result.push_str(&section.text);
            continue;
        }
        let masked = mask_sqlx(&section.text).ok()?;
        if !masked.opaque_tokens().is_empty() || kumosql_rewrite::has_template_tags(&masked.masked)
        {
            return None;
        }
        if kumosql_sql::token::tokenize(&masked.masked)
            .ok()?
            .is_empty()
        {
            result.push_str(&section.text);
            continue;
        }
        has_sql = true;
        let (formatted, kept) =
            kumosql_sql::formatting::format_statements(&masked.masked, &Default::default()).ok()?;
        if kept != 0 || !kumosql_rewrite::layout_only_change(&masked.masked, &formatted) {
            return None;
        }
        let restored = restore_sqlx(&masked, &formatted).ok()?;
        result.push_str(&with_preserved_whitespace(&section.text, &restored));
    }
    has_sql.then_some(result)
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
