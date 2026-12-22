//! Reusing a model that carries `LEFT JOIN` lookups the query does not read.
//!
//! A lookup that matches at most one row per row before it changes nothing but the columns it
//! adds. The model is read once without such lookups to propose a replacement, and the replacement
//! is then proven against the whole model. When the prover cannot establish that a lookup never
//! repeats a row, the replacement is offered as unproven, with a query that counts the repeats:
//! it is proven over the model without the lookups, so that count is all it still rests on.

use std::collections::BTreeSet;

use kumosql_sql::printer::query_to_sql_compact;
use serde::{Deserialize, Serialize};

use super::*;

/// A replacement that is **not** proven. Never apply it before its checks pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnprovenReuse {
    /// The replacement query, reading the model by its name.
    pub sql: String,
    /// The replacement with the model's definition substituted for its name.
    pub inlined_sql: String,
    /// What the replacement still rests on and was not established.
    pub premise: String,
    /// What the rest of the replacement rests on.
    pub assumptions: Vec<String>,
    /// Queries whose count is zero when the premise holds on the current data.
    pub checks: Vec<String>,
    /// Why the rest of the replacement is not admitted under the given flags either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_admitted: Option<String>,
}

/// A model with and without the lookups a query does not read.
struct Reduced {
    /// The whole model, every output explicitly named.
    full: Query,
    reduced: Query,
    /// The joined relations that were left out.
    lookups: Vec<String>,
}

/// `direct`, or a better answer from reading the model without its unread lookups.
pub(super) fn answer(
    query_sql: &str,
    model_sql: &str,
    options: &ReuseOptions,
    direct: ModelReuse,
) -> ModelReuse {
    const UNREAD: [ReasonCode; 4] = [
        ReasonCode::ParseError,
        ReasonCode::NotAQuery,
        ReasonCode::NameClash,
        ReasonCode::RecursiveCte,
    ];
    if UNREAD
        .iter()
        .any(|c| direct.reason_code.as_deref() == Some(c.as_str()))
    {
        return direct;
    }
    let Some(model) = reduce(query_sql, model_sql, options) else {
        return direct;
    };
    let reduced_sql = query_to_sql_compact(&model.reduced);
    let permissive = ReuseOptions {
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
        },
        ..options.clone()
    };
    let partial = rewrite_shared(query_sql, &reduced_sql, &permissive);
    let Some(candidate) = partial.sql.clone().or_else(|| partial.candidate.clone()) else {
        return direct;
    };
    let model_name = options.model_name.to_lowercase();
    let (Ok(replacement), Ok(query)) = (parse_one(&candidate), plain(query_sql)) else {
        return direct;
    };
    // `*` over the model would read the lookup columns the candidate was not proven with
    if selects_star(&replacement) {
        return direct;
    }
    let unqualified: BTreeSet<String> = model
        .full
        .referenced_tables()
        .into_iter()
        .filter(|t| t.project.is_none() && t.dataset.is_none())
        .map(|t| t.name.to_lowercase())
        .collect();
    if captures_model_reads_parsed(&replacement, &unqualified) {
        return direct;
    }
    let inlined = inline_parsed(&replacement, &model_name, &model.full);
    let plain_query_sql = query_to_sql_compact(&query);
    let tried = direct.candidates_tried + partial.candidates_tried + 1;
    let proof = prove(&plain_query_sql, &inlined, options);
    if proof.result.status == EquivalenceStatus::Proven {
        let strategy = partial.strategy.unwrap_or_default();
        return ModelReuse {
            candidates_tried: tried,
            ..proven(
                Candidate {
                    sql: candidate,
                    strategy,
                },
                inlined,
                plain_query_sql,
                model.full.output_names().unwrap_or_default(),
                &proof,
                options,
                !query.order_by.is_empty(),
            )
        };
    }
    let Some(check) = fan_out_check(&model) else {
        return direct;
    };
    let strict = rewrite_shared(query_sql, &reduced_sql, options);
    ModelReuse {
        candidates_tried: tried,
        unproven: Some(Box::new(UnprovenReuse {
            sql: candidate,
            inlined_sql: inlined,
            premise: format!(
                "the model's LEFT JOIN of {} matches at most one row for each row before it",
                model.lookups.join(", ")
            ),
            assumptions: partial.assumptions,
            checks: vec![check],
            not_admitted: (!strict.rewritten()).then_some(strict.reason),
        })),
        ..direct
    }
}

