//! Bounded counterexample search: small databases (at most a few rows per table) built from
//! the queries' own literals, NULLs and duplicates, evaluated with [`crate::eval`].
//!
//! A difference is reported only when both queries evaluate without error on the same database,
//! so every counterexample is a checked fact about the evaluator's semantics. Generation is
//! deterministic for a given seed and respects declared NOT NULL columns, unique keys and foreign
//! keys. Without a schema, a table's columns are the ones the queries read, and the result says so.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use kumosql_sql::ast::*;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rust_decimal::Decimal;

use crate::eval::{bag, evaluate_query, row_key, Database, EvalError, Relation, Table};
use crate::fd::{DeterminantMatching, FunctionalDependency};
use crate::schema::{ForeignKey, ProverSchema};
use crate::value::{days_from_civil, parse_date, Value};

#[cfg(test)]
mod lean;

/// A column type the generator can fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColType {
    Int,
    Float,
    Numeric,
    Str,
    Bool,
    Date,
    IntArray,
    FloatArray,
    NumericArray,
    StrArray,
    BoolArray,
    DateArray,
}

impl ColType {
    /// From a BigQuery type name; `None` for types the generator does not fill.
    pub fn from_bigquery(name: &str) -> Option<ColType> {
        Some(match name.trim().to_ascii_uppercase().as_str() {
            "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => {
                ColType::Int
            }
            "FLOAT64" | "FLOAT" | "DOUBLE" => ColType::Float,
            "NUMERIC" | "DECIMAL" | "BIGNUMERIC" | "BIGDECIMAL" => ColType::Numeric,
            "STRING" => ColType::Str,
            "BOOL" | "BOOLEAN" => ColType::Bool,
            "DATE" => ColType::Date,
            "ARRAY<INT64>" => ColType::IntArray,
            "ARRAY<FLOAT64>" => ColType::FloatArray,
            "ARRAY<NUMERIC>" => ColType::NumericArray,
            "ARRAY<STRING>" => ColType::StrArray,
            "ARRAY<BOOL>" => ColType::BoolArray,
            "ARRAY<DATE>" => ColType::DateArray,
            _ => return None,
        })
    }

    pub fn bigquery_name(self) -> &'static str {
        match self {
            ColType::Int => "INT64",
            ColType::Float => "FLOAT64",
            ColType::Numeric => "NUMERIC",
            ColType::Str => "STRING",
            ColType::Bool => "BOOL",
            ColType::Date => "DATE",
            ColType::IntArray => "ARRAY<INT64>",
            ColType::FloatArray => "ARRAY<FLOAT64>",
            ColType::NumericArray => "ARRAY<NUMERIC>",
            ColType::StrArray => "ARRAY<STRING>",
            ColType::BoolArray => "ARRAY<BOOL>",
            ColType::DateArray => "ARRAY<DATE>",
        }
    }

    pub fn element(self) -> Option<Self> {
        match self {
            Self::IntArray => Some(Self::Int),
            Self::FloatArray => Some(Self::Float),
            Self::NumericArray => Some(Self::Numeric),
            Self::StrArray => Some(Self::Str),
            Self::BoolArray => Some(Self::Bool),
            Self::DateArray => Some(Self::Date),
            _ => None,
        }
    }
}

/// The shape and constraints of one generated table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableSpec {
    pub name: String,
    pub columns: Vec<(String, ColType)>,
    pub not_null: Vec<String>,
    pub unique_keys: Vec<Vec<String>>,
    /// Keys unique within a scope: a generated database that breaks one is not a counterexample.
    pub scoped_unique_keys: Vec<crate::schema::ScopedUniqueKey>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Declared functional dependencies: a generated database never violates one.
    pub functional_dependencies: Vec<FunctionalDependency>,
    /// Scoped row conditions: a generated database that breaks one is not a counterexample.
    pub row_conditions: Vec<crate::row_conditions::RowCondition>,
}

/// How hard to search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchConfig {
    pub trials: usize,
    pub max_rows: usize,
    pub seed: u64,
    pub null_rate: f64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        SearchConfig {
            trials: 300,
            max_rows: 3,
            seed: 0x6b75_6d6f,
            null_rate: 0.25,
        }
    }
}

/// What counts as a difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// The bags differ.
    Equal,
    /// Some row of the left is returned more often than by the right.
    SubBag,
    /// Some row of the left is not returned by the right.
    SubSet,
}

/// A database on which the queries differ, with both results.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub database: Database,
    pub left: Relation,
    pub right: Relation,
    /// Table columns were inferred from the queries (no schema listed them).
    pub inferred: bool,
}

/// Literals of the queries, by kind: the values the generator prefers.
#[derive(Debug, Clone, Default)]
pub struct Literals {
    pub ints: Vec<i64>,
    pub floats: Vec<f64>,
    pub strings: Vec<String>,
    pub dates: Vec<i32>,
}

