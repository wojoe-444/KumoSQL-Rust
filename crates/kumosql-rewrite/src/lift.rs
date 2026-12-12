//! `lift_subqueries`: the prover's subquery lifter as a registered rule.
//!
//! Inline `FROM`/`JOIN` subqueries become named `WITH` CTEs (see
//! [`kumosql_prover::lift_subqueries`], which checks every lift against the canonicalizer). A
//! relation subquery that cannot be lifted (correlated, reading a nested CTE, in a recursive
//! `WITH`) is reported as remaining, so the rule does not count as a success.

use crate::engine::{has_template_tags, RewriteRule, RuleDiagnostic, RuleOutput};

/// Lift inline `FROM`/`JOIN` subqueries into CTEs.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiftSubqueriesRule;

impl RewriteRule for LiftSubqueriesRule {
    fn name(&self) -> &str {
        "lift_subqueries"
    }

    fn summary(&self) -> &str {
        "Lift inline FROM subqueries into named CTEs"
    }

    fn apply(&self, sql: &str) -> RuleOutput {
        if sql.trim().is_empty() {
            return RuleOutput::unchanged(sql, 0, 0, Vec::new());
        }
        if has_template_tags(sql) {
            return RuleOutput::unchanged(
                sql,
                0,
                0,
                vec![RuleDiagnostic::new(
                    -1,
                    "templated_sql_kept",
                    "Jinja templating ({{ }}, {% %}, {# #}) is left as written",
                )],
            );
        }
        let lifted = kumosql_prover::lift_subqueries(sql);
        let diagnostics: Vec<RuleDiagnostic> = lifted
            .diagnostics
            .iter()
            .map(|d| {
                let code = match d.code.as_str() {
                    "parse_error" if kumosql_sql::looks_like_sqlx(sql) => "sqlx_parse_error",
                    "sqlx_restore_failed" => "sqlx_restore_error",
                    "source_splice_error" => "source_splice_error",
                    "pipe_syntax" => "pipe_syntax_kept",
                    other if d.fatal && other != "parse_error" => "transform_error",
                    other => other,
                };
                let index = d.statement.map(|n| n as i64 - 1).unwrap_or(-1);
                RuleDiagnostic::new(index, code, d.message.clone())
            })
            .collect();
        let failed = lifted.diagnostics.iter().any(|d| d.fatal);
        if failed || lifted.lifted_subqueries == 0 {
            return RuleOutput::unchanged(
                sql,
                lifted.statements,
                lifted.remaining_inline_subqueries,
                diagnostics,
            );
        }
        RuleOutput {
            sql: lifted.sql,
            statements: lifted.statements,
            changed_statements: lifted.transformed_statements,
            changes: lifted.lifted_subqueries,
            remaining: lifted.remaining_inline_subqueries,
            diagnostics,
        }
    }
}
