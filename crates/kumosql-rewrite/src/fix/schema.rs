//! Schema-aware fixes for two SQLFluff rules.
//!
//! * `AM04` (`ambiguous.column_count`): a `*`, `t.*`, `* EXCEPT (...)` or `* REPLACE (...)` select
//!   item becomes the explicit, ordered column list it stands for. Columns come from the
//!   [`TypeCatalog`] for tables and from the query itself for CTEs and derived tables.
//! * `ST11` (`structure.unused_join`): a `LEFT JOIN` whose source nothing reads is removed, only
//!   when every left row is proven to match at most one joined row: the `ON` equalities (or `USING`
//!   columns) cover a unique key of the joined source. Keys come from the caller's `unique_keys`
//!   (explicit) or are proven from a CTE or derived table (`DISTINCT`, `GROUP BY` columns,
//!   `LIMIT 1`, a `UNION DISTINCT`, or a key of its single source projected unchanged).
//!
//! Unknown is preferred to wrong: anything the inputs do not settle leaves the SQL alone, and
//! [`apply`] answers `None`. AM04 edits replace only the star item's own bytes, so comments and
//! layout elsewhere survive verbatim. ST11 deletes the join's source range only when the resulting
//! tree matches the intended edit.
//!
//! Scope: the statement's query, its CTEs, derived tables and set-operation branches. Selects in
//! expression subqueries (`EXISTS`, `IN`, scalar) and pipe syntax are left alone.

use super::UniqueKeys;

use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, ident_to_sql};
use kumosql_sql::token::Span;

use kumosql_types::TypeCatalog;

/// Apply `rule` (`AM04`/`ambiguous.column_count` or `ST11`/`structure.unused_join`) to one
/// statement. `unique_keys` maps a table name (spelled as for the catalog: full name or a unique
/// suffix, case and backticks ignored) to its unique column sets. `None` when the rule does not
/// apply, nothing changes, or the change cannot be proven safe.
pub(super) fn apply(
    sql: &str,
    rule: &str,
    catalog: &TypeCatalog,
    unique_keys: &UniqueKeys,
) -> Option<String> {
    let cx = Cx {
        catalog,
        unique_keys,
    };
    let fixed = match rule.trim().to_ascii_lowercase().as_str() {
        "am04" | "ambiguous.column_count" => expand_wildcards(sql, &cx)?,
        "st11" | "structure.unused_join" => remove_unused_joins(sql, &cx)?,
        _ => return None,
    };
    (fixed != sql).then_some(fixed)
}

struct Cx<'a> {
    catalog: &'a TypeCatalog,
    unique_keys: &'a UniqueKeys,
}

/// What a relation is known to hold: its ordered output column names and the column sets
/// (lower-case) that are unique in it. An empty key means at most one row.
#[derive(Debug, Clone, Default)]
struct Rel {
    cols: Vec<String>,
    keys: Vec<Vec<String>>,
}

impl Rel {
    fn has_col(&self, name: &str) -> bool {
        self.cols.iter().any(|c| c.eq_ignore_ascii_case(name))
    }

    fn has_duplicate_cols(&self) -> bool {
        let mut seen = std::collections::HashSet::new();
        self.cols.iter().any(|c| !seen.insert(c.to_lowercase()))
    }
}

/// CTE names in scope, innermost last; `None` for a CTE whose columns are not known.
type Scope = Vec<(String, Option<Rel>)>;

/// A FROM source of a select.
struct Source {
    /// The name that qualifies its columns: the alias, or a table's last name part.
    range: Option<Ident>,
    rel: Rel,
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl Cx<'_> {
    fn table_keys(&self, name: &str) -> Vec<Vec<String>> {
        let Some(keys) = super::table_keys(self.catalog, self.unique_keys, name) else {
            return Vec::new();
        };
        keys.iter()
            .filter(|key| !key.is_empty())
            .map(|key| key.iter().map(|c| c.to_lowercase()).collect())
            .collect()
    }