impl Literals {
    pub fn of(queries: &[&Query]) -> Literals {
        let mut lits = Literals::default();
        for q in queries {
            q.walk_exprs(|e| match e {
                Expr::Literal(Literal::Int(t)) => {
                    if let Ok(v) = t.parse::<i64>() {
                        lits.ints.push(v);
                    }
                }
                Expr::Literal(Literal::Float(t)) => {
                    if let Ok(v) = t.parse::<f64>() {
                        if v.is_finite() {
                            lits.floats.push(v);
                        }
                    }
                }
                Expr::Literal(Literal::String(s)) => {
                    lits.strings.push(s.value.clone());
                    if s.value.contains('%') || s.value.contains('_') {
                        let plain: String =
                            s.value.chars().filter(|c| *c != '%' && *c != '_').collect();
                        lits.strings.push(plain.clone());
                        lits.strings.push(format!("{plain}z"));
                    }
                }
                Expr::Literal(Literal::Date(t)) => {
                    if let Some(d) = parse_date(t) {
                        lits.dates.push(d);
                    }
                }
                _ => {}
            });
        }
        lits
    }

    fn int_domain(&self) -> Vec<i64> {
        let mut out = vec![0, 1, 2, -1];
        for v in &self.ints {
            for x in [v.checked_sub(1), Some(*v), v.checked_add(1)]
                .into_iter()
                .flatten()
            {
                out.push(x);
            }
        }
        crate::util::dedup(out).into_iter().take(14).collect()
    }

    fn float_domain(&self) -> Vec<f64> {
        let mut out = vec![0.0, 0.5, 1.0, -1.5, 2.5];
        out.extend(self.floats.iter().copied());
        out.extend(self.ints.iter().map(|i| *i as f64));
        let mut seen = HashSet::new();
        out.into_iter()
            .filter(|f| seen.insert(f.to_bits()))
            .take(14)
            .collect()
    }

    fn string_domain(&self) -> Vec<String> {
        let mut out = vec!["a".to_string(), "b".to_string(), String::new()];
        out.extend(self.strings.iter().cloned());
        crate::util::dedup(out).into_iter().take(14).collect()
    }

    fn date_domain(&self) -> Vec<i32> {
        let base = days_from_civil(2024, 1, 1) as i32;
        let mut out = vec![base, base + 1];
        for d in &self.dates {
            out.extend([*d - 1, *d, *d + 1]);
        }
        crate::util::dedup(out).into_iter().take(12).collect()
    }
}

// ------------------------------------------------------------------ inference

#[derive(Default)]
struct Infer<'a> {
    schema: Option<&'a ProverSchema>,
    scopes: Vec<Vec<(String, Option<String>)>>,
    ctes: Vec<Vec<String>>,
    columns: IndexMap<String, Vec<String>>,
    votes: HashMap<(String, String), ColType>,
    pairs: Vec<((String, String), (String, String))>,
    star: bool,
}

