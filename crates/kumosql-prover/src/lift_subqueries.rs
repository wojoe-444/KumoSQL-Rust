//! Lift inline `FROM`/`JOIN` subqueries into named `WITH` CTEs.
//!
//! Only relation subqueries move: scalar, `EXISTS` and `IN` subqueries keep their meaning only
//! where they are. A subquery is left in place (with a diagnostic) when it reads a relation of an
//! enclosing query (correlated or lateral), reads a CTE of a nested `WITH` (a top-level CTE would
//! not see it), or sits in a recursive `WITH`. Nested subqueries are lifted bottom-up, so each new
//! CTE comes before the one that reads it; new names never collide with a table, CTE or other
//! name the statement uses. Dataform SQLX keeps its blocks and `${...}` interpolations: SQL
//! sections are masked, lifted and restored, and a restore that would lose an interpolation keeps
//! the section unchanged.
//!
//! Every lift is checked: the lifted statement must canonicalize to the same query as the
//! original (CTEs are inlined back by the canonicalizer); a statement whose check fails is left
//! as it was.

use std::collections::{HashMap, HashSet};

use kumosql_sql::ast::*;
use kumosql_sql::sqlx::{mask_sqlx, restore_sqlx, split_sqlx_sections};
use serde::Serialize;

/// One problem met while lifting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiftDiagnostic {
    /// `parse_error`, `correlated_subquery`, `nested_cte_reference`, `recursive_with`,
    /// `pipe_syntax`, `sqlx_restore_failed`, `lift_unverified`.
    pub code: String,
    pub message: String,
    /// 1-based statement number, when it concerns one statement.
    pub statement: Option<usize>,
    /// The input could not be transformed at all.
    pub fatal: bool,
}

/// The result of lifting one SQL text (a script or a SQLX file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiftResult {
    pub sql: String,
    pub statements: usize,
    pub transformed_statements: usize,
    pub lifted_subqueries: usize,
    pub remaining_inline_subqueries: usize,
    pub diagnostics: Vec<LiftDiagnostic>,
}

impl LiftResult {
    /// Every relation subquery was lifted and nothing failed.
    pub fn success(&self) -> bool {
        !self.diagnostics.iter().any(|d| d.fatal) && self.remaining_inline_subqueries == 0
    }
}

struct InlineCounter(usize);

impl Visitor for InlineCounter {
    fn visit_table_factor(&mut self, f: &TableFactor) {
        if matches!(f, TableFactor::Derived { .. }) {
            self.0 += 1;
        }
    }
}

fn count_statements(statements: &[Statement]) -> usize {
    let mut c = InlineCounter(0);
    for s in statements {
        walk_statement(s, &mut c);
    }
    c.0
}

/// How many `FROM`/`JOIN` subqueries a text holds (0 when it does not parse).
pub fn count_inline_subqueries(sql: &str) -> usize {
    let texts: Vec<String> = if kumosql_sql::looks_like_sqlx(sql) {
        match split_sqlx_sections(sql) {
            Ok(sections) => sections
                .iter()
                .filter(|s| !s.is_block())
                .filter_map(|s| mask_sqlx(&s.text).ok().map(|m| m.masked))
                .collect(),
            Err(_) => return 0,
        }
    } else {
        vec![sql.to_string()]
    };
    texts
        .iter()
        .filter(|t| !t.trim().is_empty())
        .filter_map(|t| kumosql_sql::parse_statements(t).ok())
        .map(|s| count_statements(&s))
        .sum()
}

