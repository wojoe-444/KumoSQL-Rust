//! Splice non-recursive CTEs into the select that reads them.
//!
//! A CTE that is a plain select-project-join (inner, cross and `LEFT` joins over base tables, a
//! filter, no grouping, `DISTINCT`, window, `LIMIT` or subquery) is replaced, at each reference,
//! by its tables and conditions under fresh aliases, and every `ref.column` becomes the CTE's
//! defining expression. Two references to one CTE therefore become two independent copies of its
//! tables, which is what reading the CTE twice means. The result is the block the proposer already
//! reads; nothing here is trusted, because the replacement built from it is still proven against
//! the original `WITH` query.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;

use super::{
    qualify_expr, qualify_select, rename, select_aliases, source_list, ReasonCode, Reject,
    ReuseOptions,
};
use crate::sqlutil;

/// A CTE read as a select-project-join.
struct Flat {
    /// `(output name, defining expression over this CTE's own aliases)`.
    outputs: Vec<(String, Expr)>,
    relation: TableFactor,
    joins: Vec<Join>,
    where_clause: Option<Expr>,
    /// `(alias, table)` of every table, in order.
    tables: Vec<(String, String)>,
    /// Two references could disagree.
    volatile: bool,
}

impl Flat {
    fn has_left(&self) -> bool {
        self.joins.iter().any(|j| j.kind == JoinKind::Left)
    }
}

fn not_inlinable(name: &str, why: &str) -> Reject {
    Reject::new(
        ReasonCode::CteNotInlinable,
        format!("the CTE {name} is not a plain select-project-join: {why}"),
    )
}

/// Replace every reference to a CTE of `q.with` by the CTE's definition, so that `q` reads only
/// base tables and has no `WITH`. A recursive `WITH`, and a CTE or a use of it that cannot be
/// spliced, is refused with a code.
pub(super) fn inline_ctes(q: &mut Query, options: &ReuseOptions) -> Result<(), Reject> {
    let Some(with) = q.with.take() else {
        return Ok(());
    };
    if with.recursive {
        return Err(Reject::new(
            ReasonCode::RecursiveCte,
            "WITH RECURSIVE is not read: a recursive CTE has no fixed number of joins to splice",
        ));
    }
    let mut ctx = Context {
        options: options.clone(),
        defined: BTreeMap::new(),
        references: BTreeMap::new(),
    };
    for cte in with.ctes {
        let name = cte.name.value.to_lowercase();
        let flat = read_cte(&name, *cte.query, &mut ctx)?;
        ctx.options.schema.insert(
            name.clone(),
            flat.outputs.iter().map(|(n, _)| n.clone()).collect(),
        );
        ctx.defined.insert(name, flat);
    }
    if !q.pipes.is_empty() || q.limit.is_some() {
        return Err(Reject::new(
            ReasonCode::LimitOrOffset,
            "LIMIT, OFFSET or pipe syntax",
        ));
    }
    let SetExpr::Select(select) = &mut q.body else {
        return Err(Reject::new(
            ReasonCode::UnsupportedQueryForm,
            "not a plain SELECT (set operation, CTE or other statement)",
        ));
    };
    splice(select, &mut q.order_by, &mut ctx)
}

struct Context {
    /// The caller's schema plus one entry per CTE defined so far.
    options: ReuseOptions,
    defined: BTreeMap<String, Flat>,
    references: BTreeMap<String, usize>,
}

