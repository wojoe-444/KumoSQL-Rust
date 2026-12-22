//! Simpler equivalent forms of one BigQuery query, for the table minimizer.
//!
//! [`simpler_forms`] proposes rewrites of one query that score lower on
//! [`kumosql_sql::complexity`] (or equal, with shorter text): derived tables and single-use CTEs
//! folded into the query that reads them, `SELECT * FROM t [WHERE p]` sources folded without a
//! column list, a filter over a grouped or `DISTINCT` derived table moved into its `HAVING` or
//! `WHERE`, unmergeable derived tables turned into CTEs, unused CTEs dropped, predicates and
//! parentheses simplified, and the candidates of [`crate::query_optimizer`]. [`tidy`] gives the
//! readable spelling every candidate comes back in: no redundant quotes, no `x AS x`, no
//! `m.t AS t`, no repeated conjunct, and no column qualifiers where a scope reads one source.
//!
//! Candidates keep bag semantics and the same output names in the same order, but they are only
//! proposals: the caller proves each one before using it. The passes are guarded:
//!
//! * a query with a nondeterministic call (`RAND`, `CURRENT_TIMESTAMP`, `GENERATE_UUID`, ...) is
//!   not restructured, since folding can copy or move the call;
//! * a source on the NULL-extended side of an outer join is never merged, nor is a derived table
//!   whose select list holds aggregates, windows, subqueries or stars, or that has `DISTINCT`,
//!   `GROUP BY`, `LIMIT` or `ORDER BY`;
//! * a merge is skipped when an outer column could not be attributed to a source, or the outer
//!   query holds a subquery that could see the folded name;
//! * a candidate whose output names (case included) or order differ from the input's is dropped,
//!   as is one with a column qualifier naming no source, a new nondeterministic call, or a CTE
//!   named like a dataset (`WITH m AS` changes `m.t`).
//!
//! Everything is deterministic: there is no clock, and ties keep generation order.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;

use crate::ast_util::{
    and_all, body_selects_mut, collect_refs, for_each_column_mut, for_each_query_mut,
    has_aggregate, has_subquery, has_window, one_part, query_is_volatile, walk_refs_mut,
};
use crate::cleanup::{factor_name, simplify_select, strip_query_parens};
use crate::query_optimizer::{rewrite_candidates, Catalog};
use crate::sqlx::Input;

/// Table (`"m.orders"`) -> its column names, in order.
pub type Columns = BTreeMap<String, Vec<String>>;

/// How many candidates [`simpler_forms`] returns at most.
pub const DEFAULT_LIMIT: usize = 8;

const PSEUDO_KEYWORDS: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_DATETIME",
    "SESSION_USER",
    "CURRENT_USER",
    "TRUE",
    "FALSE",
    "NULL",
    "UNNEST",
    "STRUCT",
    "ARRAY",
    "INTERVAL",
    "DATE",
    "TIME",
    "TIMESTAMP",
    "DATETIME",
    "SAFE",
    "OFFSET",
    "ORDINAL",
    "SAFE_OFFSET",
    "SAFE_ORDINAL",
    "VALUE",
    "QUALIFY",
    "WINDOW",
];

fn is_plain(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn reserved(name: &str) -> bool {
    kumosql_sql::token::is_reserved_keyword(name)
        || PSEUDO_KEYWORDS.contains(&name.to_ascii_uppercase().as_str())
}

fn parse_query(sql: &str) -> Option<Query> {
    match kumosql_sql::parse_statements(sql).ok()?.as_slice() {
        [Statement::Query(q)] => Some((**q).clone()),
        _ => None,
    }
}

fn print(query: &Query) -> String {
    kumosql_sql::printer::query_to_sql_compact(query)
}

fn column_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(p) => Some(p.iter().map(|i| i.value.clone()).collect()),
        _ => None,
    }
}

/// Output names of the leftmost root `SELECT`: `None` for an unnamed item, `*...` per star.
fn output_names(query: &Query) -> Option<Vec<Option<String>>> {
    let mut body = &query.body;
    loop {
        match body {
            SetExpr::SetOperation { left, .. } => body = left,
            SetExpr::Query(q) => return output_names(q),
            SetExpr::From(_) => return None,
            SetExpr::Select(s) => {
                let mut names = vec![Some(format!("{:?}", s.select_as))];
                for item in &s.projection {
                    names.push(match item {
                        SelectItem::Expr { expr, alias } => alias
                            .as_ref()
                            .map(|a| a.value.clone())
                            .or_else(|| expr.implicit_name()),
                        SelectItem::Wildcard(o) => Some(format!("*{o:?}")),
                        SelectItem::QualifiedWildcard { qualifier, options } => Some(format!(
                            "*{}{options:?}",
                            kumosql_sql::expr_to_sql(qualifier)
                        )),
                    });
                }
                return Some(names);
            }
        }
    }
}

// ------------------------------------------------------------------ tidy

/// `` `m.t` `` is the path `m.t`: give it its parts so it prints plainly (unless its first part
/// names a CTE or range variable, where the two read differently).
fn split_quoted_paths(query: &mut Query) {
    let names = range_and_cte_names(query);
    walk_refs_mut(query, &mut |factor, _| {
        let TableFactor::Table { name, .. } = factor else {
            return;
        };
        let [ident] = name.0.as_slice() else { return };
        if !ident.quoted || !ident.value.contains('.') {
            return;
        }
        let parts: Vec<&str> = ident.value.split('.').collect();
        if !(2..=3).contains(&parts.len()) || parts.iter().any(|p| p.is_empty()) {
            return;
        }
        if names.contains(&parts[0].to_lowercase()) {
            return;
        }
        name.0 = parts
            .iter()
            .map(|p| Ident {
                value: p.to_string(),
                quoted: !is_plain(p) || reserved(p),
            })
            .collect();
    });
}

/// Every range variable and CTE name of the tree, lower-cased.
fn range_and_cte_names(query: &Query) -> BTreeSet<String> {
    struct Names(BTreeSet<String>);
    impl Visitor for Names {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                for c in &w.ctes {
                    self.0.insert(c.name.value.to_lowercase());
                }
            }
        }
        fn visit_table_factor(&mut self, f: &TableFactor) {
            if let Some(n) = factor_name(f) {
                self.0.insert(n.to_lowercase());
            }
        }
    }
    let mut n = Names(BTreeSet::new());
    walk_query(query, &mut n);
    n.0
}