impl Infer<'_> {
    fn table_key(&self, name: &ObjectName) -> Option<String> {
        let parts = name.parts();
        if parts.len() == 1 {
            let n = parts[0].to_lowercase();
            if self.ctes.iter().any(|s| s.contains(&n)) {
                return None;
            }
        }
        let path = name.table_name().dotted();
        Some(
            self.schema
                .and_then(|schema| schema.resolve_key(&path))
                .unwrap_or(path),
        )
    }

    fn add_column(&mut self, table: &str, col: &str) {
        let cols = self.columns.entry(table.to_string()).or_default();
        let col = col.to_lowercase();
        if !cols.contains(&col) {
            cols.push(col);
        }
    }

    fn resolve(&self, e: &Expr) -> Option<(String, String)> {
        let parts = crate::util::column_parts(e.unnested())?;
        let parts: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        if parts.len() == 2 {
            for scope in self.scopes.iter().rev() {
                if let Some((_, t)) = scope.iter().find(|(a, _)| *a == parts[0]) {
                    return t.clone().map(|t| (t, parts[1].clone()));
                }
            }
            return None;
        }
        if parts.len() == 1 {
            let scope = self.scopes.iter().rev().find(|s| !s.is_empty())?;
            if scope.iter().any(|(a, _)| *a == parts[0]) {
                return None;
            }
            if scope.iter().all(|(_, t)| t.is_none()) {
                return None;
            }
            let first = scope.iter().find_map(|(_, t)| t.clone())?;
            if scope.iter().any(|(_, t)| t.is_none()) {
                return None;
            }
            return Some((first, parts[0].clone()));
        }
        None
    }

    fn vote(&mut self, col: &(String, String), t: ColType) {
        self.votes.entry(col.clone()).or_insert(t);
    }

    fn query(&mut self, q: &Query) {
        let mut names = Vec::new();
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                if with.recursive {
                    names.push(cte.name.value.to_lowercase());
                }
            }
            self.ctes.push(names.clone());
            for cte in &with.ctes {
                self.query(&cte.query);
                if let Some(last) = self.ctes.last_mut() {
                    if !last.contains(&cte.name.value.to_lowercase()) {
                        last.push(cte.name.value.to_lowercase());
                    }
                }
            }
        }
        self.set_expr(&q.body);
        for o in &q.order_by {
            self.expr(&o.expr, false);
        }
        if q.with.is_some() {
            self.ctes.pop();
        }
    }

    fn set_expr(&mut self, b: &SetExpr) {
        match b {
            SetExpr::Select(s) => self.select(s),
            SetExpr::Query(q) => self.query(q),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left);
                self.set_expr(right);
            }
            SetExpr::From(_) => {}
        }
    }

    fn factor(&mut self, f: &TableFactor, scope: &mut Vec<(String, Option<String>)>) {
        match f {
            TableFactor::Table { name, alias, .. } => {
                let key = self.table_key(name);
                if let Some(k) = &key {
                    self.columns.entry(k.clone()).or_default();
                }
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| name.base_name().to_lowercase());
                scope.push((alias, key));
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let saved = std::mem::take(&mut self.scopes);
                self.scopes = saved.clone();
                self.query(subquery);
                self.scopes = saved;
                scope.push((
                    alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    None,
                ));
            }
            TableFactor::NestedJoin { table, .. } => self.twj(table, scope),
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                self.scopes.push(scope.clone());
                self.array(array, None);
                self.scopes.pop();
                scope.push((
                    alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    None,
                ));
                if let Some(name) = with_offset {
                    scope.push((
                        name.as_ref()
                            .map(|a| a.value.to_lowercase())
                            .unwrap_or_else(|| "offset".into()),
                        None,
                    ));
                }
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let mut input = Vec::new();
                self.factor(table, &mut input);
                self.scopes.push(input);
                for item in aggregates {
                    self.expr(&item.expr, false);
                }
                self.expr(value_column, false);
                for item in values {
                    self.pairwise(value_column, &item.expr);
                }
                self.scopes.pop();
                scope.push((
                    alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    None,
                ));
            }
            TableFactor::Unpivot {
                table,
                columns,
                alias,
                ..
            } => {
                let mut input = Vec::new();
                self.factor(table, &mut input);
                self.scopes.push(input);
                for item in columns {
                    for c in &item.columns {
                        self.expr(&Expr::Identifier(c.clone()), false);
                    }
                }
                self.scopes.pop();
                scope.push((
                    alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    None,
                ));
            }
            _ => scope.push((String::new(), None)),
        }
    }

    fn twj(&mut self, t: &TableWithJoins, scope: &mut Vec<(String, Option<String>)>) {
        self.factor(&t.relation, scope);
        for j in &t.joins {
            let before = scope.len();
            self.factor(&j.relation, scope);
            match &j.constraint {
                JoinConstraint::Using(cols) => {
                    let left = scope[..before].iter().find_map(|(_, t)| t.clone());
                    let right = scope[before..].iter().find_map(|(_, t)| t.clone());
                    for c in cols {
                        for t in left.iter().chain(right.iter()) {
                            self.add_column(t, &c.value);
                        }
                    }
                }
                JoinConstraint::On(e) => {
                    self.scopes.push(scope.clone());
                    self.expr(e, true);
                    self.scopes.pop();
                }
                JoinConstraint::None => {}
            }
        }
    }

    fn select(&mut self, s: &Select) {
        let mut scope = Vec::new();
        for t in &s.from {
            self.twj(t, &mut scope);
        }
        self.scopes.push(scope.clone());
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. } => self.expr(expr, false),
                SelectItem::Wildcard(_) => {
                    if scope.iter().any(|(_, t)| t.is_some()) {
                        self.star = true;
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, .. } => {
                    if let Some(p) = crate::util::column_parts(qualifier) {
                        let a = p[0].to_lowercase();
                        if scope.iter().any(|(x, t)| *x == a && t.is_some()) {
                            self.star = true;
                        }
                    }
                }
            }
        }
        if let Some(w) = &s.where_clause {
            self.expr(w, true);
        }
        if let Some(GroupBy::Items(items)) = &s.group_by {
            for i in items {
                if let GroupByItem::Expr(e) = i {
                    self.expr(e, false);
                }
            }
        }
        if let Some(h) = &s.having {
            self.expr(h, true);
        }
        if let Some(q) = &s.qualify {
            self.expr(q, true);
        }
        self.scopes.pop();
    }

    fn literal_type(e: &Expr) -> Option<ColType> {
        match e.unnested() {
            Expr::Literal(Literal::Int(_)) => Some(ColType::Int),
            Expr::Literal(Literal::Float(_)) => Some(ColType::Float),
            Expr::Literal(Literal::Numeric(_)) => Some(ColType::Numeric),
            Expr::Literal(Literal::String(_)) => Some(ColType::Str),
            Expr::Literal(Literal::Bool(_)) => Some(ColType::Bool),
            Expr::Literal(Literal::Date(_)) => Some(ColType::Date),
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => Self::literal_type(expr),
            _ => None,
        }
    }

    fn pairwise(&mut self, a: &Expr, b: &Expr) {
        let (ra, rb) = (self.resolve(a), self.resolve(b));
        match (&ra, &rb) {
            (Some(c), None) => {
                if let Some(t) = Self::literal_type(b) {
                    self.vote(c, t);
                }
            }
            (None, Some(c)) => {
                if let Some(t) = Self::literal_type(a) {
                    self.vote(c, t);
                }
            }
            (Some(x), Some(y)) => self.pairs.push((x.clone(), y.clone())),
            _ => {}
        }
    }

    fn array(&mut self, array: &Expr, needle: Option<&Expr>) {
        self.expr(array, false);
        if let Some(c) = self.resolve(array) {
            let element = needle.and_then(Self::literal_type).unwrap_or(ColType::Int);
            if let Some(ty) = ColType::from_bigquery(&format!("ARRAY<{}>", element.bigquery_name()))
            {
                self.vote(&c, ty);
            }
        }
        if let (Some(x), Expr::Array { elements, .. }) = (needle, array.unnested()) {
            for v in elements {
                self.pairwise(x, v);
            }
        }
    }

    fn expr(&mut self, e: &Expr, boolean: bool) {
        match e {
            Expr::Nested(x) => self.expr(x, boolean),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                if let Some(c) = self.resolve(e) {
                    self.add_column(&c.0, &c.1);
                    if boolean {
                        self.vote(&c, ColType::Bool);
                    }
                }
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And | BinaryOperator::Or,
                right,
            } => {
                self.expr(left, true);
                self.expr(right, true);
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => self.expr(expr, true),
            Expr::IsBool { expr, .. } => self.expr(expr, true),
            Expr::BinaryOp { left, op, right } => {
                if *op != BinaryOperator::Concat {
                    self.pairwise(left, right);
                } else {
                    for side in [left, right] {
                        if let Some(c) = self.resolve(side) {
                            self.vote(&c, ColType::Str);
                        }
                    }
                }
                self.expr(left, false);
                self.expr(right, false);
            }
            Expr::Like { expr, pattern, .. } => {
                if let Some(c) = self.resolve(expr) {
                    self.vote(&c, ColType::Str);
                }
                self.expr(expr, false);
                self.expr(pattern, false);
            }
            Expr::InUnnest { expr, array, .. } => {
                self.expr(expr, false);
                self.array(array, Some(expr));
            }
            Expr::InList { expr, list, .. } => {
                for item in list {
                    self.pairwise(expr, item);
                }
                self.expr(expr, false);
                for item in list {
                    self.expr(item, false);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.pairwise(expr, low);
                self.pairwise(expr, high);
                self.expr(expr, false);
                self.expr(low, false);
                self.expr(high, false);
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                if let Some(o) = operand {
                    self.expr(o, false);
                }
                for b in branches {
                    self.expr(&b.condition, operand.is_none());
                    self.expr(&b.result, boolean);
                }
                if let Some(x) = else_result {
                    self.expr(x, boolean);
                }
            }
            Expr::Function(f) => {
                let name = f.upper_name();
                for (i, a) in f.args.iter().enumerate() {
                    if let FunctionArg::Expr(x) = a {
                        let b = matches!(name.as_str(), "COUNTIF" | "LOGICAL_AND" | "LOGICAL_OR")
                            || (name == "IF" && i == 0);
                        if matches!(name.as_str(), "SUM" | "AVG") {
                            if let Some(c) = self.resolve(x) {
                                self.vote(&c, ColType::Int);
                            }
                        }
                        if matches!(
                            name.as_str(),
                            "UPPER" | "LOWER" | "LENGTH" | "CONCAT" | "TRIM"
                        ) {
                            if let Some(c) = self.resolve(x) {
                                self.vote(&c, ColType::Str);
                            }
                        }
                        self.expr(x, b);
                    }
                }
                if let Some(WindowType::Spec(spec)) = &f.over {
                    for p in &spec.partition_by {
                        self.expr(p, false);
                    }
                    for o in &spec.order_by {
                        self.expr(&o.expr, false);
                    }
                }
            }
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => self.query(q),
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr, false);
                self.query(subquery);
            }
            other => {
                for c in crate::util::children(other) {
                    self.expr(c, false);
                }
            }
        }
    }
}