fn selects_star(q: &Query) -> bool {
    let mut q = q.clone();
    let mut star = false;
    fn body(b: &SetExpr) -> bool {
        match b {
            SetExpr::Select(s) => s.projection.iter().any(SelectItem::is_star),
            _ => true,
        }
    }
    if body(&q.body) {
        return true;
    }
    q.visit_tables_mut(&mut |factor, _| {
        if let TableFactor::Derived { subquery, .. } = factor {
            star |= body(&subquery.body);
        }
    });
    star
}

/// The model without every `LEFT JOIN` that neither the query nor the rest of the model reads.
fn reduce(query_sql: &str, model_sql: &str, options: &ReuseOptions) -> Option<Reduced> {
    let mut full = parse_one(model_sql).ok()?;
    if full.limit.is_some()
        || !full.pipes.is_empty()
        || full.with.as_ref().is_some_and(|w| w.recursive)
    {
        return None;
    }
    let SetExpr::Select(select) = &mut full.body else {
        return None;
    };
    if select.select_as.is_some() {
        return None;
    }
    let mut names = BTreeSet::new();
    for item in &mut select.projection {
        if item.is_star() {
            return None;
        }
        let name = item.output_name()?.to_string();
        if !names.insert(name.to_lowercase()) {
            return None;
        }
        if let SelectItem::Expr { alias, .. } = item {
            alias.get_or_insert_with(|| Ident::new(name));
        }
    }
    let query_tables = table_names(&mut parse_one(query_sql).ok()?);
    let mut reduced = full.clone();
    let mut lookups = Vec::new();
    loop {
        let SetExpr::Select(select) = &reduced.body else {
            return None;
        };
        let found = select
            .from
            .iter()
            .enumerate()
            .flat_map(|(t, f)| (0..f.joins.len()).map(move |j| (t, j)))
            .find_map(|(t, j)| {
                without_lookup(&reduced, t, j, &query_tables, options)
                    .map(|(next, lookup)| (next, lookup))
            });
        let Some((next, lookup)) = found else {
            break;
        };
        reduced = next;
        lookups.push(lookup);
    }
    if lookups.is_empty() {
        return None;
    }
    reduced.order_by.clear();
    drop_unread_ctes(&mut reduced);
    Some(Reduced {
        full,
        reduced,
        lookups,
    })
}

/// Lower-case last name part of every table `q` reads.
fn table_names(q: &mut Query) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    q.visit_tables_mut(&mut |factor, _| {
        if let TableFactor::Table { name, .. } = factor {
            if let Some(last) = last_part(name) {
                names.insert(last);
            }
        }
    });
    names
}

fn last_part(name: &ObjectName) -> Option<String> {
    let last = name.0.last()?;
    Some(last.value.rsplit('.').next()?.to_lowercase())
}