fn flatten_and(expr: &Expr) -> Vec<Expr> {
    match expr {
        Expr::Nested(inner)
            if !matches!(
                **inner,
                Expr::BinaryOp {
                    op: BinaryOperator::Or,
                    ..
                }
            ) =>
        {
            flatten_and(inner)
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = flatten_and(left);
            out.extend(flatten_and(right));
            out
        }
        other => vec![other.clone()],
    }
}

fn tidy_condition(condition: &mut Option<Expr>) {
    let Some(c) = condition.as_ref() else { return };
    if !matches!(
        c,
        Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        } | Expr::Nested(_)
    ) {
        return;
    }
    let parts = flatten_and(c);
    if parts.len() < 2 {
        return;
    }
    let mut seen = BTreeSet::new();
    let mut kept = Vec::new();
    for part in parts {
        let text = kumosql_sql::expr_to_sql(&part);
        if seen.contains(&text) && !crate::ast_util::expr_is_volatile(&part) {
            continue;
        }
        seen.insert(text);
        kept.push(part);
    }
    if let Some(rebuilt) = and_all(kept) {
        if kumosql_sql::expr_to_sql(&rebuilt) != kumosql_sql::expr_to_sql(c) {
            *condition = Some(rebuilt);
        }
    }
}

fn tidy_conditions(query: &mut Query) {
    for_each_query_mut(query, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            tidy_condition(&mut select.where_clause);
            tidy_condition(&mut select.having);
            tidy_condition(&mut select.qualify);
            for c in crate::ast_util::join_constraints_mut(&mut select.from) {
                if let JoinConstraint::On(e) = c {
                    let mut holder = Some(e.clone());
                    tidy_condition(&mut holder);
                    if let Some(h) = holder {
                        *e = h;
                    }
                }
            }
        }
    });
}

/// `m.orders AS orders` reads as `m.orders`: the implicit alias is the last path part.
fn drop_table_aliases(query: &mut Query) {
    for_each_query_mut(query, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for t in &select.from {
                for f in std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)) {
                    if let Some(n) = factor_name(f) {
                        *counts.entry(n.to_lowercase()).or_default() += 1;
                    }
                }
            }
            for t in &mut select.from {
                let mut factors: Vec<&mut TableFactor> = vec![&mut t.relation];
                factors.extend(t.joins.iter_mut().map(|j| &mut j.relation));
                for f in factors {
                    if let TableFactor::Table { name, alias, .. } = f {
                        let Some(a) = alias else { continue };
                        if a.value.eq_ignore_ascii_case(&name.base_name())
                            && counts.get(&a.value.to_lowercase()) == Some(&1)
                        {
                            *alias = None;
                        }
                    }
                }
            }
        }
    });
}

/// `SELECT t.a FROM m.t` reads as `SELECT a FROM m.t` when `t` is the scope's only source.
fn strip_qualifiers(query: &mut Query) {
    let range_names = range_and_cte_names(query);
    for_each_query_mut(query, &mut |q| {
        if !q.pipes.is_empty() {
            return;
        }
        let is_body = matches!(q.body, SetExpr::Select(_));
        let mut order = std::mem::take(&mut q.order_by);
        for select in body_selects_mut(&mut q.body) {
            let [twj] = select.from.as_slice() else {
                continue;
            };
            if !twj.joins.is_empty()
                || !matches!(
                    twj.relation,
                    TableFactor::Table { .. } | TableFactor::Derived { .. }
                )
            {
                continue;
            }
            let Some(name) = factor_name(&twj.relation).map(|n| n.to_lowercase()) else {
                continue;
            };
            let aliases: BTreeMap<String, Expr> = select
                .projection
                .iter()
                .filter_map(|i| match i {
                    SelectItem::Expr {
                        expr,
                        alias: Some(a),
                    } => Some((a.value.to_lowercase(), expr.clone())),
                    _ => None,
                })
                .collect();
            let strip = |e: &mut Expr, alias_sensitive: bool| {
                for_each_column_mut(e, &mut |c| {
                    let Expr::CompoundIdentifier(parts) = c else {
                        return;
                    };
                    if parts.len() != 2 || !parts[0].value.eq_ignore_ascii_case(&name) {
                        return;
                    }
                    let column = parts[1].value.to_lowercase();
                    if range_names.contains(&column) {
                        return; // an unqualified name that is also a range variable reads differently
                    }
                    if alias_sensitive {
                        if let Some(target) = aliases.get(&column) {
                            let same = matches!(
                                column_parts(target).as_deref(),
                                Some([n]) if n.eq_ignore_ascii_case(&column)
                            ) || matches!(
                                column_parts(target).as_deref(),
                                Some([t, n]) if n.eq_ignore_ascii_case(&column) && t.eq_ignore_ascii_case(&name)
                            );
                            if !same {
                                return; // the bare name would read the select-list alias
                            }
                        }
                    }
                    *c = Expr::Identifier(parts[1].clone());
                });
            };
            for item in &mut select.projection {
                match item {
                    SelectItem::Expr { expr, .. } => strip(expr, false),
                    SelectItem::QualifiedWildcard { qualifier, options } => {
                        if matches!(qualifier, Expr::Identifier(i) if i.value.eq_ignore_ascii_case(&name))
                        {
                            *item = SelectItem::Wildcard(std::mem::take(options));
                        }
                    }
                    SelectItem::Wildcard(_) => {}
                }
            }
            if let Some(w) = &mut select.where_clause {
                strip(w, false);
            }
            for e in select.having.iter_mut().chain(select.qualify.iter_mut()) {
                strip(e, true);
            }
            if let Some(GroupBy::Items(items)) = &mut select.group_by {
                for item in items {
                    if let GroupByItem::Expr(e) = item {
                        strip(e, true);
                    }
                }
            }
            if is_body {
                for o in &mut order {
                    strip(&mut o.expr, true);
                }
            }
        }
        q.order_by = order;
    });
}

