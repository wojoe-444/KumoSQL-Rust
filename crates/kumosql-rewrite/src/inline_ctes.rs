//! Inline root CTEs that are referenced exactly once.
//!
//! `WITH a AS (body) SELECT ... FROM a AS x` becomes `SELECT ... FROM (body) AS x`. A
//! non-recursive BigQuery CTE is not materialized, so a CTE with one reference is evaluated once
//! either way.
//!
//! The rule is conservative and skips a CTE when any of these hold:
//!
//! * the `WITH` is `RECURSIVE`, or the query has a nested `WITH` (a nested scope could shadow the
//!   name);
//! * a CTE name is read before its definition (there it is a table, not the CTE);
//! * the name is referenced zero or several times (compared case-insensitively), or the one
//!   reference differs from the CTE name in case;
//! * the reference is not a plain `FROM`/`JOIN` relation (a `TABLE` argument, `PIVOT`, a pipe
//!   operator) or carries anything beyond an alias (`FOR SYSTEM_TIME`, `TABLESAMPLE`);
//! * the reference sits in the CTE's own body (there it names some other object).

use kumosql_sql::ast::*;

use crate::ast_util::{
    collect_refs, cte_dependency_errors, has_nested_with, one_part, statement_query,
    statement_query_mut, walk_refs_mut,
};
use crate::engine::{RewriteRule, StatementRewrite};

/// Replace each root CTE that is referenced once with an inline subquery.
#[derive(Debug, Clone, Copy, Default)]
pub struct InlineSingleUseCtesRule;

impl RewriteRule for InlineSingleUseCtesRule {
    fn name(&self) -> &str {
        "inline_single_use_ctes"
    }

    fn summary(&self) -> &str {
        "Inline root CTEs that are referenced exactly once"
    }

    fn keep_sqlx_expressions(&self) -> bool {
        true
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        let Some(query) = statement_query(statement) else {
            return Ok(StatementRewrite::none());
        };
        let Some(with) = &query.with else {
            return Ok(StatementRewrite::none());
        };
        if with.recursive || has_nested_with(query) || !cte_dependency_errors(statement).is_empty()
        {
            return Ok(StatementRewrite::none());
        }
        let query = statement_query_mut(statement).ok_or("no query")?;
        let mut inlined = 0;
        while inline_once(query) {
            inlined += 1;
        }
        if inlined > 0 && query.with.as_ref().is_some_and(|w| w.ctes.is_empty()) {
            query.with = None;
        }
        Ok(StatementRewrite::changed(inlined))
    }
}

/// Inline the first CTE that can be; whether one was.
pub(crate) fn inline_once(query: &mut Query) -> bool {
    let Some(with) = &query.with else {
        return false;
    };
    let refs = collect_refs(query);
    let mut chosen: Option<(usize, usize, Ident, Box<Query>)> = None;
    for (index, cte) in with.ctes.iter().enumerate() {
        let name = &cte.name.value;
        let lower = name.to_lowercase();
        let matching: Vec<usize> = refs
            .iter()
            .enumerate()
            .filter(|(_, (n, _, _))| one_part(n).is_some_and(|p| p.to_lowercase() == lower))
            .map(|(k, _)| k)
            .collect();
        let [position] = matching.as_slice() else {
            continue;
        };
        let (ref_name, ref_alias, ctx) = &refs[*position];
        if one_part(ref_name).as_deref() != Some(name.as_str())
            || !ctx.plain
            || ctx.table_arg
            || ctx.root_cte == Some(index)
        {
            continue;
        }
        let alias = ref_alias.clone().unwrap_or_else(|| cte.name.clone());
        chosen = Some((index, *position, alias, cte.query.clone()));
        break;
    }
    let Some((index, target, alias, body)) = chosen else {
        return false;
    };
    let mut seen = 0;
    let mut done = false;
    walk_refs_mut(query, &mut |factor, _| {
        if seen == target && !done {
            *factor = TableFactor::Derived {
                subquery: body.clone(),
                alias: Some(alias.clone()),
                sample: None,
            };
            done = true;
        }
        seen += 1;
    });
    if !done {
        return false;
    }
    if let Some(with) = &mut query.with {
        with.ctes.remove(index);
    }
    true
}