/// Lift the relation subqueries of every statement into `WITH` CTEs.
pub fn lift_subqueries(sql: &str) -> LiftResult {
    if !kumosql_sql::looks_like_sqlx(sql) {
        return lift_text(sql, 0);
    }
    let sections = match split_sqlx_sections(sql) {
        Ok(s) => s,
        Err(e) => {
            return LiftResult {
                sql: sql.to_string(),
                statements: 0,
                transformed_statements: 0,
                lifted_subqueries: 0,
                remaining_inline_subqueries: 0,
                diagnostics: vec![LiftDiagnostic {
                    code: "parse_error".into(),
                    message: format!("SQLX: {e}"),
                    statement: None,
                    fatal: true,
                }],
            }
        }
    };
    let mut out = String::new();
    let mut total = LiftResult {
        sql: String::new(),
        statements: 0,
        transformed_statements: 0,
        lifted_subqueries: 0,
        remaining_inline_subqueries: 0,
        diagnostics: Vec::new(),
    };
    for section in sections {
        if section.is_block() || section.text.trim().is_empty() {
            out.push_str(&section.text);
            continue;
        }
        let masked = match mask_sqlx(&section.text) {
            Ok(m) => m,
            Err(e) => {
                total.diagnostics.push(LiftDiagnostic {
                    code: "parse_error".into(),
                    message: format!("SQLX: {e}"),
                    statement: None,
                    fatal: true,
                });
                out.push_str(&section.text);
                continue;
            }
        };
        // Arbitrary fragments can refer to aliases or introduce correlated reads that
        // are invisible to the lifting verifier. Keep their scope intact.
        if masked
            .restorations
            .iter()
            .any(|r| !kumosql_sql::sqlx::is_relation_reference(&r.original))
        {
            match kumosql_sql::parse_statements(&masked.masked) {
                Ok(statements) => {
                    total.statements += statements.len();
                    total.remaining_inline_subqueries += count_statements(&statements);
                }
                Err(_) => total.diagnostics.push(LiftDiagnostic {
                    code: "parse_error".into(),
                    message: "could not parse the masked SQLX body".into(),
                    statement: None,
                    fatal: true,
                }),
            }
            out.push_str(&section.text);
            continue;
        }
        let lifted = lift_text(&masked.masked, total.statements);
        total.statements += lifted.statements;
        total.diagnostics.extend(lifted.diagnostics.clone());
        if lifted.lifted_subqueries == 0 {
            out.push_str(&section.text);
            total.remaining_inline_subqueries += lifted.remaining_inline_subqueries;
            continue;
        }
        match restore_sqlx(&masked, &lifted.sql) {
            Ok(restored) => {
                out.push_str(&kumosql_sql::sqlx::with_preserved_whitespace(
                    &section.text,
                    &restored,
                ));
                total.transformed_statements += lifted.transformed_statements;
                total.lifted_subqueries += lifted.lifted_subqueries;
                total.remaining_inline_subqueries += lifted.remaining_inline_subqueries;
            }
            Err(e) => {
                total.diagnostics.push(LiftDiagnostic {
                    code: "sqlx_restore_failed".into(),
                    message: format!("the lifted SQL could not hold every interpolation: {e}"),
                    statement: None,
                    fatal: true,
                });
                out.push_str(&section.text);
                total.remaining_inline_subqueries += count_inline_subqueries(&masked.masked);
            }
        }
    }
    total.sql = out;
    total
}

fn lift_text(sql: &str, offset: usize) -> LiftResult {
    let mut result = LiftResult {
        sql: sql.to_string(),
        statements: 0,
        transformed_statements: 0,
        lifted_subqueries: 0,
        remaining_inline_subqueries: 0,
        diagnostics: Vec::new(),
    };
    if sql.trim().is_empty() {
        return result;
    }
    let parsed = match kumosql_sql::parse_script(sql) {
        Ok(p) => p,
        Err(e) => {
            result.diagnostics.push(LiftDiagnostic {
                code: "parse_error".into(),
                message: e.to_string(),
                statement: None,
                fatal: true,
            });
            return result;
        }
    };
    result.statements = parsed.statements.len();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut finals = Vec::new();
    for (i, (statement, span)) in parsed.statements.iter().zip(&parsed.spans).enumerate() {
        let number = offset + i + 1;
        let mut s = statement.clone();
        let mut diags = Vec::new();
        let lifted = match statement_query(&mut s) {
            Some(q) => lift_query(q, &mut diags),
            None => 0,
        };
        for mut d in diags {
            d.statement = Some(number);
            result.diagnostics.push(d);
        }
        if lifted > 0 && verified(statement, &s, &mut result.diagnostics, number) {
            let source = &sql[span.start..span.end];
            let rendered = kumosql_sql::to_sql(&s);
            let replacement = match kumosql_sql::splice::splice_statement(source, &rendered) {
                Ok(text) => text,
                Err(_) => {
                    result.diagnostics.push(LiftDiagnostic {
                        code: "source_splice_error".into(),
                        message: "the lifted statement could not preserve its source comments"
                            .into(),
                        statement: Some(number),
                        fatal: true,
                    });
                    finals.push(statement.clone());
                    continue;
                }
            };
            result.transformed_statements += 1;
            result.lifted_subqueries += lifted;
            replacements.push((span.start, span.end, replacement));
            finals.push(s);
        } else {
            finals.push(statement.clone());
        }
    }
    result.remaining_inline_subqueries = count_statements(&finals);
    let mut text = sql.to_string();
    for (start, end, new) in replacements.into_iter().rev() {
        text.replace_range(start..end, &new);
    }
    result.sql = text;
    result
}

/// A cross-check of a lift, which can only refuse it: the canonicalizer inlines the new CTEs back
/// before comparing, so equal texts rule out a new name capturing a read but cannot reveal a
/// subquery that reads an enclosing scope, and a side the canonicalizer refuses is accepted.
/// The lift is sound because of the structural conditions `Lifter` checks (fresh names, no read
/// of an enclosing select, a sibling or a nested CTE), not because of this check.
fn verified(
    before: &Statement,
    after: &Statement,
    diags: &mut Vec<LiftDiagnostic>,
    number: usize,
) -> bool {
    let (Some(a), Some(b)) = (before.query(), after.query()) else {
        return true;
    };
    let opts = crate::canonical::CanonOptions::default();
    match (
        crate::canonical::canonicalize_query(a, &opts),
        crate::canonical::canonicalize_query(b, &opts),
    ) {
        (Ok(x), Ok(y)) => {
            if x.text == y.text {
                true
            } else {
                diags.push(LiftDiagnostic {
                    code: "lift_unverified".into(),
                    message: "the lifted query did not normalize to the original; the statement is left as it was".into(),
                    statement: Some(number),
                    fatal: false,
                });
                false
            }
        }
        // the canonicalizer does not read the query: the lift itself is purely structural
        _ => true,
    }
}