fn drop_self_aliases(query: &mut Query) {
    for_each_query_mut(query, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            for item in &mut select.projection {
                if let SelectItem::Expr { expr, alias } = item {
                    if let (Some(a), Some(parts)) = (alias.as_ref(), column_parts(expr)) {
                        if parts.last() == Some(&a.value) {
                            *alias = None;
                        }
                    }
                }
            }
        }
    });
}

fn unquote(query: &mut Query) {
    fn ident(i: &mut Ident) {
        if i.quoted && is_plain(&i.value) && !reserved(&i.value) {
            i.quoted = false;
        }
    }
    kumosql_sql::walk_query_exprs_mut(query, &mut |e| match e {
        Expr::Identifier(i) => ident(i),
        Expr::CompoundIdentifier(parts) => parts.iter_mut().for_each(ident),
        _ => {}
    });
    walk_refs_mut(query, &mut |factor, _| {
        if let TableFactor::Table { name, alias, .. } = factor {
            if name.0.len() > 1 {
                name.0.iter_mut().for_each(ident);
            }
            if let Some(a) = alias {
                ident(a);
            }
        }
    });
    for_each_query_mut(query, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            for item in &mut select.projection {
                if let SelectItem::Expr { alias: Some(a), .. } = item {
                    ident(a);
                }
            }
            for t in &mut select.from {
                if let TableFactor::Derived { alias: Some(a), .. } = &mut t.relation {
                    ident(a);
                }
                for j in &mut t.joins {
                    if let TableFactor::Derived { alias: Some(a), .. } = &mut j.relation {
                        ident(a);
                    }
                }
            }
        }
        if let Some(w) = &mut q.with {
            for c in &mut w.ctes {
                ident(&mut c.name);
            }
        }
    });
}

fn tidy_tree(mut query: Query, unquote_names: bool) -> Query {
    split_quoted_paths(&mut query);
    tidy_conditions(&mut query);
    drop_table_aliases(&mut query);
    strip_qualifiers(&mut query);
    drop_self_aliases(&mut query);
    if unquote_names {
        unquote(&mut query);
    }
    query
}

/// Tidy `query` and check the text reads back as the same tree.
fn tidy_text(query: &Query) -> Option<String> {
    for unquote_names in [true, false] {
        let text = print(&tidy_tree(query.clone(), unquote_names));
        if let Some(again) = parse_query(&text) {
            if print(&again) == text {
                return Some(text);
            }
        }
    }
    None
}

/// A readable form of a query: redundant quoting, `x AS x` aliases, table aliases equal to the
/// table name, repeated conjuncts and single-source column qualifiers removed. Same semantics;
/// never fails (returns the input when it cannot tidy).
pub fn tidy(sql: &str, _columns: Option<&Columns>) -> String {
    Input::new(sql)
        .and_then(|input| {
            let tree = parse_query(input.masked())?;
            let text = tidy_text(&tree)?;
            if output_names(&parse_query(&text)?) != output_names(&tree) {
                return None;
            }
            input.restore(text)
        })
        .unwrap_or_else(|| sql.to_string())
}

// ------------------------------------------------------------------ passes

fn cte_counts(query: &Query) -> BTreeMap<String, usize> {
    struct Counts(BTreeMap<String, usize>);
    impl Visitor for Counts {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                for c in &w.ctes {
                    *self.0.entry(c.name.value.to_lowercase()).or_default() += 1;
                }
            }
        }
    }
    let mut c = Counts(BTreeMap::new());
    walk_query(query, &mut c);
    c.0
}

/// One-part table references by lower-case name, anywhere in the tree (CTE names are unique
/// wherever this is used, so a count is the number of reads of that CTE).
fn cte_ref_counts(query: &Query) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for (name, _, _) in collect_refs(query) {
        if let Some(p) = one_part(&name) {
            *out.entry(p.to_lowercase()).or_default() += 1;
        }
    }
    out
}

fn cte_body(query: &Query, name: &str) -> Option<Query> {
    struct Find<'a>(&'a str, Option<Query>);
    impl Visitor for Find<'_> {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                if w.recursive {
                    return;
                }
                for c in &w.ctes {
                    if c.name.value.eq_ignore_ascii_case(self.0) {
                        self.1 = Some((*c.query).clone());
                    }
                }
            }
        }
    }
    let mut f = Find(name, None);
    walk_query(query, &mut f);
    f.1
}

fn remove_cte(query: &mut Query, name: &str) {
    for_each_query_mut(query, &mut |q| {
        if let Some(w) = &mut q.with {
            w.ctes.retain(|c| !c.name.value.eq_ignore_ascii_case(name));
            if w.ctes.is_empty() {
                q.with = None;
            }
        }
    });
}

fn plain_select(query: &Query) -> Option<&Select> {
    if query.with.is_some()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || !query.pipes.is_empty()
    {
        return None;
    }
    match &query.body {
        SetExpr::Select(s) => Some(s),
        _ => None,
    }
}

/// The base table of `SELECT * FROM dataset.table [WHERE p]`, or `None`.
fn star_body(query: &Query, allow_where: bool) -> Option<(TableFactor, Option<Expr>)> {
    let select = plain_select(query)?;
    if select.distinct
        || select.select_as.is_some()
        || select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
        || (select.where_clause.is_some() && !allow_where)
    {
        return None;
    }
    let [twj] = select.from.as_slice() else {
        return None;
    };
    if !twj.joins.is_empty() {
        return None;
    }
    let source @ TableFactor::Table {
        name,
        system_time: None,
        sample: None,
        ..
    } = &twj.relation
    else {
        return None;
    };
    if name.parts().len() < 2 {
        return None;
    }
    let source_name = factor_name(source)?;
    let star = match select.projection.as_slice() {
        [SelectItem::Wildcard(o)] => o.except.is_empty() && o.replace.is_empty(),
        [SelectItem::QualifiedWildcard {
            qualifier: Expr::Identifier(q),
            options,
        }] => {
            q.value.eq_ignore_ascii_case(&source_name)
                && options.except.is_empty()
                && options.replace.is_empty()
        }
        _ => false,
    };
    if !star {
        return None;
    }
    Some((source.clone(), select.where_clause.clone()))
}