/// The tables two (or more) queries read, with their columns and constraints.
pub fn infer_specs(
    queries: &[&Query],
    schema: Option<&ProverSchema>,
) -> Result<(Vec<TableSpec>, bool), String> {
    let mut infer = Infer {
        schema,
        ..Infer::default()
    };
    for q in queries {
        infer.query(q);
    }
    let mut votes = infer.votes;
    for _ in 0..4 {
        for (x, y) in &infer.pairs {
            match (votes.get(x).copied(), votes.get(y).copied()) {
                (Some(t), None) => {
                    votes.insert(y.clone(), t);
                }
                (None, Some(t)) => {
                    votes.insert(x.clone(), t);
                }
                _ => {}
            }
        }
    }
    let mut inferred = false;
    let mut specs = Vec::new();
    for (name, cols) in infer.columns {
        let declared = schema.and_then(|s| s.table(&name));
        let mut spec = match declared {
            Some(t) if !t.columns.is_empty() => {
                let mut columns = Vec::new();
                for c in &t.columns {
                    let ty = t
                        .type_of(c)
                        .map(|ty| ColType::from_bigquery(ty).ok_or_else(|| format!("the column {name}.{c} has a type the generator does not fill ({ty})")))
                        .transpose()?
                        .or_else(|| votes.get(&(name.clone(), c.clone())).copied())
                        .unwrap_or(ColType::Int);
                    columns.push((c.clone(), ty));
                }
                TableSpec {
                    name: name.clone(),
                    columns,
                    not_null: t.not_null.clone(),
                    unique_keys: t.unique_keys.clone(),
                    scoped_unique_keys: t.scoped_unique_keys.clone(),
                    foreign_keys: t.foreign_keys.clone(),
                    functional_dependencies: t.functional_dependencies.clone(),
                    row_conditions: t.row_conditions.clone(),
                }
            }
            other => {
                if infer.star {
                    return Err("a query reads * from a table whose columns are not known".into());
                }
                inferred = true;
                let columns = cols
                    .iter()
                    .map(|c| {
                        let ty = other
                            .and_then(|t| t.type_of(c))
                            .and_then(ColType::from_bigquery)
                            .or_else(|| votes.get(&(name.clone(), c.clone())).copied())
                            .unwrap_or(ColType::Int);
                        (c.clone(), ty)
                    })
                    .collect();
                TableSpec {
                    name: name.clone(),
                    columns,
                    not_null: other.map(|t| t.not_null.clone()).unwrap_or_default(),
                    unique_keys: other.map(|t| t.unique_keys.clone()).unwrap_or_default(),
                    scoped_unique_keys: other
                        .map(|t| t.scoped_unique_keys.clone())
                        .unwrap_or_default(),
                    foreign_keys: other.map(|t| t.foreign_keys.clone()).unwrap_or_default(),
                    functional_dependencies: other
                        .map(|t| t.functional_dependencies.clone())
                        .unwrap_or_default(),
                    row_conditions: other.map(|t| t.row_conditions.clone()).unwrap_or_default(),
                }
            }
        };
        for fk in &mut spec.foreign_keys {
            if let Some(parent) = schema.and_then(|schema| schema.resolve_key(&fk.parent)) {
                fk.parent = parent;
            }
        }
        specs.push(spec);
    }
    Ok((specs, inferred))
}