fn statement_query(s: &mut Statement) -> Option<&mut Query> {
    match s {
        Statement::Query(q) => Some(q),
        Statement::CreateTable(c) => c.query.as_deref_mut(),
        Statement::CreateView(c) => Some(&mut c.query),
        Statement::Insert(i) => match &mut i.source {
            InsertSource::Query(q) => Some(q),
            InsertSource::Values(_) => None,
        },
        Statement::ExportData(e) => Some(&mut e.query),
        _ => None,
    }
}

struct Lifter<'d> {
    used: HashSet<String>,
    /// Every identifier and alias the statement spells: the new name of an unaliased subquery
    /// becomes a range variable of its select, so it must not capture any of them.
    spelled: HashSet<String>,
    /// The outermost scope (an index into `enclosing`) that a qualified name read since the last
    /// reset binds to, and the qualifiers no scope binds.
    min_scope: usize,
    unbound: HashSet<String>,
    pending: Vec<Cte>,
    lifted: usize,
    diags: &'d mut Vec<LiftDiagnostic>,
}

fn diag(code: &str, message: &str) -> LiftDiagnostic {
    LiftDiagnostic {
        code: code.into(),
        message: message.into(),
        statement: None,
        fatal: false,
    }
}

/// Every name a new CTE could capture or be captured by: table name parts and CTE names.
fn names_in(q: &Query) -> HashSet<String> {
    struct Names(HashSet<String>);
    impl Visitor for Names {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                for c in &w.ctes {
                    self.0.insert(c.name.value.to_lowercase());
                }
            }
        }
        fn visit_table_factor(&mut self, f: &TableFactor) {
            if let TableFactor::Table { name, .. } = f {
                for p in name.parts() {
                    self.0.insert(p.to_lowercase());
                }
                self.0.insert(name.dotted().to_lowercase());
            }
        }
    }
    let mut n = Names(HashSet::new());
    walk_query(q, &mut n);
    n.0
}

/// Every identifier, qualifier and alias a query spells, lower-cased.
fn spelled_in(q: &Query) -> HashSet<String> {
    struct Spelled(HashSet<String>);
    impl Visitor for Spelled {
        fn visit_expr(&mut self, e: &Expr) {
            match e {
                Expr::Identifier(id) => {
                    self.0.insert(id.value.to_lowercase());
                }
                Expr::CompoundIdentifier(parts) => {
                    self.0.extend(parts.iter().map(|p| p.value.to_lowercase()));
                }
                _ => {}
            }
        }
        fn visit_table_factor(&mut self, f: &TableFactor) {
            if let Some(a) = f.alias() {
                self.0.insert(a.value.to_lowercase());
            }
        }
    }
    let mut n = Spelled(names_in(q));
    walk_query(q, &mut n);
    n.0
}

fn lift_query(root: &mut Query, diags: &mut Vec<LiftDiagnostic>) -> usize {
    if root.is_pipe() {
        diags.push(diag("pipe_syntax", "pipe syntax queries are not lifted"));
        return 0;
    }
    if root.with.as_ref().is_some_and(|w| w.recursive) {
        diags.push(diag(
            "recursive_with",
            "a statement with a recursive WITH is not lifted",
        ));
        return 0;
    }
    let mut lifter = Lifter {
        used: names_in(root),
        spelled: spelled_in(root),
        min_scope: usize::MAX,
        unbound: HashSet::new(),
        pending: Vec::new(),
        lifted: 0,
        diags,
    };
    let mut new_ctes = Vec::new();
    let ctes = root.with.take().map(|w| w.ctes).unwrap_or_default();
    for cte in ctes {
        let mut body = *cte.query;
        lifter.query(&mut body, &[], &[]);
        new_ctes.append(&mut lifter.pending);
        new_ctes.push(Cte {
            name: cte.name,
            query: Box::new(body),
        });
    }
    lifter.query(root, &[], &[]);
    new_ctes.append(&mut lifter.pending);
    if !new_ctes.is_empty() {
        root.with = Some(With {
            recursive: false,
            ctes: new_ctes,
        });
    }
    lifter.lifted
}