/// A derived table to fold: its position (entry, join), the table it reads, and the condition
/// that moves to the reader's `WHERE`.
type StarFold = ((usize, Option<usize>), TableFactor, Option<Expr>);

/// `(SELECT * FROM m.t [WHERE p]) AS d` is `m.t AS d` (with `p` moved out), and so is a CTE of
/// that form (without `WHERE`). Needs no column list.
fn fold_star_sources(root: &mut Query) -> bool {
    // CTEs first
    let counts = cte_counts(root);
    let mut target: Option<(String, TableFactor)> = None;
    {
        struct Find<'a>(&'a BTreeMap<String, usize>, Option<(String, TableFactor)>);
        impl Visitor for Find<'_> {
            fn visit_query(&mut self, q: &Query) {
                if self.1.is_some() {
                    return;
                }
                let Some(w) = &q.with else { return };
                if w.recursive {
                    return;
                }
                for c in &w.ctes {
                    let name = c.name.value.to_lowercase();
                    if self.0.get(&name) != Some(&1) {
                        continue;
                    }
                    if let Some((source, _)) = star_body(&c.query, false) {
                        if let TableFactor::Table { name: t, .. } = &source {
                            if t.parts()[0].eq_ignore_ascii_case(&name) {
                                continue;
                            }
                        }
                        self.1 = Some((name, source));
                        return;
                    }
                }
            }
        }
        let mut f = Find(&counts, None);
        walk_query(root, &mut f);
        if let Some(found) = f.1 {
            target = Some(found);
        }
    }
    if let Some((name, source)) = target {
        let refs = cte_ref_counts(root);
        if refs.get(&name).copied().unwrap_or(0) > 0 {
            let mut bare = source.clone();
            bare.set_alias(None);
            let mut ok = true;
            walk_refs_mut(root, &mut |factor, ctx| {
                if let TableFactor::Table { name: n, alias, .. } = factor {
                    if one_part(n).is_some_and(|p| p.to_lowercase() == name) {
                        if !ctx.plain || ctx.table_arg {
                            ok = false;
                            return;
                        }
                        let a = alias.clone().unwrap_or_else(|| Ident::new(n.base_name()));
                        let mut f = bare.clone();
                        f.set_alias(Some(a));
                        *factor = f;
                    }
                }
            });
            if ok {
                remove_cte(root, &name);
                return true;
            }
        }
    }
    // derived tables
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        for select in body_selects_mut(&mut q.body) {
            let single = select.from.len() == 1 && select.from[0].joins.is_empty();
            let mut found: Option<StarFold> = None;
            for (i, t) in select.from.iter().enumerate() {
                let items = std::iter::once((None, &t.relation)).chain(
                    t.joins
                        .iter()
                        .enumerate()
                        .map(|(j, x)| (Some(j), &x.relation)),
                );
                for (j, factor) in items {
                    let TableFactor::Derived {
                        subquery,
                        alias: Some(alias),
                        sample: None,
                    } = factor
                    else {
                        continue;
                    };
                    let Some((source, condition)) = star_body(subquery, single) else {
                        continue;
                    };
                    let mut moved = None;
                    if let Some(c) = condition {
                        if has_subquery(&c) || crate::ast_util::expr_is_volatile(&c) {
                            continue;
                        }
                        let inner = factor_name(&source).unwrap_or_default();
                        let mut c = c;
                        let mut ok = true;
                        for_each_column_mut(&mut c, &mut |e| {
                            if let Expr::CompoundIdentifier(parts) = e {
                                if parts.len() == 2 && parts[0].value.eq_ignore_ascii_case(&inner) {
                                    parts[0] = alias.clone();
                                } else if parts.len() >= 2 {
                                    ok = false;
                                }
                            }
                        });
                        if !ok {
                            continue;
                        }
                        moved = Some(c);
                    }
                    let mut replacement = source;
                    replacement.set_alias(Some(alias.clone()));
                    found = Some(((i, j), replacement, moved));
                    break;
                }
                if found.is_some() {
                    break;
                }
            }
            let Some(((i, j), replacement, moved)) = found else {
                continue;
            };
            match j {
                None => select.from[i].relation = replacement,
                Some(j) => select.from[i].joins[j].relation = replacement,
            }
            if let Some(m) = moved {
                let mut all = select
                    .where_clause
                    .as_ref()
                    .map(crate::ast_util::conjuncts)
                    .unwrap_or_default();
                all.push(m);
                select.where_clause = and_all(all);
            }
            changed = true;
            return;
        }
    });
    changed
}

/// The select list of a derived table or CTE that can be folded into its reader, as
/// lower-case name -> expression.
fn mergeable(body: &Query) -> Option<(Select, BTreeMap<String, Expr>)> {
    let select = plain_select(body)?;
    if select.distinct
        || select.select_as.is_some()
        || select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
        || select.from.is_empty()
        || query_is_volatile(body)
    {
        return None;
    }
    let mut mapping = BTreeMap::new();
    for item in &select.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return None;
        };
        if has_aggregate(expr) || has_window(expr) || has_subquery(expr) {
            return None;
        }
        let name = alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| expr.implicit_name())?;
        if mapping.insert(name.to_lowercase(), expr.clone()).is_some() {
            return None;
        }
    }
    Some((select.clone(), mapping))
}

fn wrap(target: &Expr) -> Expr {
    match target {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Literal(_)
        | Expr::Function(_)
        | Expr::Nested(_) => target.clone(),
        other => Expr::Nested(Box::new(other.clone())),
    }
}

fn select_has_subquery(select: &Select, order: &[OrderByExpr]) -> bool {
    let mut probe = select.clone();
    probe.from.clear();
    let mut q = Query::from_select(probe);
    q.order_by = order.to_vec();
    let mut count = 0;
    q.walk_selects(|_| count += 1);
    count > 1
}