    fn lookup_cte<'s>(&self, name: &ObjectName, scope: &'s Scope) -> Option<&'s Option<Rel>> {
        let [part] = name.0.as_slice() else {
            return None;
        };
        if part.value.contains('.') {
            return None;
        }
        scope
            .iter()
            .rev()
            .find(|(cte, _)| eq_ci(cte, &part.value))
            .map(|(_, rel)| rel)
    }

    /// The relation a FROM item reads, with its range name.
    fn source(&self, factor: &TableFactor, scope: &Scope) -> Option<Source> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let rel = match self.lookup_cte(name, scope) {
                    Some(rel) => rel.clone()?,
                    None => {
                        let spelled = name.parts().join(".");
                        let cols = self.catalog.lookup(&spelled)?;
                        Rel {
                            cols: cols.iter().map(|c| c.name.clone()).collect(),
                            keys: self.table_keys(&spelled),
                        }
                    }
                };
                let range = alias
                    .clone()
                    .or_else(|| name.parts().last().map(|p| Ident::new(p.clone())));
                Some(Source { range, rel })
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => Some(Source {
                range: alias.clone(),
                rel: self.query_rel(subquery, scope)?,
            }),
            _ => None,
        }
    }

    /// Every source of a select in FROM order, or `None` if one is not known.
    fn sources(&self, select: &Select, scope: &Scope) -> Option<Vec<Source>> {
        let mut out = Vec::new();
        for t in &select.from {
            out.push(self.source(&t.relation, scope)?);
            for join in &t.joins {
                out.push(self.source(&join.relation, scope)?);
            }
        }
        Some(out)
    }

    fn with_scope(&self, query: &Query, scope: &Scope) -> Scope {
        let mut inner = scope.clone();
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                let rel = if with.recursive {
                    None
                } else {
                    self.query_rel(&cte.query, &inner)
                };
                inner.push((cte.name.value.clone(), rel));
            }
        }
        inner
    }

    fn query_rel(&self, query: &Query, scope: &Scope) -> Option<Rel> {
        if query.is_pipe() {
            return None;
        }
        let scope = self.with_scope(query, scope);
        let mut rel = self.set_rel(&query.body, &scope)?;
        if let Some(limit) = &query.limit {
            if limit.offset.is_none()
                && matches!(&limit.count, Expr::Literal(Literal::Int(n)) if n.trim() == "1" || n.trim() == "0")
            {
                rel.keys.push(Vec::new());
            }
        }
        Some(rel)
    }

    fn set_rel(&self, body: &SetExpr, scope: &Scope) -> Option<Rel> {
        match body {
            SetExpr::Select(select) => self.select_rel(select, scope),
            SetExpr::Query(q) => self.query_rel(q, scope),
            SetExpr::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                left,
                right,
            } => {
                if mode.is_some() || corresponding.is_some() {
                    return None;
                }
                let left = self.set_rel(left, scope)?;
                let right = self.set_rel(right, scope);
                if right
                    .as_ref()
                    .is_some_and(|r| r.cols.len() != left.cols.len())
                {
                    return None;
                }
                let distinct = *quantifier != SetQuantifier::All;
                let mut keys = match op {
                    SetOperator::Union => Vec::new(),
                    // A subset of the left rows keeps the left keys.
                    SetOperator::Except | SetOperator::Intersect => left.keys.clone(),
                };
                if distinct && !left.has_duplicate_cols() {
                    keys.push(left.cols.iter().map(|c| c.to_lowercase()).collect());
                }
                Some(Rel {
                    cols: left.cols,
                    keys,
                })
            }
            SetExpr::From(_) => None,
        }
    }

    fn select_rel(&self, select: &Select, scope: &Scope) -> Option<Rel> {
        if select.select_as.is_some() {
            return None;
        }
        let sources = if select
            .projection
            .iter()
            .any(|i| !matches!(i, SelectItem::Expr { .. }))
            || select.from.len() == 1
        {
            self.sources(select, scope)
        } else {
            None
        };
        let mut cols = Vec::new();
        // For each output column, the source column it passes through unchanged, if any.
        let mut passthrough: Vec<Option<(usize, String)>> = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Expr { expr, .. } => {
                    cols.push(item.output_name()?);
                    passthrough.push(sources.as_ref().and_then(|s| plain_column(expr, s)));
                }
                _ => {
                    let sources = sources.as_ref()?;
                    for col in expand_item(item, sources, &select.from)? {
                        cols.push(col.name.clone());
                        passthrough.push(col.origin.map(|(s, c)| (s, c.to_lowercase())));
                    }
                }
            }
        }
        let out = Rel {
            cols,
            keys: Vec::new(),
        };
        let mut keys = Vec::new();
        let output_of = |source: usize, col: &str| {
            passthrough
                .iter()
                .position(|p| p.as_ref().is_some_and(|(s, c)| *s == source && c == col))
                .map(|i| out.cols[i].to_lowercase())
        };
        if select.distinct && !out.has_duplicate_cols() {
            keys.push(out.cols.iter().map(|c| c.to_lowercase()).collect());
        }
        match &select.group_by {
            Some(GroupBy::Items(items)) => {
                if let Some(key) = group_key(items, &select.projection) {
                    keys.push(key);
                }
            }
            Some(GroupBy::All) => {}
            None => {
                // One source, no joins: its keys hold for the rows that pass the filter.
                if let (Some(sources), [single]) = (&sources, select.from.as_slice()) {
                    if single.joins.is_empty() && sources.len() == 1 {
                        for key in &sources[0].rel.keys {
                            if let Some(mapped) = key
                                .iter()
                                .map(|c| output_of(0, c))
                                .collect::<Option<Vec<_>>>()
                            {
                                keys.push(mapped);
                            }
                        }
                    }
                }
            }
        }
        if out.has_duplicate_cols() {
            keys.retain(|k| {
                k.iter()
                    .all(|c| out.cols.iter().filter(|o| eq_ci(o, c)).count() == 1)
            });
        }
        Some(Rel { keys, ..out })
    }
}

/// The source column an expression reads unchanged: `c` (one source has it) or `r.c`.
fn plain_column(expr: &Expr, sources: &[Source]) -> Option<(usize, String)> {
    match expr {
        Expr::Identifier(id) => {
            let mut owners = sources
                .iter()
                .enumerate()
                .filter(|(_, s)| s.rel.has_col(&id.value));
            match (owners.next(), owners.next()) {
                (Some((i, _)), None) => Some((i, id.value.clone())),
                _ => None,
            }
        }
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            let i = range_index(&parts[0].value, sources)?;
            sources[i]
                .rel
                .has_col(&parts[1].value)
                .then(|| (i, parts[1].value.clone()))
        }
        _ => None,
    }
}