// ------------------------------------------------------------------ generation

pub(crate) struct Domains {
    ints: Vec<i64>,
    floats: Vec<f64>,
    strings: Vec<String>,
    dates: Vec<i32>,
}

impl Domains {
    pub(crate) fn new(lits: &Literals) -> Self {
        Domains {
            ints: lits.int_domain(),
            floats: lits.float_domain(),
            strings: lits.string_domain(),
            dates: lits.date_domain(),
        }
    }

    pub(crate) fn pick(&self, t: ColType, rng: &mut StdRng) -> Value {
        match t {
            ColType::Int => Value::Int(self.ints[rng.gen_range(0..self.ints.len())]),
            ColType::Float => Value::Float(self.floats[rng.gen_range(0..self.floats.len())]),
            ColType::Numeric => {
                Value::Numeric(Decimal::from(self.ints[rng.gen_range(0..self.ints.len())]))
            }
            ColType::Str => Value::Str(self.strings[rng.gen_range(0..self.strings.len())].clone()),
            ColType::Bool => Value::Bool(rng.gen_bool(0.5)),
            ColType::Date => Value::Date(self.dates[rng.gen_range(0..self.dates.len())]),
            array => {
                let element = array.element().expect("array type");
                Value::Array(
                    (0..rng.gen_range(0..=3))
                        .map(|_| self.pick(element, rng))
                        .collect(),
                )
            }
        }
    }
}