fn read_cte(name: &str, body: Query, ctx: &mut Context) -> Result<Flat, Reject> {
    if body.with.is_some() {
        return Err(not_inlinable(name, "it has a WITH of its own"));
    }
    if body.limit.is_some() || !body.pipes.is_empty() {
        return Err(not_inlinable(name, "LIMIT, OFFSET or pipe syntax"));
    }
    let volatile = {
        let found = kumosql_prover::volatile::scan_query(&body);
        !(found.per_row.is_empty()
            && found.stable.is_empty()
            && found.system.is_empty()
            && found.routines.is_empty())
            || found.sampling
    };
    let SetExpr::Select(mut select) = body.body else {
        return Err(not_inlinable(name, "a set operation"));
    };
    if select.distinct
        || select.select_as.is_some()
        || select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
    {
        return Err(not_inlinable(
            name,
            "it aggregates, deduplicates or uses a window",
        ));
    }
    let mut order_by = Vec::new();
    splice(&mut select, &mut order_by, ctx)?;
    // everything now reads base tables, with every column qualified
    let mut tables = Vec::new();
    let mut chain: Vec<(TableFactor, Option<Join>)> = Vec::new();
    for (index, t) in select.from.iter().enumerate() {
        if t.joins.iter().any(|j| j.natural) {
            return Err(not_inlinable(name, "a NATURAL join"));
        }
        let first = (
            t.relation.clone(),
            if index == 0 {
                None
            } else {
                Some(Join {
                    kind: JoinKind::Cross,
                    natural: false,
                    relation: t.relation.clone(),
                    constraint: JoinConstraint::None,
                })
            },
        );
        chain.push(first);
        for j in &t.joins {
            if !matches!(j.kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Left) {
                return Err(not_inlinable(name, "a RIGHT or FULL join"));
            }
            if matches!(j.constraint, JoinConstraint::Using(_)) {
                return Err(not_inlinable(name, "a USING join"));
            }
            chain.push((j.relation.clone(), Some(j.clone())));
        }
    }
    let mut relations = Vec::new();
    let mut joins = Vec::new();
    for (factor, join) in chain {
        let TableFactor::Table {
            name: table,
            alias,
            system_time: None,
            sample: None,
        } = &factor
        else {
            return Err(not_inlinable(
                name,
                "it reads a derived table or a table function",
            ));
        };
        let alias = alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| table.parts().last().cloned().unwrap_or_default());
        tables.push((alias, table.parts().join(".")));
        match join {
            None => relations.push(factor),
            Some(j) => joins.push(j),
        }
    }
    if relations.is_empty() || tables.is_empty() {
        return Err(not_inlinable(name, "it reads no table"));
    }
    let known: BTreeSet<&str> = tables.iter().map(|(a, _)| a.as_str()).collect();
    let mut outputs: Vec<(String, Expr)> = Vec::new();
    for (index, item) in select.projection.iter().enumerate() {
        let SelectItem::Expr { expr, alias } = item else {
            return Err(not_inlinable(name, "a * that cannot be expanded"));
        };
        if sqlutil::has_aggregate(expr) || sqlutil::has_window(expr) || sqlutil::has_subquery(expr)
        {
            return Err(not_inlinable(
                name,
                "an output is an aggregate, a window call or a subquery",
            ));
        }
        let column = alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| expr.implicit_name())
            .unwrap_or_else(|| format!("_col{index}"));
        if outputs.iter().any(|(n, _)| *n == column) {
            return Err(not_inlinable(name, "two outputs have the same name"));
        }
        outputs.push((column, expr.clone()));
    }
    let mut conditions: Vec<&Expr> = outputs.iter().map(|(_, e)| e).collect();
    conditions.extend(select.where_clause.iter());
    for j in &joins {
        if let JoinConstraint::On(e) = &j.constraint {
            conditions.push(e);
        }
    }
    for e in conditions {
        if sqlutil::has_subquery(e) || sqlutil::has_window(e) {
            return Err(not_inlinable(
                name,
                "a subquery or window call in a condition",
            ));
        }
        for c in sqlutil::columns_of(e) {
            let ok = matches!(
                c,
                Expr::CompoundIdentifier(p) if p.len() == 2 && known.contains(p[0].value.as_str())
            );
            if !ok {
                return Err(not_inlinable(
                    name,
                    "a column that cannot be tied to one table",
                ));
            }
        }
    }
    Ok(Flat {
        outputs,
        relation: relations.remove(0),
        joins,
        where_clause: select.where_clause,
        tables,
        volatile,
    })
}