fn range_index(name: &str, sources: &[Source]) -> Option<usize> {
    let mut found = sources
        .iter()
        .enumerate()
        .filter(|(_, s)| s.range.as_ref().is_some_and(|r| eq_ci(&r.value, name)));
    match (found.next(), found.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// The output names a plain-column `GROUP BY` makes unique.
fn group_key(items: &[GroupByItem], projection: &[SelectItem]) -> Option<Vec<String>> {
    let mut key = Vec::new();
    for item in items {
        let GroupByItem::Expr(expr) = item else {
            return None;
        };
        // An integer literal is an ordinal: it names a select item by position,
        // never a projected literal that happens to be spelled the same.
        if let Expr::Literal(Literal::Int(n)) = expr {
            let index = n.parse::<usize>().ok()?.checked_sub(1)?;
            let p @ SelectItem::Expr { .. } = projection.get(index)? else {
                return None;
            };
            key.push(p.output_name()?.to_lowercase());
            continue;
        }
        let found = projection.iter().find_map(|p| match p {
            SelectItem::Expr { expr: e, alias } => {
                let by_alias = matches!((expr, alias), (Expr::Identifier(g), Some(a)) if eq_ci(&g.value, &a.value));
                (e == expr || by_alias).then(|| p.output_name()).flatten()
            }
            _ => None,
        })?;
        key.push(found.to_lowercase());
    }
    Some(key)
}

/// One column a star item stands for.
struct Expanded {
    /// Its output name.
    name: String,
    /// The text that replaces the star for this column.
    text: String,
    /// The source index and source column it passes through, when unchanged.
    origin: Option<(usize, String)>,
}

/// The ordered columns of a star item, or `None` when they are not certain.
fn expand_item(
    item: &SelectItem,
    sources: &[Source],
    from: &[TableWithJoins],
) -> Option<Vec<Expanded>> {
    let (chosen, options, qualifier_text): (Vec<usize>, &WildcardOptions, Option<String>) =
        match item {
            SelectItem::Expr { .. } => return None,
            SelectItem::Wildcard(options) => {
                // USING and NATURAL merge columns: their `*` is not a plain concatenation.
                if from
                    .iter()
                    .flat_map(|t| &t.joins)
                    .any(|j| j.natural || matches!(j.constraint, JoinConstraint::Using(_)))
                {
                    return None;
                }
                ((0..sources.len()).collect(), options, None)
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                let Expr::Identifier(name) = qualifier else {
                    return None;
                };
                let i = range_index(&name.value, sources)?;
                // A name that is both a range and a column is not certain.
                if sources.iter().any(|s| s.rel.has_col(&name.value)) {
                    return None;
                }
                (vec![i], options, Some(ident_to_sql(name)))
            }
        };
    if sources.is_empty() {
        return None;
    }
    let qualify_all = qualifier_text.is_some()
        || sources.len() > 1
        || sources.iter().any(|s| {
            s.range
                .as_ref()
                .is_some_and(|r| sources.iter().any(|o| o.rel.has_col(&r.value)))
        });
    let mut out = Vec::new();
    for &i in &chosen {
        let source = &sources[i];
        if source.rel.has_duplicate_cols() || source.rel.cols.is_empty() {
            return None;
        }
        let prefix = match (&qualifier_text, qualify_all) {
            (Some(q), _) => Some(q.clone()),
            (None, true) => Some(ident_to_sql(source.range.as_ref()?)),
            (None, false) => None,
        };
        for col in &source.rel.cols {
            let ident = ident_to_sql(&Ident::new(col.clone()));
            out.push(Expanded {
                name: col.clone(),
                text: match &prefix {
                    Some(p) => format!("{p}.{ident}"),
                    None => ident,
                },
                origin: Some((i, col.clone())),
            });
        }
    }
    for except in &options.except {
        let before = out.len();
        out.retain(|c| !eq_ci(&c.name, &except.value));
        if out.len() == before {
            return None;
        }
    }
    for replace in &options.replace {
        let alias = replace.alias.as_ref()?;
        let mut hits = out.iter_mut().filter(|c| eq_ci(&c.name, &alias.value));
        let (Some(hit), None) = (hits.next(), hits.next()) else {
            return None;
        };
        // The expression text is filled in by the caller from the source; mark the slot.
        hit.text = format!("\u{0}{}", ident_to_sql(alias));
        hit.origin = None;
    }
    (!out.is_empty()).then_some(out)
}

// ----------------------------------------------------------------------------------- AM04

fn expand_wildcards(sql: &str, cx: &Cx<'_>) -> Option<String> {
    let parsed = kumosql_sql::parse_statement_with_spans(sql).ok()?;
    let query = parsed.value.query()?;
    let bound = parsed.spans.bind_statement(&parsed.value);
    let mut edits: Vec<(Span, String)> = Vec::new();
    let mut walker = Am04 {
        cx,
        sql,
        bound: &bound,
        edits: &mut edits,
    };
    walker.query(query, &Vec::new());
    super::splice(sql, edits)
}

struct Am04<'a, 'b> {
    cx: &'a Cx<'a>,
    sql: &'a str,
    bound: &'a kumosql_sql::BoundSourceMap<'b>,
    edits: &'a mut Vec<(Span, String)>,
}

impl Am04<'_, '_> {
    fn query(&mut self, query: &Query, scope: &Scope) {
        if query.is_pipe() {
            return;
        }
        let mut inner = scope.clone();
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                self.query(&cte.query, &inner);
                let rel = if with.recursive {
                    None
                } else {
                    self.cx.query_rel(&cte.query, &inner)
                };
                inner.push((cte.name.value.clone(), rel));
            }
        }
        self.set_expr(&query.body, &inner);
    }

    fn set_expr(&mut self, body: &SetExpr, scope: &Scope) {
        match body {
            SetExpr::Select(select) => self.select(select, scope),
            SetExpr::Query(q) => self.query(q, scope),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left, scope);
                self.set_expr(right, scope);
            }
            SetExpr::From(_) => {}
        }
    }

    fn factor(&mut self, factor: &TableFactor, scope: &Scope) {
        match factor {
            TableFactor::Derived { subquery, .. } => self.query(subquery, scope),
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&table.relation, scope);
                for join in &table.joins {
                    self.factor(&join.relation, scope);
                }
            }
            _ => {}
        }
    }

    fn select(&mut self, select: &Select, scope: &Scope) {
        for t in &select.from {
            self.factor(&t.relation, scope);
            for join in &t.joins {
                self.factor(&join.relation, scope);
            }
        }
        if select
            .projection
            .iter()
            .all(|i| matches!(i, SelectItem::Expr { .. }))
        {
            return;
        }
        let Some(sources) = self.cx.sources(select, scope) else {
            return;
        };
        for item in &select.projection {
            let options = match item {
                SelectItem::Expr { .. } => continue,
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => o,
            };
            let Some(cols) = expand_item(item, &sources, &select.from) else {
                continue;
            };
            let Ok(spans) = self.bound.select_item(item) else {
                continue;
            };
            let Some(texts) = cols
                .iter()
                .map(|c| self.column_text(c, options))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let separator = self.separator(spans.item.start);
            self.edits.push((spans.item, texts.join(&separator)));
        }
    }

    fn column_text(&self, col: &Expanded, options: &WildcardOptions) -> Option<String> {
        let Some(alias) = col.text.strip_prefix('\u{0}') else {
            return Some(col.text.clone());
        };
        let replace = options
            .replace
            .iter()
            .find(|r| r.alias.as_ref().is_some_and(|a| eq_ci(&a.value, &col.name)))?;
        let expr = match self.bound.expr_span(&replace.expr) {
            Ok(span) => self.sql[span.start..span.end].to_string(),
            Err(_) => expr_to_sql(&replace.expr),
        };
        Some(format!("{expr} AS {alias}"))
    }

    /// One item per line when the star starts its own line, else `, `.
    fn separator(&self, start: usize) -> String {
        let line_start = self.sql[..start].rfind('\n').map_or(0, |i| i + 1);
        let indent = &self.sql[line_start..start];
        if line_start > 0 && indent.chars().all(|c| c == ' ' || c == '\t') {
            format!(",\n{indent}")
        } else {
            ", ".to_string()
        }
    }
}