/// Fold one derived table or single-use CTE into the select that reads it.
fn merge_once(root: &mut Query) -> bool {
    let counts = cte_counts(root);
    if counts.values().any(|c| *c > 1) {
        return false;
    }
    let refs = cte_ref_counts(root);
    let snapshot = root.clone();
    let mut merged_cte: Option<String> = None;
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed || !q.pipes.is_empty() {
            return;
        }
        let SetExpr::Select(select) = &mut q.body else {
            return;
        };
        if select_has_subquery(select, &q.order_by) {
            return;
        }
        let positions: Vec<(usize, Option<usize>)> = select
            .from
            .iter()
            .enumerate()
            .flat_map(|(i, t)| {
                std::iter::once((i, None)).chain((0..t.joins.len()).map(move |j| (i, Some(j))))
            })
            .collect();
        let sole = positions.len() == 1;
        let outer_join = select.from.iter().any(|t| {
            t.joins.iter().any(|j| {
                j.natural || matches!(j.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full)
            })
        });
        if !sole && outer_join {
            return;
        }
        for (i, j) in positions {
            let factor = match j {
                None => &select.from[i].relation,
                Some(j) => &select.from[i].joins[j].relation,
            };
            let (body, alias, cte) = match factor {
                TableFactor::Derived {
                    subquery,
                    alias: Some(a),
                    sample: None,
                } => ((**subquery).clone(), a.clone(), None),
                TableFactor::Table {
                    name,
                    alias,
                    system_time: None,
                    sample: None,
                } => {
                    let Some(n) = one_part(name) else { continue };
                    let lower = n.to_lowercase();
                    if counts.get(&lower) != Some(&1) || refs.get(&lower) != Some(&1) {
                        continue;
                    }
                    let Some(body) = cte_body(&snapshot, &n) else {
                        continue;
                    };
                    let a = alias.clone().unwrap_or_else(|| Ident::new(n.clone()));
                    (body, a, Some(n))
                }
                _ => continue,
            };
            let Some((inner, mapping)) = mergeable(&body) else {
                continue;
            };
            if !sole && (inner.from.len() != 1 || !inner.from[0].joins.is_empty()) {
                continue;
            }
            let output_names: BTreeSet<String> = select
                .projection
                .iter()
                .filter_map(|it| match it {
                    SelectItem::Expr { alias: Some(a), .. } => Some(a.value.to_lowercase()),
                    _ => None,
                })
                .collect();
            // the outer columns must all be attributable
            let mut probe = (**select).clone();
            probe.from.clear();
            let mut outer_cols: Vec<Vec<String>> = Vec::new();
            fn collect(e: &Expr, out: &mut Vec<Vec<String>>) {
                let mut copy = e.clone();
                for_each_column_mut(&mut copy, &mut |c| {
                    if let Some(p) = column_parts(c) {
                        out.push(p);
                    }
                });
            }
            for item in &probe.projection {
                match item {
                    SelectItem::Expr { expr, .. } => collect(expr, &mut outer_cols),
                    _ => {
                        outer_cols.push(vec!["*".into()]);
                    }
                }
            }
            for e in probe
                .where_clause
                .iter()
                .chain(probe.having.iter())
                .chain(probe.qualify.iter())
            {
                collect(e, &mut outer_cols);
            }
            if let Some(GroupBy::Items(items)) = &probe.group_by {
                for it in items {
                    if let GroupByItem::Expr(e) = it {
                        collect(e, &mut outer_cols);
                    }
                }
            }
            for o in &q.order_by {
                collect(&o.expr, &mut outer_cols);
            }
            for (k, t) in select.from.iter().enumerate() {
                for (m, join) in t.joins.iter().enumerate() {
                    if let JoinConstraint::On(e) = &join.constraint {
                        collect(e, &mut outer_cols);
                    }
                    if (k, Some(m)) == (i, j) {
                        if let JoinConstraint::Using(_) = join.constraint {
                            outer_cols.push(vec!["*".into()]);
                        }
                    }
                }
            }
            let mut ok = true;
            for parts in &outer_cols {
                match parts.as_slice() {
                    [star] if star == "*" => ok = false,
                    [c] => {
                        let c = c.to_lowercase();
                        if mapping.contains_key(&c) {
                            if !sole {
                                ok = false;
                            }
                        } else if sole && !output_names.contains(&c) {
                            ok = false; // a name no source is known to provide
                        }
                    }
                    [t, c] if t.eq_ignore_ascii_case(&alias.value) => {
                        if !mapping.contains_key(&c.to_lowercase()) {
                            ok = false;
                        }
                    }
                    [t, ..] if t.eq_ignore_ascii_case(&alias.value) => ok = false,
                    _ => {}
                }
            }
            // a name that is both an output alias and a folded column is ambiguous
            if output_names.iter().any(|n| mapping.contains_key(n)) {
                for it in &select.projection {
                    if let SelectItem::Expr {
                        expr,
                        alias: Some(a),
                    } = it
                    {
                        let n = a.value.to_lowercase();
                        if mapping.contains_key(&n)
                            && !matches!(column_parts(expr).as_deref(), Some(p) if p.last().is_some_and(|l| l.eq_ignore_ascii_case(&n)))
                        {
                            ok = false;
                        }
                    }
                }
            }
            if !ok {
                continue;
            }
            // rename the inner source when several sources share the scope
            let mut inner = inner;
            let mut mapping = mapping;
            if !sole {
                let inner_name = factor_name(&inner.from[0].relation).unwrap_or_default();
                let mut good = true;
                let mut requalify = |e: &mut Expr| {
                    for_each_column_mut(e, &mut |c| match c {
                        Expr::Identifier(id) => {
                            *c = Expr::CompoundIdentifier(vec![alias.clone(), id.clone()]);
                        }
                        Expr::CompoundIdentifier(p)
                            if p.len() == 2 && p[0].value.eq_ignore_ascii_case(&inner_name) =>
                        {
                            p[0] = alias.clone();
                        }
                        Expr::CompoundIdentifier(_) => good = false,
                        _ => {}
                    });
                };
                for v in mapping.values_mut() {
                    requalify(v);
                }
                if let Some(w) = &mut inner.where_clause {
                    requalify(w);
                }
                if !good {
                    continue;
                }
                inner.from[0].relation.set_alias(Some(alias.clone()));
            }
            // substitute
            let sub = |e: &mut Expr| {
                for_each_column_mut(e, &mut |c| {
                    let Some(parts) = column_parts(c) else { return };
                    let key = match parts.as_slice() {
                        [n] if sole => n.to_lowercase(),
                        [t, n] if t.eq_ignore_ascii_case(&alias.value) => n.to_lowercase(),
                        _ => return,
                    };
                    if let Some(target) = mapping.get(&key) {
                        *c = wrap(target);
                    }
                });
            };
            let mut outer = (**select).clone();
            for item in &mut outer.projection {
                if let SelectItem::Expr { expr, alias: a } = item {
                    let original = expr.implicit_name();
                    sub(expr);
                    if a.is_none() {
                        if let Some(name) = original {
                            if expr.implicit_name().as_deref() != Some(name.as_str()) {
                                *a = Some(Ident::new(name));
                            }
                        }
                    }
                }
            }
            for e in outer
                .where_clause
                .iter_mut()
                .chain(outer.having.iter_mut())
                .chain(outer.qualify.iter_mut())
            {
                sub(e);
            }
            if let Some(GroupBy::Items(items)) = &mut outer.group_by {
                for it in items {
                    if let GroupByItem::Expr(e) = it {
                        sub(e);
                    }
                }
            }
            for t in &mut outer.from {
                for join in &mut t.joins {
                    if let JoinConstraint::On(e) = &mut join.constraint {
                        sub(e);
                    }
                }
            }
            let mut order = q.order_by.clone();
            for o in &mut order {
                let alias_ref = matches!(&o.expr, Expr::Identifier(id) if output_names.contains(&id.value.to_lowercase()));
                if !alias_ref {
                    sub(&mut o.expr);
                }
            }
            let mut conds = outer
                .where_clause
                .as_ref()
                .map(crate::ast_util::conjuncts)
                .unwrap_or_default();
            conds.extend(
                inner
                    .where_clause
                    .as_ref()
                    .map(crate::ast_util::conjuncts)
                    .unwrap_or_default(),
            );
            if sole {
                outer.from = inner.from.clone();
            } else {
                let replacement = inner.from[0].relation.clone();
                match j {
                    None => outer.from[i].relation = replacement,
                    Some(j) => outer.from[i].joins[j].relation = replacement,
                }
            }
            outer.where_clause = and_all(conds);
            **select = outer;
            q.order_by = order;
            merged_cte = cte;
            changed = true;
            return;
        }
    });
    if let Some(name) = merged_cte {
        remove_cte(root, &name);
    }
    changed
}