fn key_of(row: &[Value], idx: &[usize]) -> String {
    idx.iter()
        .map(|i| row[*i].group_key())
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

/// One database for `specs`, respecting their constraints.
pub(crate) fn generate(
    specs: &[TableSpec],
    domains: &Domains,
    rng: &mut StdRng,
    rows_for: &dyn Fn(&TableSpec, &mut StdRng) -> usize,
    null_rate: f64,
    all_null_first: bool,
) -> Database {
    // parents first
    let mut order: Vec<&TableSpec> = Vec::new();
    let mut pending: Vec<&TableSpec> = specs.iter().collect();
    for _ in 0..=specs.len() {
        let mut next = Vec::new();
        for s in pending {
            let ready = s.foreign_keys.iter().all(|fk| {
                let parent = resolve_spec(specs, &fk.parent);
                parent.is_none_or(|p| p.name == s.name || order.iter().any(|o| o.name == p.name))
            });
            if ready {
                order.push(s);
            } else {
                next.push(s);
            }
        }
        pending = next;
        if pending.is_empty() {
            break;
        }
    }
    order.extend(pending);
    let mut db = Database::new();
    for spec in order {
        let n = rows_for(spec, rng);
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let key_idx: Vec<Vec<usize>> = spec
            .unique_keys
            .iter()
            .filter_map(|k| {
                k.iter()
                    .map(|c| spec.columns.iter().position(|(n, _)| n == c))
                    .collect()
            })
            .collect();
        let mut attempts = 0;
        while rows.len() < n && attempts < n * 8 + 8 {
            attempts += 1;
            let row: Vec<Value> = if !rows.is_empty() && key_idx.is_empty() && rng.gen_bool(0.3) {
                rows[rng.gen_range(0..rows.len())].clone()
            } else {
                let mut row = Vec::new();
                for (c, t) in &spec.columns {
                    let nullable = !spec.not_null.contains(c);
                    let v = if nullable
                        && ((all_null_first && rows.is_empty()) || rng.gen_bool(null_rate))
                    {
                        // BigQuery stores a missing repeated field as an empty array.
                        if t.element().is_some() {
                            Value::Array(Vec::new())
                        } else {
                            Value::Null
                        }
                    } else {
                        domains.pick(*t, rng)
                    };
                    row.push(v);
                }
                // foreign keys: copy a parent row's key
                for fk in &spec.foreign_keys {
                    let Some(parent) = resolve_spec(specs, &fk.parent) else {
                        continue;
                    };
                    let Some(ptable) = db.tables.get(&parent.name) else {
                        continue;
                    };
                    let child_idx: Option<Vec<usize>> = fk
                        .columns
                        .iter()
                        .map(|c| spec.columns.iter().position(|(n, _)| n == c))
                        .collect();
                    let parent_idx: Option<Vec<usize>> = fk
                        .parent_columns
                        .iter()
                        .map(|c| parent.columns.iter().position(|(n, _)| n == c))
                        .collect();
                    let (Some(ci), Some(pi)) = (child_idx, parent_idx) else {
                        continue;
                    };
                    if ci.iter().any(|i| row[*i].is_null()) {
                        continue;
                    }
                    if ptable.rows.is_empty() {
                        for i in &ci {
                            row[*i] = Value::Null;
                        }
                        continue;
                    }
                    let prow = &ptable.rows[rng.gen_range(0..ptable.rows.len())];
                    for (c, p) in ci.iter().zip(&pi) {
                        row[*c] = prow[*p].clone();
                    }
                }
                row
            };
            // unscoped functional dependencies: copy the dependents of an earlier row that agrees
            // on the determinant (scoped ones are enforced by `satisfies` on the whole database)
            let mut row = row;
            for fd in spec
                .functional_dependencies
                .iter()
                .filter(|f| f.scope.is_empty())
            {
                let det: Option<Vec<usize>> = fd
                    .determinant
                    .iter()
                    .map(|c| spec.columns.iter().position(|(n, _)| n == c))
                    .collect();
                let dep: Option<Vec<usize>> = fd
                    .dependent
                    .iter()
                    .map(|c| spec.columns.iter().position(|(n, _)| n == c))
                    .collect();
                let (Some(det), Some(dep)) = (det, dep) else {
                    continue;
                };
                if fd.determinant_matching == DeterminantMatching::Sql
                    && det.iter().any(|i| row[*i].is_null())
                {
                    continue;
                }
                if let Some(earlier) = rows.iter().find(|r| key_of(r, &det) == key_of(&row, &det)) {
                    for i in &dep {
                        row[*i] = earlier[*i].clone();
                    }
                }
            }
            // NOT NULL and foreign keys again (a copied row or an empty parent)
            let not_null_ok = spec
                .columns
                .iter()
                .zip(&row)
                .all(|((c, _), v)| !(v.is_null() && spec.not_null.contains(c)));
            let unique_ok = key_idx
                .iter()
                .all(|idx| !rows.iter().any(|r| key_of(r, idx) == key_of(&row, idx)));
            if not_null_ok && unique_ok {
                rows.push(row);
            }
        }
        db.tables.insert(
            spec.name.clone(),
            Table {
                columns: spec.columns.iter().map(|(c, _)| c.clone()).collect(),
                rows,
            },
        );
    }
    db
}

fn resolve_spec<'s>(specs: &'s [TableSpec], name: &str) -> Option<&'s TableSpec> {
    specs.iter().find(|spec| spec.name == name)
}

fn differs(l: &Relation, r: &Relation, cmp: Comparison) -> bool {
    if l.columns.len() != r.columns.len() {
        return true;
    }
    match cmp {
        Comparison::Equal => bag(&l.rows) != bag(&r.rows),
        Comparison::SubBag => {
            let rb = bag(&r.rows);
            bag(&l.rows)
                .iter()
                .any(|(k, n)| rb.get(k).copied().unwrap_or(0) < *n)
        }
        Comparison::SubSet => {
            let rb = bag(&r.rows);
            l.rows.iter().any(|row| !rb.contains_key(&row_key(row)))
        }
    }
}

enum Outcome {
    Differ(Relation, Relation),
    Same,
    Skip,
    Stop,
}

fn compare_on(left: &Query, right: &Query, db: &Database, cmp: Comparison) -> Outcome {
    let l = match evaluate_query(left, db) {
        Ok(r) => r,
        Err(EvalError::Runtime(_)) => return Outcome::Skip,
        Err(EvalError::Unsupported(_)) => return Outcome::Stop,
    };
    let r = match evaluate_query(right, db) {
        Ok(r) => r,
        Err(EvalError::Runtime(_)) => return Outcome::Skip,
        Err(EvalError::Unsupported(_)) => return Outcome::Stop,
    };
    if differs(&l, &r, cmp) {
        Outcome::Differ(l, r)
    } else {
        Outcome::Same
    }
}