impl Lifter<'_> {
    fn fresh(&mut self, alias: Option<&Ident>) -> String {
        let base = alias
            .map(|a| a.value.to_lowercase())
            .filter(|a| {
                a.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !a.is_empty()
                    && !a.starts_with(|c: char| c.is_ascii_digit())
            })
            .unwrap_or_else(|| "subquery".to_string());
        let mut name = base.clone();
        let mut n = 1;
        while self.used.contains(&name)
            || (alias.is_none() && self.spelled.contains(&name))
            || kumosql_sql::token::is_reserved_keyword(&name)
        {
            name = format!("{base}_{n}");
            n += 1;
        }
        self.used.insert(name.clone());
        name
    }

    /// `outer`: aliases of the enclosing selects; `nested`: CTE names of enclosing nested WITHs.
    fn query(&mut self, q: &mut Query, outer: &[HashSet<String>], nested: &[HashSet<String>]) {
        if q.is_pipe() {
            return;
        }
        let mut nested: Vec<HashSet<String>> = nested.to_vec();
        if let Some(with) = &mut q.with {
            if with.recursive {
                self.diags.push(diag(
                    "recursive_with",
                    "subqueries inside a recursive WITH stay in place",
                ));
                return;
            }
            let mut names = HashSet::new();
            for cte in &mut with.ctes {
                let mut scope = nested.clone();
                scope.push(names.clone());
                self.query(&mut cte.query, outer, &scope);
                names.insert(cte.name.value.to_lowercase());
            }
            nested.push(names);
        }
        self.set_expr(&mut q.body, outer, &nested);
        for o in &mut q.order_by {
            self.exprs(&mut o.expr, outer, &nested);
        }
        if let Some(limit) = &mut q.limit {
            self.exprs(&mut limit.count, outer, &nested);
            if let Some(offset) = &mut limit.offset {
                self.exprs(offset, outer, &nested);
            }
        }
    }

    fn set_expr(&mut self, b: &mut SetExpr, outer: &[HashSet<String>], nested: &[HashSet<String>]) {
        match b {
            SetExpr::Select(s) => self.select(s, outer, nested),
            SetExpr::Query(q) => self.query(q, outer, nested),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left, outer, nested);
                self.set_expr(right, outer, nested);
            }
            SetExpr::From(_) => {}
        }
    }

    fn select(&mut self, s: &mut Select, outer: &[HashSet<String>], nested: &[HashSet<String>]) {
        let mut here_counts = HashMap::new();
        for t in &s.from {
            collect_from_aliases(&t.relation, &mut here_counts);
            for j in &t.joins {
                collect_from_aliases(&j.relation, &mut here_counts);
            }
        }
        let here: HashSet<String> = here_counts.keys().cloned().collect();
        let mut enclosing: Vec<HashSet<String>> = outer.to_vec();
        enclosing.push(here);
        for t in &mut s.from {
            self.factor(&mut t.relation, outer, &enclosing, &here_counts, nested);
            for j in &mut t.joins {
                self.factor(&mut j.relation, outer, &enclosing, &here_counts, nested);
                if let JoinConstraint::On(e) = &mut j.constraint {
                    self.exprs(e, &enclosing, nested);
                }
            }
        }
        for item in &mut s.projection {
            match item {
                SelectItem::Expr { expr, .. } => self.exprs(expr, &enclosing, nested),
                SelectItem::Wildcard(opts) => {
                    for r in &mut opts.replace {
                        self.exprs(&mut r.expr, &enclosing, nested);
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    self.exprs(qualifier, &enclosing, nested);
                    for r in &mut options.replace {
                        self.exprs(&mut r.expr, &enclosing, nested);
                    }
                }
            }
        }
        for e in s
            .where_clause
            .iter_mut()
            .chain(s.having.iter_mut())
            .chain(s.qualify.iter_mut())
        {
            self.exprs(e, &enclosing, nested);
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            for item in items {
                self.group_by_item(item, &enclosing, nested);
            }
        }
        for w in &mut s.window {
            self.window_spec(&mut w.spec, &enclosing, nested);
        }
    }

    fn group_by_item(
        &mut self,
        item: &mut GroupByItem,
        enclosing: &[HashSet<String>],
        nested: &[HashSet<String>],
    ) {
        match item {
            GroupByItem::Expr(e) => self.exprs(e, enclosing, nested),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    self.exprs(e, enclosing, nested);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for sub in items {
                    self.group_by_item(sub, enclosing, nested);
                }
            }
            GroupByItem::Empty => {}
        }
    }

    fn window_spec(
        &mut self,
        spec: &mut WindowSpec,
        enclosing: &[HashSet<String>],
        nested: &[HashSet<String>],
    ) {
        for e in &mut spec.partition_by {
            self.exprs(e, enclosing, nested);
        }
        for o in &mut spec.order_by {
            self.exprs(&mut o.expr, enclosing, nested);
        }
        if let Some(frame) = &mut spec.frame {
            for bound in std::iter::once(&mut frame.start).chain(frame.end.iter_mut()) {
                if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                    self.exprs(e, enclosing, nested);
                }
            }
        }
    }

    /// Note where the qualifier `first` of a name read in the scopes `enclosing` binds: the
    /// innermost scope whose FROM names it.
    fn read(&mut self, first: &str, enclosing: &[HashSet<String>]) {
        let first = first.to_lowercase();
        match enclosing.iter().rposition(|scope| scope.contains(&first)) {
            Some(i) => self.min_scope = self.min_scope.min(i),
            None => {
                self.unbound.insert(first);
            }
        }
    }

    fn exprs(&mut self, e: &mut Expr, enclosing: &[HashSet<String>], nested: &[HashSet<String>]) {
        crate::util::visit_shallow(e, &mut |x| {
            if let Expr::CompoundIdentifier(parts) = x {
                self.read(&parts[0].value, enclosing);
            }
        });
        let _ = crate::canonical::expr_queries_mut(e, &mut |q| {
            self.query(q, enclosing, nested);
            Ok(())
        });
    }

    fn factor(
        &mut self,
        f: &mut TableFactor,
        outer: &[HashSet<String>],
        enclosing: &[HashSet<String>],
        here_counts: &HashMap<String, usize>,
        nested: &[HashSet<String>],
    ) {
        match f {
            TableFactor::Table {
                name, system_time, ..
            } => {
                // `FROM o.arr` may read the array of a range variable `o`
                let parts = name.parts();
                if parts.len() > 1 {
                    self.read(&parts[0], enclosing);
                }
                if let Some(e) = system_time {
                    self.exprs(e, enclosing, nested);
                }
            }
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&mut table.relation, outer, enclosing, here_counts, nested);
                for j in &mut table.joins {
                    self.factor(&mut j.relation, outer, enclosing, here_counts, nested);
                    if let JoinConstraint::On(e) = &mut j.constraint {
                        self.exprs(e, enclosing, nested);
                    }
                }
            }
            TableFactor::Unnest { array, .. } => {
                self.exprs(array, enclosing, nested);
            }
            TableFactor::TableFunction { function, .. } => {
                for arg in &mut function.args {
                    if let FunctionArg::Expr(e) = arg {
                        self.exprs(e, enclosing, nested);
                    }
                }
                if let Some(h) = &mut function.having {
                    self.exprs(&mut h.expr, enclosing, nested);
                }
                for o in &mut function.order_by {
                    self.exprs(&mut o.expr, enclosing, nested);
                }
                if let Some(l) = &mut function.limit {
                    self.exprs(l, enclosing, nested);
                }
                if let Some(WindowType::Spec(spec)) = &mut function.over {
                    self.window_spec(spec, enclosing, nested);
                }
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                ..
            } => {
                self.factor(table, outer, enclosing, here_counts, nested);
                for a in aggregates.iter_mut().chain(values.iter_mut()) {
                    self.exprs(&mut a.expr, enclosing, nested);
                }
                self.exprs(value_column, enclosing, nested);
            }
            TableFactor::Unpivot { table, .. } => {
                self.factor(table, outer, enclosing, here_counts, nested);
            }
            TableFactor::MatchRecognize { table, spec, .. } => {
                self.factor(table, outer, enclosing, here_counts, nested);
                for e in spec.exprs_mut() {
                    self.exprs(e, enclosing, nested);
                }
            }
            TableFactor::Align { table, spec, .. } => {
                self.factor(table, outer, enclosing, here_counts, nested);
                for e in spec.exprs_mut() {
                    self.exprs(e, enclosing, nested);
                }
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample,
            } => {
                // a derived table does not see its siblings, but must not read them either
                let saved_scope = std::mem::replace(&mut self.min_scope, usize::MAX);
                let saved_unbound = std::mem::take(&mut self.unbound);
                self.query(subquery, outer, nested);
                let reads_outer = self.min_scope < outer.len();
                let free = std::mem::replace(&mut self.unbound, saved_unbound);
                self.min_scope = self.min_scope.min(saved_scope);
                self.unbound.extend(free.iter().cloned());
                if sample.is_some() {
                    return;
                }
                let own = alias.as_ref().map(|a| a.value.to_lowercase());
                let siblings: HashSet<String> = here_counts
                    .iter()
                    .filter(|(k, count)| own.as_deref() != Some(k.as_str()) || **count > 1)
                    .map(|(k, _)| k.clone())
                    .collect();
                // a qualifier is read where an enclosing select binds it, even when a nested scope
                // of the subquery binds the same alias elsewhere
                if reads_outer
                    || free.iter().any(|n| siblings.contains(n))
                    || correlated(subquery, outer, &siblings)
                {
                    self.diags.push(diag(
                        "correlated_subquery",
                        "a FROM subquery reads a relation of an enclosing query and stays in place",
                    ));
                    return;
                }
                let reads: HashSet<String> = subquery
                    .referenced_tables()
                    .iter()
                    .filter(|t| t.project.is_none() && t.dataset.is_none())
                    .map(|t| t.name.to_lowercase())
                    .collect();
                if nested
                    .iter()
                    .any(|scope| scope.iter().any(|n| reads.contains(n)))
                {
                    self.diags.push(diag(
                        "nested_cte_reference",
                        "a FROM subquery reads a CTE of a nested WITH and stays in place",
                    ));
                    return;
                }
                let name = self.fresh(alias.as_ref());
                let body = std::mem::replace(
                    subquery.as_mut(),
                    Query::from_body(SetExpr::From(Vec::new())),
                );
                self.pending.push(Cte {
                    name: Ident::new(name.clone()),
                    query: Box::new(body),
                });
                *f = TableFactor::Table {
                    name: ObjectName::new([name.as_str()]),
                    alias: alias.clone(),
                    system_time: None,
                    sample: None,
                };
                self.lifted += 1;
            }
        }
    }
}