/// Fold a filter-and-project query over a grouped or `DISTINCT` derived table into it:
/// `SELECT k, n FROM (SELECT k, COUNT(*) AS n FROM t GROUP BY k) AS d WHERE n > 1` is
/// `SELECT k, COUNT(*) AS n FROM t GROUP BY k HAVING COUNT(*) > 1`; over `SELECT DISTINCT` the
/// filter moves to the inner `WHERE` when the outer query keeps every column.
fn fold_outer_filter(root: &mut Query) -> bool {
    let counts = cte_counts(root);
    let refs = cte_ref_counts(root);
    let snapshot = root.clone();
    let mut merged_cte: Option<String> = None;
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed || !q.pipes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() {
            return;
        }
        let SetExpr::Select(outer) = &mut q.body else {
            return;
        };
        let [twj] = outer.from.as_slice() else { return };
        if !twj.joins.is_empty()
            || outer.distinct
            || outer.select_as.is_some()
            || outer.group_by.is_some()
            || outer.having.is_some()
            || outer.qualify.is_some()
            || !outer.window.is_empty()
        {
            return;
        }
        let own_parts: Vec<&Expr> = outer
            .projection
            .iter()
            .filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
            .chain(outer.where_clause.iter())
            .collect();
        if own_parts.len() != outer.projection.len() + usize::from(outer.where_clause.is_some()) {
            return; // a star
        }
        if own_parts
            .iter()
            .any(|e| has_subquery(e) || has_aggregate(e) || has_window(e))
        {
            return;
        }
        let (body, alias, cte) = match &twj.relation {
            TableFactor::Derived {
                subquery,
                alias: Some(a),
                sample: None,
            } => ((**subquery).clone(), a.value.to_lowercase(), None),
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let Some(n) = one_part(name) else { return };
                let lower = n.to_lowercase();
                if counts.get(&lower) != Some(&1) || refs.get(&lower) != Some(&1) {
                    return;
                }
                let Some(body) = cte_body(&snapshot, &n) else {
                    return;
                };
                let a = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or(lower);
                (body, a, Some(n))
            }
            _ => return,
        };
        let Some(inner) = plain_select(&body) else {
            return;
        };
        if inner.select_as.is_some() || inner.qualify.is_some() || !inner.window.is_empty() {
            return;
        }
        if inner.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, .. } => has_window(expr),
            _ => true,
        }) {
            return;
        }
        let grouped = inner.group_by.is_some()
            || inner.projection.iter().any(|i| match i {
                SelectItem::Expr { expr, .. } => has_aggregate(expr),
                _ => false,
            });
        if inner.distinct == grouped {
            return; // a plain derived table is the merge pass's job; DISTINCT over GROUP BY is not folded
        }
        let mut mapping: BTreeMap<String, Expr> = BTreeMap::new();
        for item in &inner.projection {
            let SelectItem::Expr { expr, alias } = item else {
                return;
            };
            let Some(name) = alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| expr.implicit_name())
            else {
                return;
            };
            if mapping.insert(name.to_lowercase(), expr.clone()).is_some() {
                return;
            }
        }
        if inner.distinct {
            // dropping a column from under DISTINCT changes multiplicities
            let mut picked = BTreeSet::new();
            for item in &outer.projection {
                let SelectItem::Expr { expr, .. } = item else {
                    return;
                };
                let Some(p) = column_parts(expr) else { return };
                picked.insert(p.last().cloned().unwrap_or_default().to_lowercase());
            }
            if picked != mapping.keys().cloned().collect() {
                return;
            }
        }
        let key_of = |p: &[String]| -> Option<String> {
            match p {
                [n] => Some(n.to_lowercase()),
                [t, n] if t.to_lowercase() == alias => Some(n.to_lowercase()),
                _ => None,
            }
        };
        // `e` with each column of the derived table replaced by the expression it names
        let substitute = |e: &Expr| -> Option<Expr> {
            if let Some(p) = column_parts(e) {
                return mapping.get(&key_of(&p)?).cloned();
            }
            let mut out = e.clone();
            let mut ok = true;
            for_each_column_mut(&mut out, &mut |c| {
                let Some(p) = column_parts(c) else { return };
                match key_of(&p).and_then(|k| mapping.get(&k)) {
                    Some(t) => *c = wrap(t),
                    None => ok = false,
                }
            });
            ok.then_some(out)
        };
        let mut projection = Vec::new();
        for item in &outer.projection {
            let SelectItem::Expr { expr, alias: a } = item else {
                return;
            };
            let Some(name) = a
                .as_ref()
                .map(|x| x.value.clone())
                .or_else(|| expr.implicit_name())
            else {
                return;
            };
            let Some(value) = substitute(expr) else {
                return;
            };
            let same =
                matches!(column_parts(&value).as_deref(), Some(p) if p.last() == Some(&name));
            projection.push(SelectItem::Expr {
                expr: value,
                alias: if same { None } else { Some(Ident::new(name)) },
            });
        }
        let condition = match &outer.where_clause {
            Some(w) => match substitute(w) {
                Some(c) => Some(c),
                None => return,
            },
            None => None,
        };
        let mut folded = inner.clone();
        folded.projection = projection;
        if let Some(c) = condition {
            let holder = if inner.distinct {
                &mut folded.where_clause
            } else {
                &mut folded.having
            };
            let mut all = holder
                .as_ref()
                .map(crate::ast_util::conjuncts)
                .unwrap_or_default();
            all.extend(crate::ast_util::conjuncts(&c));
            *holder = and_all(all);
        }
        **outer = folded;
        merged_cte = cte;
        changed = true;
    });
    if let Some(name) = merged_cte {
        remove_cte(root, &name);
    }
    changed
}