/// Search for a database on which `left` and `right` differ under `cmp`.
pub fn search(
    left: &Query,
    right: &Query,
    specs: &[TableSpec],
    inferred: bool,
    cfg: &SearchConfig,
    cmp: Comparison,
) -> Option<Found> {
    let mut lits = Literals::of(&[left, right]);
    // A declared row condition (`status IN ('paid', 'refunded')`) names the values the data may
    // hold; without them a search could never draw a value only the condition mentions. This
    // widens what is tried; every database found is still checked against the conditions.
    for spec in specs {
        for condition in &spec.row_conditions {
            let scope = condition.scope.as_deref().unwrap_or_default();
            for text in [scope, condition.predicate.as_str()] {
                lits.strings.extend(quoted_strings(text));
            }
        }
    }
    let domains = Domains::new(&lits);
    let mut rng = StdRng::seed_from_u64(cfg.seed);
    // The generator enforces NOT NULL, unique keys and foreign keys by construction; every
    // other declared fact is checked on each trial.
    let has_dependencies = specs.iter().any(|s| {
        !s.functional_dependencies.is_empty()
            || !s.scoped_unique_keys.is_empty()
            || !s.row_conditions.is_empty()
    });
    for trial in 0..cfg.trials.max(1) {
        // each trial is a unit of work, so a work budget bounds the search the same way every
        // run; a search the budget cut short found nothing, which is never read as a proof
        if crate::deadline::expired() || crate::work::tick() {
            return None;
        }
        let max_rows = cfg.max_rows.max(1);
        let rows_for = move |_: &TableSpec, rng: &mut StdRng| -> usize {
            match trial {
                0 => 0,
                1 | 2 => 1,
                3 => 2,
                _ => rng.gen_range(0..=max_rows),
            }
        };
        let db = generate(
            specs,
            &domains,
            &mut rng,
            &rows_for,
            cfg.null_rate,
            trial == 1,
        );
        // a refutation must satisfy every declared premise, functional dependencies included
        if has_dependencies && !satisfies(&db, specs) {
            continue;
        }
        match compare_on(left, right, &db, cmp) {
            Outcome::Differ(l, r) => {
                let (database, l, r) = shrink(left, right, db, l, r, cmp, specs);
                return Some(Found {
                    database,
                    left: l,
                    right: r,
                    inferred,
                });
            }
            Outcome::Stop => return None,
            Outcome::Same | Outcome::Skip => {}
        }
    }
    None
}

/// Remove rows while the difference stays (and the database stays valid for `specs`).
fn shrink(
    left: &Query,
    right: &Query,
    mut db: Database,
    mut l: Relation,
    mut r: Relation,
    cmp: Comparison,
    specs: &[TableSpec],
) -> (Database, Relation, Relation) {
    loop {
        let mut changed = false;
        let names: Vec<String> = db.tables.keys().cloned().collect();
        'tables: for name in names {
            let count = db.tables[&name].rows.len();
            for i in (0..count).rev() {
                let mut candidate = db.clone();
                candidate
                    .tables
                    .get_mut(&name)
                    .expect("table")
                    .rows
                    .remove(i);
                if !satisfies(&candidate, specs) {
                    continue;
                }
                if let Outcome::Differ(nl, nr) = compare_on(left, right, &candidate, cmp) {
                    db = candidate;
                    l = nl;
                    r = nr;
                    changed = true;
                    break 'tables;
                }
            }
        }
        if !changed {
            return (db, l, r);
        }
    }
}

/// [`search`] with specs inferred from the queries and the schema.
pub fn find_counterexample(
    left: &Query,
    right: &Query,
    schema: Option<&ProverSchema>,
    cfg: &SearchConfig,
    cmp: Comparison,
) -> Option<Found> {
    let (specs, inferred) = infer_specs(&[left, right], schema).ok()?;
    search(left, right, &specs, inferred, cfg, cmp)
}

/// Whether a database meets the declared constraints of `specs` (NOT NULL, keys, scoped keys,
/// foreign keys, functional dependencies).
pub fn satisfies(db: &Database, specs: &[TableSpec]) -> bool {
    for spec in specs {
        let Some(t) = db.tables.get(&spec.name) else {
            continue;
        };
        for c in &spec.not_null {
            if let Some(i) = t.columns.iter().position(|x| x == c) {
                if t.rows.iter().any(|r| r[i].is_null()) {
                    return false;
                }
            }
        }
        for key in &spec.unique_keys {
            let idx: Option<Vec<usize>> = key
                .iter()
                .map(|c| t.columns.iter().position(|x| x == c))
                .collect();
            let Some(idx) = idx else { continue };
            let mut seen = HashSet::new();
            if !t.rows.iter().all(|r| seen.insert(key_of(r, &idx))) {
                return false;
            }
        }
        for key in &spec.scoped_unique_keys {
            // as for dependencies: a key that cannot be checked here counts as broken
            match crate::eval::evaluate_sql(&key.violation_sql(&spec.name), db) {
                Ok(violations) if violations.rows.is_empty() => {}
                _ => return false,
            }
        }
        for fd in &spec.functional_dependencies {
            // the dependency's own violation query is its executable meaning; a query the
            // evaluator cannot run is treated as a violation (never as satisfied)
            match crate::eval::evaluate_sql(&fd.violation_sql(&spec.name), db) {
                Ok(violations) if violations.rows.is_empty() => {}
                _ => return false,
            }
        }
        for condition in &spec.row_conditions {
            // a condition that cannot be replayed on this database counts as broken: a candidate
            // is only a counterexample when every declared fact is known to hold
            match crate::eval::evaluate_sql(&condition.check_sql(&spec.name), db) {
                Ok(violations) if violations.rows.is_empty() => {}
                _ => return false,
            }
        }
        for fk in &spec.foreign_keys {
            let Some(parent) = resolve_spec(specs, &fk.parent) else {
                continue;
            };
            let Some(pt) = db.tables.get(&parent.name) else {
                continue;
            };
            let ci: Option<Vec<usize>> = fk
                .columns
                .iter()
                .map(|c| t.columns.iter().position(|x| x == c))
                .collect();
            let pi: Option<Vec<usize>> = fk
                .parent_columns
                .iter()
                .map(|c| pt.columns.iter().position(|x| x == c))
                .collect();
            let (Some(ci), Some(pi)) = (ci, pi) else {
                continue;
            };
            let parents: HashSet<String> = pt.rows.iter().map(|r| key_of(r, &pi)).collect();
            for r in &t.rows {
                if ci.iter().any(|i| r[*i].is_null()) {
                    continue;
                }
                if !parents.contains(&key_of(r, &ci)) {
                    return false;
                }
            }
        }
    }
    true
}