// ----------------------------------------------------------------------------------- ST11

fn remove_unused_joins(sql: &str, cx: &Cx<'_>) -> Option<String> {
    let mut current = sql.to_string();
    // Each pass removes one join and reparses, so later proofs see the rewritten query.
    for _ in 0..64 {
        let parsed = kumosql_sql::parse_statement_with_spans(&current).ok()?;
        let Some(target) = find_unused_join(&parsed.value, cx) else {
            break;
        };
        let mut edited = parsed.value.clone();
        let mut index = 0;
        selects_mut(
            crate::ast_util::statement_query_mut(&mut edited)?,
            &mut |select| {
                if index == target.select {
                    select.from[target.from].joins.remove(target.join);
                }
                index += 1;
            },
        );
        let bound = parsed.spans.bind_statement(&parsed.value);
        // Delete the join's own bytes (and the whitespace before it); keep the candidate whose
        // result parses to exactly the edited tree.
        current = join_ranges(&current, target.original, &bound)?
            .into_iter()
            .map(|(start, end)| {
                let start = current[..start]
                    .trim_end_matches([' ', '\t', '\r', '\n'])
                    .len();
                format!("{}{}", &current[..start], &current[end..])
            })
            .find(|candidate| {
                kumosql_sql::parse_statement(candidate).is_ok_and(|reparsed| reparsed == edited)
            })?;
    }
    (current != sql).then_some(current)
}

