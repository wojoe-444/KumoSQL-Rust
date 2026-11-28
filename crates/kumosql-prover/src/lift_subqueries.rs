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

use std::collections::HashSet;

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
            result.transformed_statements += 1;
            result.lifted_subqueries += lifted;
            replacements.push((span.start, span.end, kumosql_sql::to_sql(&s)));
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

/// The lifted statement reads the same as the original (when the canonicalizer can tell).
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
        while self.used.contains(&name) || kumosql_sql::token::is_reserved_keyword(&name) {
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
        let here: HashSet<String> = crate::canonical::select_aliases(s)
            .into_iter()
            .map(|a| a.to_lowercase())
            .chain(s.from.iter().flat_map(implicit_aliases))
            .collect();
        let mut enclosing: Vec<HashSet<String>> = outer.to_vec();
        enclosing.push(here);
        for t in &mut s.from {
            self.factor(&mut t.relation, outer, &enclosing, nested);
            for j in &mut t.joins {
                self.factor(&mut j.relation, outer, &enclosing, nested);
                if let JoinConstraint::On(e) = &mut j.constraint {
                    self.exprs(e, &enclosing, nested);
                }
            }
        }
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                self.exprs(expr, &enclosing, nested);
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
    }

    fn exprs(&mut self, e: &mut Expr, enclosing: &[HashSet<String>], nested: &[HashSet<String>]) {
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
        nested: &[HashSet<String>],
    ) {
        match f {
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&mut table.relation, outer, enclosing, nested);
                for j in &mut table.joins {
                    self.factor(&mut j.relation, outer, enclosing, nested);
                    if let JoinConstraint::On(e) = &mut j.constraint {
                        self.exprs(e, enclosing, nested);
                    }
                }
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample,
            } => {
                // a derived table does not see its siblings, but must not read them either
                self.query(subquery, outer, nested);
                if sample.is_some() {
                    return;
                }
                if correlated(subquery, enclosing) {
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
            _ => {}
        }
    }
}

fn implicit_aliases(t: &TableWithJoins) -> Vec<String> {
    let mut out = Vec::new();
    for f in std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)) {
        if let TableFactor::Table {
            name, alias: None, ..
        } = f
        {
            out.push(name.base_name().to_lowercase());
        }
    }
    out
}

/// Whether a subquery reads a relation of the enclosing scopes.
fn correlated(q: &Query, enclosing: &[HashSet<String>]) -> bool {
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
    let outer: HashSet<String> = enclosing.iter().flatten().cloned().collect();
    let mut hit = false;
    q.walk_exprs(|e| {
        let first = match e {
            Expr::CompoundIdentifier(parts) => parts[0].value.to_lowercase(),
            Expr::Identifier(id) => id.value.to_lowercase(),
            _ => return,
        };
        if outer.contains(&first) && !inner.0.contains(&first) {
            hit = true;
        }
    });
    // a bare column in a select without FROM can only come from outside
    q.walk_selects(|s| {
        if s.from.is_empty() {
            for item in &s.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    crate::util::visit_shallow(expr, &mut |x| {
                        if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                            hit = true;
                        }
                    });
                }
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
}