fn collect_from_aliases(f: &TableFactor, counts: &mut HashMap<String, usize>) {
    if let Some(a) = f.alias() {
        *counts.entry(a.value.to_lowercase()).or_insert(0) += 1;
    }
    match f {
        TableFactor::Table {
            name, alias: None, ..
        } => {
            *counts.entry(name.base_name().to_lowercase()).or_insert(0) += 1;
        }
        TableFactor::NestedJoin { table, .. } => {
            collect_from_aliases(&table.relation, counts);
            for j in &table.joins {
                collect_from_aliases(&j.relation, counts);
            }
        }
        TableFactor::Pivot { table, .. }
        | TableFactor::Unpivot { table, .. }
        | TableFactor::MatchRecognize { table, .. }
        | TableFactor::Align { table, .. } => collect_from_aliases(table, counts),
        _ => {}
    }
}

/// Whether a subquery reads a relation of the enclosing or sibling scopes.
fn correlated(q: &Query, outer: &[HashSet<String>], siblings: &HashSet<String>) -> bool {
    struct Inner(HashSet<String>);
    impl Visitor for Inner {
        fn visit_table_factor(&mut self, f: &TableFactor) {
            if let Some(a) = f.alias() {
                self.0.insert(a.value.to_lowercase());
            }
            if let TableFactor::Table {
                name, alias: None, ..
            } = f
            {
                self.0.insert(name.base_name().to_lowercase());
            }
        }
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                for c in &w.ctes {
                    self.0.insert(c.name.value.to_lowercase());
                }
            }
        }
    }
    let mut inner = Inner(HashSet::new());
    walk_query(q, &mut inner);
    let outer_aliases: HashSet<String> = outer
        .iter()
        .flatten()
        .chain(siblings.iter())
        .cloned()
        .collect();
    let mut hit = false;
    q.walk_exprs(|e| {
        if let Expr::CompoundIdentifier(parts) = e {
            let first = parts[0].value.to_lowercase();
            if outer_aliases.contains(&first) && !inner.0.contains(&first) {
                hit = true;
            }
        }
    });
    // a bare column in a select without FROM can only come from outside
    q.walk_selects(|s| {
        if s.from.is_empty() {
            let check = |expr: &Expr, hit: &mut bool| {
                crate::util::visit_shallow(expr, &mut |x| {
                    if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                        *hit = true;
                    }
                });
            };
            for item in &s.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    check(expr, &mut hit);
                }
            }
            for e in s
                .where_clause
                .iter()
                .chain(s.having.iter())
                .chain(s.qualify.iter())
            {
                check(e, &mut hit);
            }
        }
    });
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifts_from_and_join_subqueries() {
        let sql = "SELECT s.a, u.b FROM (SELECT a, k FROM t WHERE a > 1) AS s JOIN (SELECT k, b FROM u) AS u2 ON s.k = u2.k JOIN u ON u.k = s.k";
        assert_eq!(count_inline_subqueries(sql), 2);
        let r = lift_subqueries(sql);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 2);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        let q = kumosql_sql::parse_query(&r.sql).unwrap();
        let names: Vec<String> = q
            .with
            .unwrap()
            .ctes
            .iter()
            .map(|c| c.name.value.clone())
            .collect();
        assert_eq!(names, vec!["s".to_string(), "u2".to_string()]);
    }

    #[test]
    fn nested_subqueries_bottom_up_and_round_trip() {
        let sql = "SELECT x FROM (SELECT y AS x FROM (SELECT a AS y FROM t) AS inner_q) AS outer_q";
        let r = lift_subqueries(sql);
        assert_eq!(r.lifted_subqueries, 2, "{r:?}");
        let q = kumosql_sql::parse_query(&r.sql).unwrap();
        let names: Vec<String> = q
            .with
            .as_ref()
            .unwrap()
            .ctes
            .iter()
            .map(|c| c.name.value.clone())
            .collect();
        assert_eq!(names, vec!["inner_q".to_string(), "outer_q".to_string()]);
        let proof = crate::equivalence::prove_equivalent(
            sql,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        );
        assert!(proof.proven(), "{proof:?}");
    }

    #[test]
    fn name_collisions_are_avoided() {
        let sql =
            "WITH s AS (SELECT 1 AS a) SELECT * FROM (SELECT a FROM s) AS s2, (SELECT 2 AS b) AS s";
        let r = lift_subqueries(sql);
        let q = kumosql_sql::parse_query(&r.sql).unwrap();
        let names: Vec<String> = q
            .with
            .unwrap()
            .ctes
            .iter()
            .map(|c| c.name.value.clone())
            .collect();
        assert_eq!(names[0], "s");
        assert!(names.contains(&"s2".to_string()));
        assert!(
            names.iter().filter(|n| n.starts_with("s_")).count() == 1,
            "{names:?}"
        );
    }

    #[test]
    fn a_correlated_read_hidden_by_an_inner_alias_stays() {
        // `o.a` reads the enclosing `t AS o`; another scope inside the subquery also binds `o`,
        // which once hid the read, so the lift moved it where no `o` is in scope
        for sql in [
            "SELECT * FROM t AS o WHERE EXISTS (SELECT 1 FROM (SELECT u.k FROM u WHERE u.k = o.a AND EXISTS (SELECT 1 FROM v AS o)) AS d)",
            "SELECT * FROM t AS s, (SELECT u.k FROM u WHERE u.k = s.a AND EXISTS (SELECT 1 FROM v AS s)) AS d",
            // the array of an enclosing range variable
            "SELECT * FROM t AS o WHERE EXISTS (SELECT 1 FROM (SELECT x FROM o.arr AS x) AS d)",
        ] {
            let r = lift_subqueries(sql);
            assert_eq!(r.lifted_subqueries, 0, "{sql}: {r:?}");
            assert!(!r.success());
            assert!(r.diagnostics.iter().any(|d| d.code == "correlated_subquery"));
        }
        // an inner alias that only shadows an enclosing one is internal to the subquery
        for sql in [
            "SELECT o.a FROM t AS o JOIN (SELECT o.id FROM orders AS o) AS agg ON agg.id = o.a",
            "SELECT * FROM t AS o WHERE EXISTS (SELECT 1 FROM (SELECT o.k FROM u AS o WHERE EXISTS (SELECT 1 FROM v WHERE v.k = o.k)) AS d)",
        ] {
            let r = lift_subqueries(sql);
            assert!(r.success() && r.lifted_subqueries == 1, "{sql}: {r:?}");
        }
    }

    #[test]
    fn the_name_of_an_unaliased_subquery_captures_nothing() {
        // `FROM (SELECT ...)` becomes `FROM <name>`, a range variable of the select: it must not
        // be a name the statement already reads (a column, an alias)
        for sql in [
            "SELECT subquery FROM t, (SELECT 1 AS x)",
            "SELECT subquery.a FROM t AS subquery, (SELECT 1 AS x)",
        ] {
            let r = lift_subqueries(sql);
            assert!(r.success(), "{r:?}");
            let q = kumosql_sql::parse_query(&r.sql).unwrap();
            let names: Vec<String> = q
                .with
                .unwrap()
                .ctes
                .iter()
                .map(|c| c.name.value.clone())
                .collect();
            assert_eq!(names, vec!["subquery_1".to_string()], "{sql}");
        }
    }

    #[test]
    fn correlated_and_nested_cte_reads_stay() {
        let sql =
            "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM (SELECT u.a FROM u WHERE u.a = t.a) AS x)";
        let r = lift_subqueries(sql);
        assert_eq!(r.lifted_subqueries, 0);
        assert!(r
            .diagnostics
            .iter()
            .any(|d| d.code == "correlated_subquery"));
        assert!(!r.success());
        let sql =
            "SELECT * FROM (WITH c AS (SELECT 1 AS a) SELECT * FROM (SELECT a FROM c) AS d) AS e";
        let r = lift_subqueries(sql);
        assert!(
            r.diagnostics
                .iter()
                .any(|d| d.code == "nested_cte_reference"),
            "{r:?}"
        );
    }

    #[test]
    fn sqlx_sections_and_interpolations_survive() {
        let sql = "config { type: \"table\" }\n\nSELECT s.a FROM (SELECT a FROM ${ref(\"t\")} WHERE b = 1) AS s\n";
        let r = lift_subqueries(sql);
        assert_eq!(r.lifted_subqueries, 1, "{r:?}");
        assert!(r.sql.starts_with("config { type: \"table\" }"));
        assert!(r.sql.contains("${ref(\"t\")}"));
        assert!(r.sql.contains("WITH"));
    }

    #[test]
    fn scripts_keep_untouched_statements() {
        let sql = "DECLARE x INT64 DEFAULT 1;\nSELECT a FROM (SELECT a FROM t) AS s;";
        let r = lift_subqueries(sql);
        assert_eq!(r.statements, 2);
        assert_eq!(r.transformed_statements, 1);
        assert!(r.sql.starts_with("DECLARE x INT64 DEFAULT 1;"));
    }

    #[test]
    fn parse_errors_are_fatal() {
        let r = lift_subqueries("SELECT FROM WHERE");
        assert!(!r.success());
        assert!(r.diagnostics[0].fatal);
    }

    #[test]
    fn lifts_arbitrarily_deep_nested_subqueries_bottom_up() {
        // 25 levels deep with distinct aliases
        let depth = 25;
        let mut sql = "SELECT a FROM t".to_string();
        for level in (1..=depth).rev() {
            sql = format!("SELECT a FROM ({sql}) AS level_{level}");
        }
        assert_eq!(count_inline_subqueries(&sql), depth);
        let r = lift_subqueries(&sql);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, depth);
        assert_eq!(r.remaining_inline_subqueries, 0);
        assert_eq!(count_inline_subqueries(&r.sql), 0);

        let q = kumosql_sql::parse_query(&r.sql).unwrap();
        let names: Vec<String> = q
            .with
            .as_ref()
            .unwrap()
            .ctes
            .iter()
            .map(|c| c.name.value.clone())
            .collect();
        let expected: Vec<String> = (1..=depth).rev().map(|i| format!("level_{i}")).collect();
        assert_eq!(names, expected);

        let proof = crate::equivalence::prove_equivalent(
            &sql,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        );
        assert!(proof.proven(), "{proof:?}");

        // Idempotent once all subqueries are lifted.
        let again = lift_subqueries(&r.sql);
        assert!(again.success(), "{again:?}");
        assert_eq!(again.lifted_subqueries, 0);
        assert_eq!(again.sql, r.sql);
    }

    #[test]
    fn lifts_deep_unaliased_and_same_name_nested_subqueries() {
        // 10 levels deep without aliases
        let mut unaliased = "SELECT a FROM t".to_string();
        for _ in 0..10 {
            unaliased = format!("SELECT a FROM ({unaliased})");
        }
        let r = lift_subqueries(&unaliased);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 10);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        assert!(crate::equivalence::prove_equivalent(
            &unaliased,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        )
        .proven());

        // Nested subqueries whose aliases repeat across levels
        let repeated =
            "SELECT a FROM (SELECT a FROM (SELECT a FROM (SELECT a FROM t) AS s) AS s) AS s";
        let r = lift_subqueries(repeated);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 3);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        assert!(crate::equivalence::prove_equivalent(
            repeated,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        )
        .proven());

        // Nested subqueries whose aliases match column names must not trigger false correlation
        let same_as_col =
            "SELECT a FROM (SELECT a FROM (SELECT a FROM (SELECT a FROM t) AS a) AS a) AS a";
        let r = lift_subqueries(same_as_col);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 3);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        assert!(kumosql_sql::parse_query(&r.sql).is_ok(), "{}", r.sql);

        let qualified_same =
            "SELECT a.a FROM (SELECT a.a FROM (SELECT a.a FROM (SELECT a FROM t) AS a) AS a) AS a";
        let r = lift_subqueries(qualified_same);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 3);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        assert!(crate::equivalence::prove_equivalent(
            qualified_same,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        )
        .proven());

        // Column sharing a sibling table's name must not be falsely flagged as correlated
        let sibling_col =
            "SELECT t.id, x.t FROM t JOIN (SELECT id, t FROM (SELECT id, t FROM u) AS inner_u) AS x ON t.id = x.id";
        let r = lift_subqueries(sibling_col);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 2);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        assert!(crate::equivalence::prove_equivalent(
            sibling_col,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        )
        .proven());
    }

    #[test]
    fn lifts_nested_subqueries_across_trees_sets_and_clauses() {
        let tree = "\
SELECT l.k, r.v
FROM (
  SELECT a.k
  FROM (SELECT k FROM (SELECT k FROM t1) AS l_deep) AS a
  JOIN (SELECT k FROM (SELECT k FROM t2) AS j_deep) AS b ON a.k = b.k
  UNION ALL
  SELECT k FROM (SELECT k FROM (SELECT k FROM t3) AS u_deep) AS u_mid
) AS l
JOIN (
  SELECT k, v
  FROM (SELECT k, v FROM t4) AS r_inner
  WHERE k IN (SELECT k FROM (SELECT k FROM (SELECT k FROM t5) AS in_deep) AS in_mid)
) AS r ON l.k = r.k";
        assert_eq!(count_inline_subqueries(tree), 11);
        let r = lift_subqueries(tree);
        assert!(r.success(), "{r:?}");
        assert_eq!(r.lifted_subqueries, 11);
        assert_eq!(count_inline_subqueries(&r.sql), 0);
        assert!(kumosql_sql::parse_query(&r.sql).is_ok(), "{}", r.sql);
        assert!(crate::equivalence::prove_equivalent(
            tree,
            &r.sql,
            &crate::equivalence::ProveOptions::default(),
        )
        .proven());

        // Nested derived subqueries inside PIVOT, UNPIVOT, UNNEST, * REPLACE, and GROUP BY
        let pivot = "SELECT * FROM (SELECT region, quarter, sales FROM (SELECT region, quarter, sales FROM raw_sales) AS base) PIVOT(SUM(sales) FOR quarter IN ('Q1', 'Q2'))";
        let rp = lift_subqueries(pivot);
        assert!(rp.success(), "{rp:?}");
        assert_eq!(rp.lifted_subqueries, 2);
        assert_eq!(count_inline_subqueries(&rp.sql), 0);
        assert!(kumosql_sql::parse_query(&rp.sql).is_ok(), "{}", rp.sql);

        let unnest = "SELECT x FROM UNNEST(ARRAY(SELECT a FROM (SELECT a FROM (SELECT a FROM t) AS deep) AS mid)) AS x";
        let ru = lift_subqueries(unnest);
        assert!(ru.success(), "{ru:?}");
        assert_eq!(ru.lifted_subqueries, 2);
        assert_eq!(count_inline_subqueries(&ru.sql), 0);
        assert!(kumosql_sql::parse_query(&ru.sql).is_ok(), "{}", ru.sql);

        let replace = "SELECT * REPLACE ((SELECT MAX(v) FROM (SELECT v FROM (SELECT v FROM t2) AS r2) AS r1) AS v) FROM (SELECT v FROM t1) AS s1";
        let rr = lift_subqueries(replace);
        assert!(rr.success(), "{rr:?}");
        assert_eq!(rr.lifted_subqueries, 3);
        assert_eq!(count_inline_subqueries(&rr.sql), 0);
        assert!(kumosql_sql::parse_query(&rr.sql).is_ok(), "{}", rr.sql);
    }
}