/// Byte ranges that may hold `join` in `sql`, from its `LEFT` keyword to the end of its
/// constraint: the one anchored on its `ON` expression, or each `LEFT [OUTER] JOIN name [[AS]
/// alias] USING (cols)` that spells its `USING` columns.
fn join_ranges(
    sql: &str,
    join: &Join,
    bound: &kumosql_sql::BoundSourceMap<'_>,
) -> Option<Vec<(usize, usize)>> {
    use kumosql_sql::token::Punct;
    let tokens = kumosql_sql::tokenize(sql).ok()?;
    // The `LEFT` that opens the join whose `JOIN` keyword is at `join_at`.
    let left_of = |join_at: usize| -> Option<usize> {
        let mut i = join_at.checked_sub(1)?;
        if tokens[i].is_keyword("OUTER") {
            i = i.checked_sub(1)?;
        }
        tokens[i].is_keyword("LEFT").then_some(i)
    };
    match &join.constraint {
        JoinConstraint::On(on) => {
            let span = bound.expr_span(on).ok()?;
            let first = tokens.iter().position(|t| t.span.start == span.start)?;
            let on_kw = first.checked_sub(1)?;
            if !tokens[on_kw].is_keyword("ON") {
                return None;
            }
            // Back over the relation to the nearest `JOIN` outside parentheses.
            let mut depth = 0usize;
            let mut i = on_kw;
            let join_at = loop {
                i = i.checked_sub(1)?;
                let t = &tokens[i];
                if t.is_punct(Punct::RParen) {
                    depth += 1;
                } else if t.is_punct(Punct::LParen) {
                    depth = depth.checked_sub(1)?;
                } else if depth == 0 && t.is_keyword("JOIN") {
                    break i;
                }
            };
            Some(vec![(tokens[left_of(join_at)?].span.start, span.end)])
        }
        JoinConstraint::Using(cols) => {
            let mut out = Vec::new();
            for (join_at, _) in tokens
                .iter()
                .enumerate()
                .filter(|(_, t)| t.is_keyword("JOIN"))
            {
                let Some(left) = left_of(join_at) else {
                    continue;
                };
                let mut i = join_at + 1;
                while tokens.get(i).is_some_and(|t| {
                    (t.is_word() && !t.is_keyword("USING") && !t.is_keyword("ON"))
                        || matches!(t.kind, kumosql_sql::TokenKind::QuotedIdentifier(_))
                        || t.text == "."
                }) {
                    i += 1;
                }
                if !tokens.get(i).is_some_and(|t| t.is_keyword("USING"))
                    || !tokens.get(i + 1).is_some_and(|t| t.is_punct(Punct::LParen))
                {
                    continue;
                }
                let mut j = i + 2;
                let mut spelled = Vec::new();
                while let Some(t) = tokens.get(j) {
                    if t.is_punct(Punct::RParen) {
                        break;
                    }
                    if !t.is_punct(Punct::Comma) {
                        spelled.push(t.text.trim_matches('`').to_string());
                    }
                    j += 1;
                }
                let matches = spelled.len() == cols.len()
                    && spelled.iter().zip(cols).all(|(s, c)| eq_ci(s, &c.value));
                if matches && j < tokens.len() {
                    out.push((tokens[left].span.start, tokens[j].span.end));
                }
            }
            Some(out)
        }
        JoinConstraint::None => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct JoinAt<'q> {
    original: &'q Join,
    select: usize,
    from: usize,
    join: usize,
}

/// Visit the selects in the order [`St11`] numbers them: CTEs, then the body; a select before
/// the derived tables of its FROM; set-operation branches left to right.
fn selects_mut(query: &mut Query, f: &mut dyn FnMut(&mut Select)) {
    if query.is_pipe() {
        return;
    }
    if let Some(with) = &mut query.with {
        for cte in &mut with.ctes {
            selects_mut(&mut cte.query, f);
        }
    }
    set_selects_mut(&mut query.body, f);
}

fn set_selects_mut(body: &mut SetExpr, f: &mut dyn FnMut(&mut Select)) {
    match body {
        SetExpr::Select(select) => {
            f(select);
            for t in &mut select.from {
                factor_selects_mut(&mut t.relation, f);
                for join in &mut t.joins {
                    factor_selects_mut(&mut join.relation, f);
                }
            }
        }
        SetExpr::Query(q) => selects_mut(q, f),
        SetExpr::SetOperation { left, right, .. } => {
            set_selects_mut(left, f);
            set_selects_mut(right, f);
        }
        SetExpr::From(_) => {}
    }
}

fn factor_selects_mut(factor: &mut TableFactor, f: &mut dyn FnMut(&mut Select)) {
    if let TableFactor::Derived { subquery, .. } = factor {
        selects_mut(subquery, f);
    }
}

fn find_unused_join<'q>(statement: &'q Statement, cx: &Cx<'_>) -> Option<JoinAt<'q>> {
    let mut walker = St11 {
        cx,
        index: 0,
        found: None,
    };
    walker.query(statement.query()?, &Vec::new());
    walker.found
}

struct St11<'a, 'q> {
    cx: &'a Cx<'a>,
    index: usize,
    found: Option<JoinAt<'q>>,
}

impl<'q> St11<'_, 'q> {
    fn query(&mut self, query: &'q Query, scope: &Scope) {
        if query.is_pipe() || self.found.is_some() {
            return;
        }
        let mut inner = scope.clone();
        if let Some(with) = &query.with {
            for cte in &with.ctes {
                self.query(&cte.query, &inner);
                let rel = if with.recursive {
                    None
                } else {
                    self.cx.query_rel(&cte.query, &inner)
                };
                inner.push((cte.name.value.clone(), rel));
            }
        }
        // The query's own ORDER BY reads the body's sources when the body is a plain select.
        let order_by: Vec<&Expr> = query
            .order_by
            .iter()
            .flat_map(|o| std::iter::once(&o.expr).chain(o.collate.iter()))
            .chain(
                query
                    .limit
                    .iter()
                    .flat_map(|l| std::iter::once(&l.count).chain(l.offset.iter())),
            )
            .collect();
        self.set_expr(&query.body, &inner, &order_by);
    }

    fn set_expr(&mut self, body: &'q SetExpr, scope: &Scope, outer: &[&Expr]) {
        if self.found.is_some() {
            return;
        }
        match body {
            SetExpr::Select(select) => {
                let index = self.index;
                self.index += 1;
                if let Some((from, join)) = self.removable(select, scope, outer) {
                    self.found = Some(JoinAt {
                        original: &select.from[from].joins[join],
                        select: index,
                        from,
                        join,
                    });
                    return;
                }
                for t in &select.from {
                    self.factor(&t.relation, scope);
                    for join in &t.joins {
                        self.factor(&join.relation, scope);
                    }
                }
            }
            SetExpr::Query(q) => self.query(q, scope),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left, scope, &[]);
                self.set_expr(right, scope, &[]);
            }
            SetExpr::From(_) => {}
        }
    }

    fn factor(&mut self, factor: &'q TableFactor, scope: &Scope) {
        if let TableFactor::Derived { subquery, .. } = factor {
            self.query(subquery, scope);
        }
    }

    fn removable(&self, select: &Select, scope: &Scope, outer: &[&Expr]) -> Option<(usize, usize)> {
        for (fi, t) in select.from.iter().enumerate() {
            for ji in 0..t.joins.len() {
                if self.join_is_unused(select, fi, ji, scope, outer) {
                    return Some((fi, ji));
                }
            }
        }
        None
    }

    fn join_is_unused(
        &self,
        select: &Select,
        fi: usize,
        ji: usize,
        scope: &Scope,
        outer: &[&Expr],
    ) -> bool {
        let join = &select.from[fi].joins[ji];
        if join.kind != JoinKind::Left || join.natural {
            return false;
        }
        let Some(source) = self.cx.source(&join.relation, scope) else {
            return false;
        };
        // USING names are not expressions, so the expression visitor below cannot see
        // a downstream join reading a column supplied by this one.
        if select.from[fi].joins[ji + 1..].iter().any(|later| {
            later.natural
                || matches!(&later.constraint, JoinConstraint::Using(cols)
                if cols.iter().any(|col| source.rel.has_col(&col.value)))
        }) {
            return false;
        }
        let range = source.range.as_ref().map(|r| r.value.as_str());
        let using: Vec<&str> = match &join.constraint {
            JoinConstraint::Using(cols) => cols.iter().map(|c| c.value.as_str()).collect(),
            _ => Vec::new(),
        };
        // 1. At most one match per left row.
        let equated: Vec<String> = match &join.constraint {
            JoinConstraint::On(on) => {
                let Some(range) = range else {
                    return false;
                };
                let mut conjuncts = Vec::new();
                split_and(on, &mut conjuncts);
                conjuncts
                    .into_iter()
                    .filter_map(|c| keyed_equality(c, range, &source.rel))
                    .collect()
            }
            JoinConstraint::Using(_) => using.iter().map(|c| c.to_lowercase()).collect(),
            JoinConstraint::None => return false,
        };
        let unique = source
            .rel
            .keys
            .iter()
            .any(|key| key.iter().all(|k| equated.iter().any(|e| e == k)));
        if !unique {
            return false;
        }
        // 2. Nothing else reads the joined source: check the select without this join (its
        // relation and ON gone) and the enclosing query's ORDER BY / LIMIT.
        if select
            .projection
            .iter()
            .any(|item| matches!(item, SelectItem::Wildcard(_)))
        {
            return false;
        }
        let mut rest = select.clone();
        rest.from[fi].joins.remove(ji);
        let mut finder = Finder::new(range, &source.rel, &using);
        walk_select(&rest, &mut finder);
        for expr in outer {
            walk_expr(expr, &mut finder);
        }
        !finder.found
    }
}