/// The copy of `flat` for the reference `reference`, with fresh table aliases.
fn instantiate(flat: &Flat, reference: &str, used: &mut BTreeSet<String>) -> Flat {
    let mut mapping: BTreeMap<String, String> = BTreeMap::new();
    for (alias, _) in &flat.tables {
        let mut fresh = format!("{reference}__{alias}");
        while used.contains(&fresh) {
            fresh.push('_');
        }
        used.insert(fresh.clone());
        mapping.insert(alias.clone(), fresh);
    }
    let rebind = |factor: &TableFactor| -> TableFactor {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time,
                sample,
            } => {
                let own = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default());
                TableFactor::Table {
                    name: name.clone(),
                    alias: Some(Ident::new(mapping.get(&own).cloned().unwrap_or(own))),
                    system_time: system_time.clone(),
                    sample: sample.clone(),
                }
            }
            other => other.clone(),
        }
    };
    Flat {
        outputs: flat
            .outputs
            .iter()
            .map(|(n, e)| (n.clone(), rename(e, &mapping)))
            .collect(),
        relation: rebind(&flat.relation),
        joins: flat
            .joins
            .iter()
            .map(|j| Join {
                kind: j.kind,
                natural: false,
                relation: rebind(&j.relation),
                constraint: match &j.constraint {
                    JoinConstraint::On(e) => JoinConstraint::On(rename(e, &mapping)),
                    other => other.clone(),
                },
            })
            .collect(),
        where_clause: flat.where_clause.as_ref().map(|w| rename(w, &mapping)),
        tables: flat
            .tables
            .iter()
            .map(|(a, t)| (mapping[a].clone(), t.clone()))
            .collect(),
        volatile: flat.volatile,
    }
}

fn reference_of(factor: &TableFactor, ctx: &Context) -> Option<(String, String)> {
    let TableFactor::Table {
        name,
        alias,
        system_time: None,
        sample: None,
    } = factor
    else {
        return None;
    };
    let parts = name.parts();
    let [only] = parts.as_slice() else {
        return None;
    };
    let cte = only.to_lowercase();
    ctx.defined.contains_key(&cte).then(|| {
        let alias = alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| cte.clone());
        (cte, alias)
    })
}

/// What a reference reads once spliced: its outputs, and whether they sit on a `LEFT JOIN`'s
/// nullable side (where only plain columns keep their meaning).
struct Spliced {
    outputs: BTreeMap<String, Expr>,
}

fn is_plain_column(e: &Expr) -> bool {
    matches!(e, Expr::CompoundIdentifier(p) if p.len() == 2)
}