fn fixpoint(mut tree: Query, pass: fn(&mut Query) -> bool, limit: usize) -> Query {
    for _ in 0..limit {
        let mut next = tree.clone();
        if !pass(&mut next) || next == tree {
            break;
        }
        tree = next;
    }
    tree
}

fn eliminate_ctes(tree: Query) -> Query {
    let mut q = tree;
    let catalog = Catalog::default();
    for _ in 0..16 {
        let mut next = q.clone();
        if !crate::query_optimizer::rule_unused_cte(&mut next, &catalog) || next == q {
            break;
        }
        q = next;
    }
    q
}

fn simplify_tree(tree: &Query) -> Query {
    let mut q = tree.clone();
    for_each_query_mut(&mut q, &mut |x| {
        for s in body_selects_mut(&mut x.body) {
            simplify_select(s);
        }
    });
    for_each_query_mut(&mut q, &mut |x| {
        strip_query_parens(x);
    });
    q
}

fn as_ctes(tree: &Query) -> Option<Query> {
    let lifted = kumosql_prover::lift_subqueries(&print(tree));
    if lifted.lifted_subqueries == 0 || lifted.diagnostics.iter().any(|d| d.fatal) {
        return None;
    }
    parse_query(&lifted.sql)
}

fn pass_forms(tree: &Query, volatile: bool) -> Vec<Query> {
    if volatile {
        // nothing moves: only an unused CTE goes
        return vec![eliminate_ctes(tree.clone())];
    }
    let starred = fixpoint(tree.clone(), fold_star_sources, 16);
    let folded = eliminate_ctes(fixpoint(starred, merge_once, 32));
    let mut out = vec![folded.clone()];
    let having = fixpoint(folded.clone(), fold_outer_filter, 8);
    if having != folded {
        out.push(eliminate_ctes(fixpoint(having.clone(), merge_once, 32)));
        if let Some(c) = as_ctes(&having) {
            out.push(c);
        }
    }
    if let Some(c) = as_ctes(&folded) {
        out.push(c);
    }
    let simple: Vec<Query> = out.iter().map(simplify_tree).collect();
    out.extend(simple);
    let pruned: Vec<Query> = std::iter::once(tree)
        .chain(&out)
        .filter_map(|q| {
            let mut q = q.clone();
            (crate::prune_ctes::prune_cte_columns(&mut q) > 0).then_some(q)
        })
        .collect();
    out.extend(pruned);
    out
}

fn rule_forms(tree: &Query, columns: Option<&Columns>, volatile: bool) -> Vec<Query> {
    if volatile {
        return Vec::new();
    }
    let catalog = Catalog::with_columns(
        columns
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    rewrite_candidates(&print(tree), &catalog)
        .into_iter()
        .filter_map(|c| parse_query(&c.sql))
        .collect()
}

// ------------------------------------------------------------------ finishing

/// A select list naming every column of its only base table, in order, is that table's `*`.
fn collapse_stars(query: &mut Query, columns: &Columns) {
    for_each_query_mut(query, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            if select.distinct {
                continue;
            }
            let [twj] = select.from.as_slice() else {
                continue;
            };
            if !twj.joins.is_empty() {
                continue;
            }
            let TableFactor::Table { name, .. } = &twj.relation else {
                continue;
            };
            let Some(wanted) = columns.get(&name.dotted().to_lowercase()) else {
                continue;
            };
            if wanted.len() != select.projection.len() {
                continue;
            }
            let reference = factor_name(&twj.relation)
                .unwrap_or_default()
                .to_lowercase();
            let all = select.projection.iter().zip(wanted).all(|(item, col)| {
                let SelectItem::Expr { expr, alias } = item else {
                    return false;
                };
                if alias.as_ref().is_some_and(|a| a.value != *col) {
                    return false;
                }
                match column_parts(expr).as_deref() {
                    Some([n]) => n == col,
                    Some([t, n]) => n == col && t.to_lowercase() == reference,
                    _ => false,
                }
            });
            if all {
                select.projection = vec![SelectItem::Wildcard(WildcardOptions::default())];
            }
        }
    });
}