/// `model` without join `j` of `FROM` item `t` and the outputs that read it, when that join is a
/// `LEFT JOIN` that neither the query nor anything else in the model reads.
fn without_lookup(
    model: &Query,
    t: usize,
    j: usize,
    query_tables: &BTreeSet<String>,
    options: &ReuseOptions,
) -> Option<(Query, String)> {
    let SetExpr::Select(select) = &model.body else {
        return None;
    };
    let join = &select.from[t].joins[j];
    if join.kind != JoinKind::Left
        || join.natural
        || !matches!(join.constraint, JoinConstraint::On(_))
    {
        return None;
    }
    // the relation's name in messages, the alias it is read by, and its columns when known
    let (lookup, alias, columns) = match &join.relation {
        TableFactor::Table {
            name,
            alias,
            sample: None,
            ..
        } => {
            let table = last_part(name)?;
            if query_tables.contains(&table) {
                return None;
            }
            let cte = model.with.as_ref().and_then(|w| {
                (name.0.len() == 1)
                    .then(|| {
                        w.ctes
                            .iter()
                            .find(|c| c.name.value.eq_ignore_ascii_case(&table))
                    })
                    .flatten()
            });
            let columns = match cte {
                Some(cte) => cte.query.output_names(),
                None => options.columns_of(&table),
            };
            let alias = alias
                .as_ref()
                .map_or_else(|| table.clone(), |a| a.value.to_lowercase());
            (table, alias, columns)
        }
        TableFactor::Derived {
            subquery,
            alias: Some(alias),
            sample: None,
        } => {
            let alias = alias.value.to_lowercase();
            (alias.clone(), alias, subquery.output_names())
        }
        _ => return None,
    };
    let columns: Option<BTreeSet<String>> = columns
        .filter(|c| c.iter().all(|n| !n.is_empty()))
        .map(|c| c.iter().map(|n| n.to_lowercase()).collect());
    let mut next = model.clone();
    let SetExpr::Select(s) = &mut next.body else {
        return None;
    };
    s.from[t].joins.remove(j);
    let mut removed_names = BTreeSet::new();
    let aggregated = |s: &Select| {
        s.group_by.is_some()
            || s.projection
                .iter()
                .any(|i| matches!(i, SelectItem::Expr { expr, .. } if sqlutil::has_aggregate(expr)))
    };
    let was_aggregated = aggregated(s);
    let outputs = s.projection.len();
    s.projection.retain(|item| {
        let SelectItem::Expr { expr, .. } = item else {
            return true;
        };
        let reads = sqlutil::columns_of(expr).iter().any(|c| {
            matches!(c, Expr::CompoundIdentifier(p)
                if p[..p.len() - 1].iter().any(|q| q.value.eq_ignore_ascii_case(&alias)))
        });
        if reads {
            removed_names.extend(item.output_name().map(|n| n.to_lowercase()));
        }
        !reads
    });
    if s.projection.len() < outputs {
        // fewer outputs must not change which rows come out, or what a position points at
        let positional = matches!(&s.group_by, Some(GroupBy::Items(items))
            if items.iter().any(|i| matches!(i, GroupByItem::Expr(Expr::Literal(_)))));
        if s.distinct || matches!(s.group_by, Some(GroupBy::All)) || positional {
            return None;
        }
    }
    if s.projection.is_empty() || was_aggregated != aggregated(s) {
        return None;
    }
    // nothing left may read the lookup, by its alias or by a bare column or output name
    let mut rest = next.clone();
    rest.with = None;
    rest.order_by.clear();
    let mut read = false;
    rest.walk_exprs(|e| match e {
        Expr::CompoundIdentifier(parts) => {
            read |= parts[..parts.len() - 1]
                .iter()
                .any(|p| p.value.eq_ignore_ascii_case(&alias));
        }
        Expr::Identifier(id) => {
            let name = id.value.to_lowercase();
            read |= name == alias
                || removed_names.contains(&name)
                || columns.as_ref().is_none_or(|c| c.contains(&name));
        }
        _ => {}
    });
    // a path such as `FROM a, a.items` reads its first part without an expression
    rest.visit_tables_mut(&mut |factor, _| match factor {
        TableFactor::Table { name, .. } => {
            read |= name.0.len() > 1 && name.0[0].value.eq_ignore_ascii_case(&alias);
        }
        TableFactor::Derived { .. } | TableFactor::NestedJoin { .. } => {}
        _ => read = true,
    });
    (!read).then_some((next, lookup))
}

fn drop_unread_ctes(q: &mut Query) {
    loop {
        let Some(with) = q.with.clone() else {
            return;
        };
        let mut body = q.clone();
        body.with = None;
        let read = table_names(&mut body);
        let kept: Vec<_> = with
            .ctes
            .iter()
            .enumerate()
            .filter(|(i, cte)| {
                let name = cte.name.value.to_lowercase();
                read.contains(&name)
                    || with
                        .ctes
                        .iter()
                        .skip(i + 1)
                        .any(|other| table_names(&mut (*other.query).clone()).contains(&name))
            })
            .map(|(_, cte)| cte.clone())
            .collect();
        if kept.len() == with.ctes.len() {
            return;
        }
        q.with = (!kept.is_empty()).then(|| With { ctes: kept, ..with });
    }
}

/// `violations` is the number of rows the lookups add to the model's `FROM` and `WHERE`: zero
/// exactly when none of them matches a row twice. `None` when the model can return different
/// rows from one evaluation to the next, so two counts could not be compared.
fn fan_out_check(model: &Reduced) -> Option<String> {
    let volatile = kumosql_prover::volatile::scan_query(&model.full);
    if !volatile.per_row.is_empty() || !volatile.stable.is_empty() || volatile.inner_limits > 0 {
        return None;
    }
    let count = |of: &Query| -> Option<String> {
        let SetExpr::Select(from) = &of.body else {
            return None;
        };
        let mut q = parse_one("SELECT COUNT(*) AS n").ok()?;
        let SetExpr::Select(s) = &mut q.body else {
            return None;
        };
        s.from = from.from.clone();
        s.where_clause = from.where_clause.clone();
        Some(query_to_sql_compact(&q))
    };
    let mut check = parse_one(&format!(
        "SELECT ({}) - ({}) AS violations",
        count(&model.full)?,
        count(&model.reduced)?
    ))
    .ok()?;
    check.with = model.full.with.clone();
    Some(query_to_sql_compact(&check))
}