/// Qualify `select`, then replace each CTE reference of its `FROM` by the CTE's definition.
fn splice(
    select: &mut Select,
    order_by: &mut [OrderByExpr],
    ctx: &mut Context,
) -> Result<(), Reject> {
    qualify_select(select, &ctx.options)?;
    let sources = source_list(select);
    let aliases = select_aliases(select);
    for o in order_by.iter_mut() {
        qualify_expr(&mut o.expr, &sources, &ctx.options, &aliases)?;
    }
    let touched = select.from.iter().any(|t| {
        std::iter::once(&t.relation)
            .chain(t.joins.iter().map(|j| &j.relation))
            .any(|f| reference_of(f, ctx).is_some())
    });
    if !touched {
        return Ok(());
    }
    let mut used: BTreeSet<String> = sources.iter().map(|(a, _)| a.clone()).collect();
    let mut spliced: BTreeMap<String, Spliced> = BTreeMap::new();
    let mut extra_where: Vec<Expr> = Vec::new();
    let single_item = select.from.len() == 1;
    let mut new_from: Vec<TableWithJoins> = Vec::new();
    for (item_index, item) in std::mem::take(&mut select.from).into_iter().enumerate() {
        let mut relation = item.relation;
        let mut joins: Vec<Join> = Vec::new();
        let mut leading: Vec<Join> = Vec::new();
        if let Some((cte, alias)) = reference_of(&relation, ctx) {
            let flat = take_copy(ctx, &cte, &alias, &mut used)?;
            if flat.has_left() && !(single_item && item_index == 0) {
                return Err(not_inlinable(
                    &cte,
                    "it has a LEFT JOIN and is read next to other tables",
                ));
            }
            extra_where.extend(flat.where_clause);
            spliced.insert(
                alias,
                Spliced {
                    outputs: flat.outputs.into_iter().collect(),
                },
            );
            relation = flat.relation;
            leading = flat.joins;
        }
        joins.extend(leading);
        for j in item.joins {
            let Some((cte, alias)) = reference_of(&j.relation, ctx) else {
                joins.push(j);
                continue;
            };
            if j.natural || matches!(j.kind, JoinKind::Right | JoinKind::Full) {
                return Err(Reject::new(
                    ReasonCode::UnsupportedJoin,
                    "outer or special join",
                ));
            }
            let flat = take_copy(ctx, &cte, &alias, &mut used)?;
            match j.kind {
                JoinKind::Left => {
                    let JoinConstraint::On(on) = j.constraint else {
                        return Err(not_inlinable(&cte, "it is LEFT JOINed without an ON"));
                    };
                    if !flat.joins.is_empty()
                        || !flat.outputs.iter().all(|(_, e)| is_plain_column(e))
                    {
                        return Err(Reject::new(
                            ReasonCode::CteNotInlinable,
                            format!(
                                "the CTE {cte} is LEFT JOINed but is not one table read through plain columns"
                            ),
                        ));
                    }
                    // a filter inside the nullable side is a condition of the join itself
                    let on = match flat.where_clause {
                        Some(w) => conjoin(on, w),
                        None => on,
                    };
                    spliced.insert(
                        alias,
                        Spliced {
                            outputs: flat.outputs.into_iter().collect(),
                        },
                    );
                    joins.push(Join {
                        kind: JoinKind::Left,
                        natural: false,
                        relation: flat.relation,
                        constraint: JoinConstraint::On(on),
                    });
                }
                _ => {
                    if flat.has_left() {
                        return Err(not_inlinable(
                            &cte,
                            "it has a LEFT JOIN and is read next to other tables",
                        ));
                    }
                    extra_where.extend(flat.where_clause);
                    spliced.insert(
                        alias,
                        Spliced {
                            outputs: flat.outputs.into_iter().collect(),
                        },
                    );
                    joins.push(Join {
                        kind: j.kind,
                        natural: false,
                        relation: flat.relation,
                        constraint: j.constraint,
                    });
                    joins.extend(flat.joins);
                }
            }
        }
        new_from.push(TableWithJoins { relation, joins });
    }
    select.from = new_from;
    // the references' columns become their definitions
    let mut failure: Option<Reject> = None;
    let mut substitute = |e: &mut Expr| {
        let result = sqlutil::replace_columns(e, &mut |c: &Expr| -> Result<Expr, ()> {
            let Some(parts) = sqlutil::column_parts(c) else {
                return Ok(c.clone());
            };
            let Some(first) = parts.first() else {
                return Ok(c.clone());
            };
            let Some(site) = spliced.get(first) else {
                return Ok(c.clone());
            };
            let [_, column] = parts.as_slice() else {
                return Err(());
            };
            let def = site.outputs.get(column).ok_or(())?;
            Ok(if is_simple(def) {
                def.clone()
            } else {
                Expr::Nested(Box::new(def.clone()))
            })
        });
        if result.is_err() && failure.is_none() {
            failure = Some(Reject::new(
                ReasonCode::CteNotInlinable,
                "a column of a CTE that is not one of its outputs",
            ));
        }
    };
    for item in &mut select.projection {
        if let SelectItem::Expr { expr, alias } = item {
            let before = expr.implicit_name();
            substitute(expr);
            if alias.is_none() {
                if let Some(name) = before {
                    if expr.implicit_name().as_deref() != Some(name.as_str()) {
                        *alias = Some(Ident::new(name));
                    }
                }
            }
        }
    }
    if let Some(w) = &mut select.where_clause {
        substitute(w);
    }
    if let Some(GroupBy::Items(items)) = &mut select.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                substitute(e);
            }
        }
    }
    for e in [&mut select.having, &mut select.qualify]
        .into_iter()
        .flatten()
    {
        substitute(e);
    }
    for o in order_by.iter_mut() {
        substitute(&mut o.expr);
    }
    for t in &mut select.from {
        for j in &mut t.joins {
            if let JoinConstraint::On(e) = &mut j.constraint {
                substitute(e);
            }
        }
    }
    if let Some(f) = failure {
        return Err(f);
    }
    // a CTE's own conditions join the WHERE
    for w in extra_where {
        select.where_clause = Some(match select.where_clause.take() {
            Some(existing) => conjoin(existing, w),
            None => w,
        });
    }
    scope_conditions(select);
    Ok(())
}