fn split_and<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            split_and(left, out);
            split_and(right, out);
        }
        Expr::Nested(inner) => split_and(inner, out),
        other => out.push(other),
    }
}

/// `range.col = <expr not reading range>` (either order): the lower-case `col`.
fn keyed_equality(expr: &Expr, range: &str, rel: &Rel) -> Option<String> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = expr
    else {
        return None;
    };
    let side = |key: &Expr, other: &Expr| -> Option<String> {
        let key = strip_nested(key);
        let Expr::CompoundIdentifier(parts) = key else {
            return None;
        };
        let [r, c] = parts.as_slice() else {
            return None;
        };
        // A volatile expression could produce a different comparison value for each right row.
        if !matches!(
            strip_nested(other),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_)
        ) {
            return None;
        }
        (eq_ci(&r.value, range) && rel.has_col(&c.value) && !mentions(other, Some(range), rel, &[]))
            .then(|| c.value.to_lowercase())
    };
    side(left, right).or_else(|| side(right, left))
}

fn strip_nested(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => strip_nested(inner),
        other => other,
    }
}

/// Finds what may read the source named `range` with columns `rel`: a path through `range`, the
/// bare range name, or a bare name the source has (other than a `USING` column). Subqueries are
/// searched too; a shadowing name inside them still counts (conservative).
struct Finder<'a> {
    range: Option<&'a str>,
    rel: &'a Rel,
    using: &'a [&'a str],
    found: bool,
}

impl<'a> Finder<'a> {
    fn new(range: Option<&'a str>, rel: &'a Rel, using: &'a [&'a str]) -> Self {
        Finder {
            range,
            rel,
            using,
            found: false,
        }
    }

    fn reads(&self, name: &str) -> bool {
        self.range.is_some_and(|r| eq_ci(r, name))
            || (self.rel.has_col(name) && !self.using.iter().any(|u| eq_ci(u, name)))
    }
}

impl Visitor for Finder<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        let hit = match expr {
            Expr::Identifier(id) => self.reads(&id.value),
            Expr::CompoundIdentifier(parts) => parts.first().is_some_and(|p| self.reads(&p.value)),
            _ => false,
        };
        self.found |= hit;
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        // `FROM range.array_column` inside a subquery.
        if let (TableFactor::Table { name, .. }, Some(r)) = (factor, self.range) {
            self.found |= name.0.len() > 1 && eq_ci(r, &name.0[0].value);
        }
    }
}