/// Qualifiers of columns that name no source of an enclosing select.
fn dangling(query: &Query) -> BTreeSet<String> {
    fn in_query(q: &Query, scope: &mut Vec<BTreeSet<String>>, out: &mut BTreeSet<String>) {
        if let Some(w) = &q.with {
            for c in &w.ctes {
                in_query(&c.query, scope, out);
            }
        }
        in_set_expr(&q.body, scope, out, &q.order_by);
    }
    fn in_set_expr(
        body: &SetExpr,
        scope: &mut Vec<BTreeSet<String>>,
        out: &mut BTreeSet<String>,
        order: &[OrderByExpr],
    ) {
        match body {
            SetExpr::Select(s) => {
                let mut names = BTreeSet::new();
                for t in &s.from {
                    for f in std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation))
                    {
                        if let Some(n) = factor_name(f) {
                            names.insert(n.to_lowercase());
                        }
                        if let TableFactor::Derived { subquery, .. } = f {
                            in_query(subquery, scope, out);
                        }
                    }
                }
                scope.push(names);
                let mut probe = (**s).clone();
                probe.from.clear();
                let mut exprs: Vec<Expr> = Vec::new();
                let mut q = Query::from_select(probe);
                q.order_by = order.to_vec();
                kumosql_sql::walk_query_exprs_mut(&mut q, &mut |e| exprs.push(e.clone()));
                for e in &exprs {
                    match e {
                        Expr::CompoundIdentifier(p) if p.len() >= 2 => {
                            let first = p[0].value.to_lowercase();
                            if !scope.iter().any(|names| names.contains(&first)) {
                                out.insert(first);
                            }
                        }
                        Expr::Subquery(sq) | Expr::Exists(sq) | Expr::ArraySubquery(sq) => {
                            in_query(sq, scope, out)
                        }
                        Expr::InSubquery { subquery, .. } => in_query(subquery, scope, out),
                        _ => {}
                    }
                }
                scope.pop();
            }
            SetExpr::Query(q) => in_query(q, scope, out),
            SetExpr::SetOperation { left, right, .. } => {
                in_set_expr(left, scope, out, &[]);
                in_set_expr(right, scope, out, &[]);
            }
            SetExpr::From(_) => {}
        }
    }
    let mut out = BTreeSet::new();
    in_query(query, &mut Vec::new(), &mut out);
    out
}

/// A CTE named like a dataset changes what `dataset.table` reads.
fn shadowed_paths(query: &Query) -> bool {
    let mut datasets = BTreeSet::new();
    for (name, _, _) in collect_refs(query) {
        let parts = name.parts();
        if parts.len() >= 2 {
            datasets.insert(parts[0].to_lowercase());
        }
    }
    cte_counts(query).keys().any(|c| datasets.contains(c))
}

fn score(sql: &str) -> Option<f64> {
    kumosql_sql::complexity(sql).ok().map(|c| c.score)
}

fn had_star(query: &Query) -> bool {
    let mut found = false;
    query.walk_selects(|s| {
        if s.projection.iter().any(SelectItem::is_star) {
            found = true;
        }
    });
    found
}

/// Candidate rewrites of one BigQuery query that score lower (or equal, with shorter text) on
/// [`kumosql_sql::complexity`], best first, at most [`DEFAULT_LIMIT`]. Never fails: anything that
/// is not one query that parses gives no candidates.
pub fn simpler_forms(sql: &str, columns: Option<&Columns>) -> Vec<String> {
    simpler_forms_with_limit(sql, columns, DEFAULT_LIMIT)
}

/// [`simpler_forms`] with a different cap.
pub fn simpler_forms_with_limit(sql: &str, columns: Option<&Columns>, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(input) = Input::new(sql) else {
        return Vec::new();
    };
    let sql = input.masked();
    let Some(mut original) = parse_query(sql) else {
        return Vec::new();
    };
    split_quoted_paths(&mut original);
    let Some(reference) = output_names(&original) else {
        return Vec::new();
    };
    let volatile = query_is_volatile(&original);
    let starred = had_star(&original);
    let shadowed = shadowed_paths(&original);
    let dangling_before = dangling(&original);

    let mut trees: Vec<Query> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    seen.insert(print(&original));
    let mut add = |found: Vec<Query>, trees: &mut Vec<Query>| -> Vec<Query> {
        let mut fresh = Vec::new();
        for t in found {
            if seen.insert(print(&t)) {
                fresh.push(t.clone());
                trees.push(t);
            }
        }
        fresh
    };
    let mut passes = add(pass_forms(&original, volatile), &mut trees);
    // `SELECT * FROM (q) AS d` is `q`
    if !volatile {
        if let Some(unwrapped) = crate::query_optimizer::rule_unwrap_root(&original) {
            let mut forms = vec![unwrapped.clone()];
            forms.extend(pass_forms(&unwrapped, volatile));
            passes.extend(add(forms, &mut trees));
        }
    }
    let rules = add(rule_forms(&original, columns, volatile), &mut trees);
    // one more round: the passes after the rules, and the rules after the first pass result
    for t in rules.iter().take(2) {
        add(pass_forms(t, volatile), &mut trees);
    }
    if let Some(t) = passes.first() {
        add(rule_forms(t, columns, volatile), &mut trees);
    }

    let base_score = score(sql).or_else(|| score(&tidy(sql, columns)));
    let base_length = tidy(sql, columns).len();
    let mut texts: BTreeSet<String> = BTreeSet::new();
    texts.insert(sql.to_string());
    let mut found: Vec<(f64, usize, usize, String)> = Vec::new();
    for tree in trees {
        let mut tree = tree;
        if starred {
            if let Some(c) = columns {
                collapse_stars(&mut tree, c);
            }
        }
        let Some(text) = tidy_text(&tree) else {
            continue;
        };
        if !texts.insert(text.clone()) {
            continue;
        }
        let Some(parsed) = parse_query(&text) else {
            continue;
        };
        if output_names(&parsed).as_ref() != Some(&reference) {
            continue;
        }
        if (!volatile && query_is_volatile(&parsed))
            || (!shadowed && shadowed_paths(&parsed))
            || !dangling(&parsed).is_subset(&dangling_before)
        {
            continue;
        }
        let Some(s) = score(&text) else { continue };
        if let Some(base) = base_score {
            if s > base || (s == base && text.len() >= base_length) {
                continue;
            }
        }
        let order = found.len();
        found.push((s, text.len(), order, text));
    }
    found.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    found
        .into_iter()
        .filter_map(|f| input.restore(f.3))
        .take(limit)
        .collect()
}