fn is_simple(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Identifier(_)
            | Expr::CompoundIdentifier(_)
            | Expr::Literal(_)
            | Expr::Function(_)
            | Expr::Nested(_)
    )
}

fn take_copy(
    ctx: &mut Context,
    cte: &str,
    alias: &str,
    used: &mut BTreeSet<String>,
) -> Result<Flat, Reject> {
    let count = ctx.references.entry(cte.to_string()).or_insert(0);
    *count += 1;
    let flat = &ctx.defined[cte];
    if *count > 1 && flat.volatile {
        return Err(Reject::new(
            ReasonCode::CteNondeterministic,
            format!("the CTE {cte} calls a nondeterministic function and is read more than once"),
        ));
    }
    Ok(instantiate(flat, alias, used))
}

/// An inner join's `ON` may name only tables to its left. After splicing, a condition that names
/// a table spliced in later moves to the `WHERE`, which says the same for inner joins.
fn scope_conditions(select: &mut Select) {
    let mut moved: Vec<Expr> = Vec::new();
    for t in &mut select.from {
        let mut visible: BTreeSet<String> = factor_aliases(&t.relation);
        for j in &mut t.joins {
            visible.extend(factor_aliases(&j.relation));
            if j.kind == JoinKind::Left {
                continue;
            }
            let JoinConstraint::On(on) = &j.constraint else {
                continue;
            };
            let (keep, away): (Vec<Expr>, Vec<Expr>) =
                sqlutil::split_and(on).into_iter().cloned().partition(|c| {
                    sqlutil::columns_of(c).iter().all(|col| match col {
                        Expr::CompoundIdentifier(p) if p.len() == 2 => {
                            visible.contains(&p[0].value)
                        }
                        _ => true,
                    })
                });
            if away.is_empty() {
                continue;
            }
            moved.extend(away);
            match sqlutil::and_all(keep) {
                Some(rest) => j.constraint = JoinConstraint::On(rest),
                None => {
                    j.constraint = JoinConstraint::None;
                    j.kind = JoinKind::Cross;
                }
            }
        }
    }
    for c in moved {
        select.where_clause = Some(match select.where_clause.take() {
            Some(existing) => conjoin(existing, c),
            None => c,
        });
    }
}

fn factor_aliases(f: &TableFactor) -> BTreeSet<String> {
    match f {
        TableFactor::Table { name, alias, .. } => BTreeSet::from([alias
            .as_ref()
            .map(|a| a.value.clone())
            .unwrap_or_else(|| name.parts().last().cloned().unwrap_or_default())]),
        other => other.alias().map(|a| a.value.clone()).into_iter().collect(),
    }
}

/// `a AND b`, with an `OR` operand parenthesized.
fn conjoin(a: Expr, b: Expr) -> Expr {
    let wrap = |e: Expr| {
        if matches!(
            e,
            Expr::BinaryOp {
                op: BinaryOperator::Or,
                ..
            }
        ) {
            Expr::Nested(Box::new(e))
        } else {
            e
        }
    };
    Expr::binary(wrap(a), BinaryOperator::And, wrap(b))
}