fn mentions(expr: &Expr, range: Option<&str>, rel: &Rel, using: &[&str]) -> bool {
    let mut finder = Finder::new(range, rel, using);
    walk_expr(expr, &mut finder);
    finder.found
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_types::GType;

    fn catalog() -> TypeCatalog {
        let mut c = TypeCatalog::new();
        let cols = |names: &[&str]| {
            names
                .iter()
                .map(|n| (n.to_string(), Some(GType::Int64)))
                .collect::<Vec<_>>()
        };
        c.add_table(
            "proj.ds.orders",
            cols(&["order_id", "customer_id", "total"]),
        );
        c.add_table(
            "proj.ds.customers",
            cols(&["customer_id", "name", "region"]),
        );
        c.add_table("proj.ds.events", cols(&["customer_id", "kind"]));
        c
    }

    fn keys() -> UniqueKeys {
        let mut k = UniqueKeys::new();
        k.insert("proj.ds.customers".into(), vec![vec!["customer_id".into()]]);
        k.insert("proj.ds.orders".into(), vec![vec!["order_id".into()]]);
        k
    }

    fn fix(sql: &str, rule: &str) -> Option<String> {
        apply(sql, rule, &catalog(), &keys())
    }

    // ------------------------------------------------------------------- AM04

    #[test]
    fn expands_star_in_catalog_order() {
        assert_eq!(
            fix("SELECT * FROM ds.orders", "AM04").as_deref(),
            Some("SELECT order_id, customer_id, total FROM ds.orders")
        );
    }

    #[test]
    fn rule_names_are_accepted() {
        assert!(fix("SELECT * FROM ds.orders", "ambiguous.column_count").is_some());
        assert!(fix("SELECT * FROM ds.orders", "LT01").is_none());
    }

    #[test]
    fn qualifies_columns_across_joins_in_from_order() {
        assert_eq!(
            fix(
                "SELECT * FROM orders o JOIN customers c ON o.customer_id = c.customer_id",
                "AM04"
            )
            .as_deref(),
            Some(
                "SELECT o.order_id, o.customer_id, o.total, c.customer_id, c.name, c.region \
                 FROM orders o JOIN customers c ON o.customer_id = c.customer_id"
            )
        );
    }

    #[test]
    fn expands_qualified_star_except_and_replace() {
        assert_eq!(
            fix(
                "SELECT c.* EXCEPT (region), o.* REPLACE (o.total * 2 AS total) FROM orders o \
                 JOIN customers c USING (customer_id)",
                "AM04"
            )
            .as_deref(),
            Some(
                "SELECT c.customer_id, c.name, o.order_id, o.customer_id, o.total * 2 AS total \
                 FROM orders o JOIN customers c USING (customer_id)"
            )
        );
    }

    #[test]
    fn keeps_comments_and_layout() {
        let sql = "-- head\nSELECT\n    *  -- all\nFROM orders /* keep */\n";
        assert_eq!(
            fix(sql, "AM04").as_deref(),
            Some(
                "-- head\nSELECT\n    order_id,\n    customer_id,\n    total  -- all\nFROM orders /* keep */\n"
            )
        );
    }

    #[test]
    fn expands_through_ctes_and_derived_tables() {
        let sql = "WITH a AS (SELECT order_id, total AS amount FROM orders) \
                   SELECT * FROM (SELECT * FROM a) AS d";
        assert_eq!(
            fix(sql, "AM04").as_deref(),
            Some(
                "WITH a AS (SELECT order_id, total AS amount FROM orders) \
                 SELECT order_id, amount FROM (SELECT order_id, amount FROM a) AS d"
            )
        );
    }

    #[test]
    fn leaves_unknown_and_merged_stars_alone() {
        assert_eq!(fix("SELECT * FROM unknown_table", "AM04"), None);
        assert_eq!(
            fix(
                "SELECT * FROM orders JOIN customers USING (customer_id)",
                "AM04"
            ),
            None
        );
        assert_eq!(fix("SELECT * FROM UNNEST([1, 2]) AS x", "AM04"), None);
        assert_eq!(fix("SELECT * EXCEPT (nope) FROM orders", "AM04"), None);
        assert_eq!(fix("SELECT order_id FROM orders", "AM04"), None);
        assert_eq!(fix("FROM orders |> SELECT *", "AM04"), None);
    }

    #[test]
    fn quotes_reserved_column_names() {
        let mut c = TypeCatalog::new();
        c.add_table("t", vec![("select".into(), None), ("ok".into(), None)]);
        assert_eq!(
            apply("SELECT * FROM t", "AM04", &c, &UniqueKeys::new()).as_deref(),
            Some("SELECT `select`, ok FROM t")
        );
    }

    #[test]
    fn expands_set_operation_branches() {
        assert_eq!(
            fix("SELECT * FROM events UNION ALL SELECT * FROM events", "AM04").as_deref(),
            Some(
                "SELECT customer_id, kind FROM events UNION ALL SELECT customer_id, kind FROM events"
            )
        );
    }

    // ------------------------------------------------------------------- ST11

    #[test]
    fn removes_left_join_on_explicit_key() {
        assert_eq!(
            fix(
                "SELECT o.order_id, o.total FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id WHERE o.total > 0",
                "ST11"
            )
            .as_deref(),
            Some("SELECT o.order_id, o.total FROM orders o WHERE o.total > 0")
        );
        assert!(fix(
            "SELECT o.order_id FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id",
            "structure.unused_join"
        )
        .is_some());
    }

    #[test]
    fn keeps_comments_when_removing() {
        let sql = "SELECT\n  o.order_id -- id\nFROM orders AS o\nLEFT JOIN customers AS c\n  ON o.customer_id = c.customer_id\nWHERE o.total > 0 /* positive */\n";
        assert_eq!(
            fix(sql, "ST11").as_deref(),
            Some(
                "SELECT\n  o.order_id -- id\nFROM orders AS o\nWHERE o.total > 0 /* positive */\n"
            )
        );
    }

    #[test]
    fn keeps_joins_that_may_multiply_or_are_read() {
        // No key on events.
        assert_eq!(
            fix(
                "SELECT o.order_id FROM orders o LEFT JOIN events e ON e.customer_id = o.customer_id",
                "ST11"
            ),
            None
        );
        // Key not covered by the equality.
        assert_eq!(
            fix(
                "SELECT o.order_id FROM orders o LEFT JOIN customers c ON c.name = o.customer_id",
                "ST11"
            ),
            None
        );
        // Read in the projection, in WHERE, through a star, and as a bare column.
        for sql in [
            "SELECT o.order_id FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id JOIN regions r USING (region)",
            "SELECT c.name FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id",
            "SELECT o.order_id FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id WHERE c.region = 1",
            "SELECT * FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id",
            "SELECT region FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id",
            "SELECT o.order_id FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id ORDER BY c.name",
            "SELECT (SELECT c.name) FROM orders o LEFT JOIN customers c ON c.customer_id = o.customer_id",
        ] {
            assert_eq!(fix(sql, "ST11"), None, "{sql}");
        }
        // Inner joins filter rows.
        assert_eq!(
            fix(
                "SELECT o.order_id FROM orders o JOIN customers c ON c.customer_id = o.customer_id",
                "ST11"
            ),
            None
        );
    }

    #[test]
    fn using_columns_cover_the_key() {
        assert_eq!(
            fix(
                "SELECT customer_id, order_id FROM orders LEFT JOIN customers USING (customer_id)",
                "ST11"
            )
            .as_deref(),
            Some("SELECT customer_id, order_id FROM orders")
        );
    }

    #[test]
    fn proves_keys_of_derived_tables_and_ctes() {
        let grouped = "WITH k AS (SELECT customer_id, COUNT(*) AS n FROM events GROUP BY customer_id) \
                       SELECT o.order_id FROM orders o LEFT JOIN k ON k.customer_id = o.customer_id";
        assert_eq!(
            fix(grouped, "ST11").as_deref(),
            Some(
                "WITH k AS (SELECT customer_id, COUNT(*) AS n FROM events GROUP BY customer_id) \
                 SELECT o.order_id FROM orders o"
            )
        );
        let distinct = "SELECT o.order_id FROM orders o \
                        LEFT JOIN (SELECT DISTINCT customer_id FROM events) e ON e.customer_id = o.customer_id";
        assert_eq!(
            fix(distinct, "ST11").as_deref(),
            Some("SELECT o.order_id FROM orders o")
        );
        let passthrough = "SELECT o.order_id FROM orders o \
                           LEFT JOIN (SELECT customer_id AS id, name FROM customers WHERE region = 1) c ON c.id = o.customer_id";
        assert_eq!(
            fix(passthrough, "ST11").as_deref(),
            Some("SELECT o.order_id FROM orders o")
        );
        let not_unique = "SELECT o.order_id FROM orders o \
                          LEFT JOIN (SELECT customer_id FROM events) e ON e.customer_id = o.customer_id";
        assert_eq!(fix(not_unique, "ST11"), None);
    }

    #[test]
    fn reads_group_by_ordinals_by_position() {
        // GROUP BY 1 groups by customer_id, so the constant column is no key:
        // joining on it repeats each matching order once per customer.
        for fanout in [
            "WITH d AS (SELECT customer_id, 1 AS one FROM events GROUP BY 1) \
             SELECT o.order_id FROM orders o LEFT JOIN d ON d.one = o.customer_id",
            "WITH d AS (SELECT 2 AS two, customer_id FROM events GROUP BY 2) \
             SELECT o.order_id FROM orders o LEFT JOIN d ON d.two = o.customer_id",
            "SELECT o.order_id FROM orders o \
             LEFT JOIN (SELECT customer_id, 1 AS one FROM events GROUP BY 1) d ON d.one = o.customer_id",
        ] {
            assert_eq!(fix(fanout, "ST11"), None, "{fanout}");
        }
        let ordinal = "SELECT o.order_id FROM orders o \
                       LEFT JOIN (SELECT customer_id, 1 AS one FROM events GROUP BY 1) d \
                       ON d.customer_id = o.customer_id";
        assert_eq!(
            fix(ordinal, "ST11").as_deref(),
            Some("SELECT o.order_id FROM orders o")
        );
    }

    #[test]
    fn removes_several_unused_joins() {
        let sql = "SELECT o.order_id FROM orders o \
                   LEFT JOIN customers c ON c.customer_id = o.customer_id \
                   LEFT JOIN orders o2 ON o2.order_id = o.order_id";
        assert_eq!(
            fix(sql, "ST11").as_deref(),
            Some("SELECT o.order_id FROM orders o")
        );
    }
}