/// The single-quoted string literals of a SQL text (`''` is a quote inside one).
fn quoted_strings(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    value.push('\'');
                    continue;
                }
                break;
            }
            value.push(c);
        }
        out.push(value);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn quoted_strings_reads_sql_literals() {
        assert_eq!(
            super::quoted_strings("status IN ('paid', 'it''s') AND x = 1"),
            vec!["paid".to_string(), "it's".to_string()]
        );
        assert!(super::quoted_strings("x > 1").is_empty());
    }

    use super::*;
    use kumosql_sql::parse_query;

    fn find(a: &str, b: &str) -> Option<Found> {
        find_counterexample(
            &parse_query(a).unwrap(),
            &parse_query(b).unwrap(),
            None,
            &SearchConfig::default(),
            Comparison::Equal,
        )
    }

    #[test]
    fn finds_classic_differences() {
        assert!(find(
            "SELECT a FROM t UNION ALL SELECT a FROM u",
            "SELECT a FROM t UNION DISTINCT SELECT a FROM u"
        )
        .is_some());
        assert!(find("SELECT COUNT(*) AS n FROM t", "SELECT COUNT(a) AS n FROM t").is_some());
        assert!(find(
            "SELECT t.a FROM t LEFT JOIN u ON t.k = u.k",
            "SELECT t.a FROM t JOIN u ON t.k = u.k"
        )
        .is_some());
        assert!(find(
            "SELECT a FROM t WHERE a NOT IN (SELECT b FROM u)",
            "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.b = t.a)"
        )
        .is_some());
        assert!(find(
            "SELECT SUM(a + b) AS s FROM t",
            "SELECT SUM(a) + SUM(b) AS s FROM t"
        )
        .is_some());
        assert!(find(
            "SELECT a, SUM(b) AS s FROM t GROUP BY a HAVING SUM(b) > 1",
            "SELECT a, SUM(b) AS s FROM t WHERE b > 1 GROUP BY a"
        )
        .is_some());
    }

    #[test]
    fn equal_queries_have_no_counterexample() {
        assert!(find(
            "SELECT a FROM t WHERE a = 1 AND b = 2",
            "SELECT a FROM t WHERE b = 2 AND a = 1"
        )
        .is_none());
        assert!(find("SELECT DISTINCT a FROM t", "SELECT a FROM t GROUP BY a").is_none());
    }

    #[test]
    fn counterexamples_are_shrunk_and_typed() {
        let f = find(
            "SELECT name FROM t WHERE name LIKE 'a%'",
            "SELECT name FROM t",
        )
        .unwrap();
        let t = f.database.tables.values().next().unwrap();
        assert_eq!(t.rows.len(), 1, "{t:?}");
        assert!(matches!(t.rows[0][0], Value::Str(_) | Value::Null));
        assert!(f.inferred);
    }

    #[test]
    fn generation_respects_constraints() {
        use crate::schema::TableSchema;
        let schema = ProverSchema::new()
            .with_table(
                "c",
                TableSchema::new(["id"])
                    .with_not_null(["id"])
                    .with_unique_key(["id"]),
            )
            .with_table(
                "o",
                TableSchema::new(["id", "cid"])
                    .with_not_null(["cid"])
                    .with_foreign_key(["cid"], "c", ["id"]),
            );
        let q = parse_query("SELECT o.id FROM o JOIN c ON o.cid = c.id").unwrap();
        let (specs, inferred) = infer_specs(&[&q], Some(&schema)).unwrap();
        assert!(!inferred);
        let domains = Domains::new(&Literals::default());
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..50 {
            let db = generate(
                &specs,
                &domains,
                &mut rng,
                &|_, r: &mut StdRng| r.gen_range(0..=3),
                0.3,
                false,
            );
            assert!(satisfies(&db, &specs), "{db:?}");
        }
    }
}
