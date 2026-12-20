//! Join keys whose two sides have different types.
//!
//! A location number stored as `STRING` in one table and `INT64` in another either fails when the
//! query runs or leans on a cast that drops matches with leading zeros or padding. This check
//! reads every comparison that links two relations of a model and resolves both sides to a
//! column and a type:
//!
//! * `JOIN ... ON a = b` (each equality of an `AND` chain, also `IS NOT DISTINCT FROM`),
//! * `JOIN ... USING (c)`,
//! * `x IN (SELECT y ...)` and `x NOT IN (SELECT y ...)`, and
//! * the equalities in the `WHERE` of an `EXISTS (SELECT ...)`, where a correlated subquery
//!   ties the inner table to the outer one.
//!
//! # Where a type comes from
//!
//! Each side reports a `type_source`:
//!
//! * `declared`: a column list with types the project or the caller declares (`--schema` table
//!   objects, `CREATE TABLE` in the project);
//! * `schema_snapshot`: an `INFORMATION_SCHEMA.COLUMNS` export or a snapshot-labeled schema file;
//!   for a table the project also builds, the snapshot is the deployed table and wins;
//! * `inferred`: derived by following the query: a model's column through the types of the
//!   tables above it, a CTE column, an expression.
//!
//! A column whose type none of these fixes is **unknown**, and so is a column of a table whose
//! columns were only `inferred_from_usage` (such a list has no types). A comparison with an
//! unknown side is **skipped**, not reported: nothing is guessed.
//!
//! # What is reported
//!
//! * `type_mismatch` (error): the two types differ and neither coerces to the other implicitly
//!   (`STRING` and `INT64`, `DATE` and `TIMESTAMP`). BigQuery rejects the comparison.
//! * `implicit_coercion` (warning): the two types differ but one coerces to the other
//!   (`INT64` and `FLOAT64`, `INT64` and `NUMERIC`, `DATE` and `DATETIME`), or one side is a string
//!   literal compared with a date or time column.
//! * `one_sided_cast` (warning): exactly one side is wrapped in `CAST` or `SAFE_CAST`, and that
//!   hides a difference between the column's own type and the other side's.
//!
//! Not reported: equal types, a cast on both sides to the same type (whatever the inner types),
//! a cast that changes nothing, a comparison with a literal other than a string against a date
//! or time column, a side of unknown or non-scalar type.
//!
//! # File and line
//!
//! Each finding carries the model's project-relative file and the 1-based line of the
//! condition. The parser keeps no spans on the resolved query, so the line is found by looking
//! for the printed condition in the file text with spelling, spacing, quoting and comments
//! ignored; the n-th identical condition of the query is matched to the n-th occurrence in the
//! file. When the file is not known (a compiled graph without file names) or the condition
//! cannot be found (it contains a `${...}` interpolation), `line` is `null`.

use std::collections::{BTreeSet, HashMap};

use kumosql_sql::ast::{
    BinaryOperator, Expr, Join, JoinConstraint, Literal, Query, Select, SelectItem, SetExpr,
    TableFactor, TableWithJoins, Visitor,
};
use kumosql_sql::printer::expr_to_sql;
use kumosql_types::gtype::{can_coerce, equivalent};
use kumosql_types::{infer_ast, GType, TypeCatalog, TypeInferenceResult};
use serde::{Deserialize, Serialize};

use crate::analysis::{known_schema, SchemaCatalog};
use crate::lineage::{expr_address, trace_query_with_probes, LineageLimits, Probe};
use crate::pipeline::Pipeline;
use crate::project_checks::Finding;
use crate::schema_file::{ColumnSource, SchemaFile};
use crate::types::Transform;

/// The check's code in [`crate::project_checks::CHECKS`].
pub const CHECK: &str = "join_key_type_mismatch";

/// Where the type of one side was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeSource {
    /// A typed column list the project or the caller declares.
    Declared,
    /// A schema snapshot (an `INFORMATION_SCHEMA.COLUMNS` export or a snapshot-labeled schema).
    SchemaSnapshot,
    /// Derived from the query and the types of what it reads.
    Inferred,
}

impl TypeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TypeSource::Declared => "declared",
            TypeSource::SchemaSnapshot => "schema_snapshot",
            TypeSource::Inferred => "inferred",
        }
    }
}

/// What is wrong with the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MismatchKind {
    /// Different types with no implicit coercion between them.
    TypeMismatch,
    /// Different types the engine coerces implicitly.
    ImplicitCoercion,
    /// A cast on one side only.
    OneSidedCast,
}

impl MismatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MismatchKind::TypeMismatch => "type_mismatch",
            MismatchKind::ImplicitCoercion => "implicit_coercion",
            MismatchKind::OneSidedCast => "one_sided_cast",
        }
    }

    pub fn severity(self) -> &'static str {
        match self {
            MismatchKind::TypeMismatch => "error",
            _ => "warning",
        }
    }
}

/// The construct that links the two sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Linkage {
    JoinOn,
    JoinUsing,
    InSubquery,
    Exists,
}

impl Linkage {
    pub fn as_str(self) -> &'static str {
        match self {
            Linkage::JoinOn => "join_on",
            Linkage::JoinUsing => "join_using",
            Linkage::InSubquery => "in_subquery",
            Linkage::Exists => "exists",
        }
    }
}

/// One side of a comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinKeySide {
    /// The table key the column comes from, `""` when the side is not a plain column.
    pub table: String,
    /// The column (dotted for a struct field), or a description of the expression.
    pub column: String,
    /// The type of the column itself, before any cast.
    #[serde(rename = "type")]
    pub ty: String,
    pub type_source: TypeSource,
    /// The type the side is cast to, when it is wrapped in `CAST` or `SAFE_CAST`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cast_to: Option<String>,
}

/// The detail of a [`CHECK`] finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinKeyDetail {
    pub kind: MismatchKind,
    pub severity: String,
    pub linkage: Linkage,
    /// The project-relative file of the model, forward slashes.
    pub file: Option<String>,
    /// The 1-based line of the condition in `file`.
    pub line: Option<u32>,
    pub left: JoinKeySide,
    pub right: JoinKeySide,
}

// ----------------------------------------------------------------------------- types

type Columns = HashMap<String, (GType, TypeSource)>;
/// A column list in order, with the types that are known.
type TypedList = Vec<(String, Option<GType>)>;

/// The typed columns of every table the project reads, and the catalog inference reads.
struct Types {
    catalog: TypeCatalog,
    /// Lower-case table key -> lower-case column -> type and where it came from.
    tables: HashMap<String, Columns>,
}

impl Types {
    fn insert(&mut self, key: &str, columns: Vec<(String, Option<GType>)>, source: TypeSource) {
        let mut typed = Columns::new();
        for (name, ty) in &columns {
            if let Some(ty) = ty.as_ref().filter(|t| t.is_complete()) {
                typed.insert(name.to_lowercase(), (ty.clone(), source));
            }
        }
        self.catalog.add_table(key, columns);
        self.tables.insert(key.to_lowercase(), typed);
    }

    /// The columns of a table spelled `name`: the exact key, else the one key one spelling ends
    /// with.
    fn columns(&self, name: &str) -> Option<&Columns> {
        let name = name.replace('`', "").to_lowercase();
        if let Some(columns) = self.tables.get(&name) {
            return Some(columns);
        }
        let mut found = self
            .tables
            .iter()
            .filter(|(k, _)| k.ends_with(&format!(".{name}")) || name.ends_with(&format!(".{k}")));
        match (found.next(), found.next()) {
            (Some((_, columns)), None) => Some(columns),
            _ => None,
        }
    }

    fn column(&self, table: &str, column: &str) -> Option<&(GType, TypeSource)> {
        self.columns(table)?.get(&column.to_lowercase())
    }
}

/// The columns a schema file, a warehouse snapshot or a declaration gives the table `key`, and
/// where they came from.
fn explicit_columns(
    pipeline: &Pipeline,
    schema: Option<&SchemaFile>,
    key: &str,
) -> Option<(TypedList, TypeSource)> {
    let lower = key.to_lowercase();
    if let Some(schema) = schema {
        let owner = file_table(schema, &lower);
        if let Some(owner) = owner {
            let source = match schema
                .column_sources
                .get(owner)
                .copied()
                .unwrap_or(ColumnSource::Declared)
            {
                ColumnSource::Declared => TypeSource::Declared,
                ColumnSource::Snapshot => TypeSource::SchemaSnapshot,
                // a usage-inferred list has no types
                ColumnSource::InferredFromUsage => return None,
            };
            let columns = schema.tables.get(owner)?;
            return Some((
                columns
                    .iter()
                    .map(|f| {
                        let ty = if f.is_record() || f.is_repeated() {
                            None
                        } else {
                            f.field_type.as_deref().and_then(GType::parse)
                        };
                        (f.name.clone(), ty)
                    })
                    .collect(),
                source,
            ));
        }
    }
    if let Some(columns) = pipeline
        .warehouse_schema
        .as_ref()
        .and_then(|w| w.columns(key, &pipeline.default_project, &pipeline.default_dataset))
    {
        return Some((as_typed(columns), TypeSource::SchemaSnapshot));
    }
    for (name, columns) in &pipeline.source_schema {
        let same = name.eq_ignore_ascii_case(key)
            || pipeline
                .resolve(name)
                .is_some_and(|k| k.eq_ignore_ascii_case(key));
        if same && columns.values().any(|t| !t.trim().is_empty()) {
            return Some((as_typed(columns), TypeSource::Declared));
        }
    }
    None
}

fn as_typed(columns: &indexmap::IndexMap<String, String>) -> Vec<(String, Option<GType>)> {
    columns
        .iter()
        .map(|(name, ty)| (name.clone(), GType::parse(ty)))
        .collect()
}

/// The key of the schema-file table that is the table `key` (lower case): the same name, or the
/// file's shorter spelling (`dataset.table`) of it.
fn file_table<'s>(schema: &'s SchemaFile, key: &str) -> Option<&'s str> {
    if let Some((k, _)) = schema.tables.get_key_value(key) {
        return Some(k);
    }
    let mut owners = schema
        .tables
        .keys()
        .filter(|k| key.ends_with(&format!(".{k}")));
    match (owners.next(), owners.next()) {
        (Some(k), None) => Some(k),
        _ => None,
    }
}

fn build_types(pipeline: &Pipeline, schema: Option<&SchemaFile>) -> Types {
    let mut types = Types {
        catalog: TypeCatalog::new(),
        tables: HashMap::new(),
    };
    let mut keys: BTreeSet<String> = pipeline.models.keys().cloned().collect();
    keys.extend(pipeline.sources.keys().cloned());
    for parents in pipeline.upstream().values() {
        keys.extend(parents.iter().cloned());
    }
    for name in pipeline.source_schema.keys() {
        keys.insert(pipeline.resolve(name).unwrap_or_else(|| name.clone()));
    }
    if let Some(snapshot) = &pipeline.warehouse_schema {
        keys.extend(snapshot.tables().keys().cloned());
    }
    if let Some(schema) = schema {
        for key in schema.tables.keys() {
            keys.insert(pipeline.resolve(key).unwrap_or_else(|| key.clone()));
        }
    }
    let mut pending = Vec::new();
    for key in &keys {
        match explicit_columns(pipeline, schema, key) {
            Some((columns, source)) => types.insert(key, columns, source),
            None => pending.push(key.clone()),
        }
    }
    // models without a snapshot or declaration: what their own query gives, in dependency order
    let mut order: Vec<String> = pipeline
        .topological_order()
        .iter()
        .filter(|k| pending.contains(k))
        .cloned()
        .collect();
    for key in &pending {
        if !order.contains(key) {
            order.push(key.clone());
        }
    }
    for key in order {
        let Some(query) = pipeline.model_query(&key) else {
            continue;
        };
        let typed = infer_ast(query, &types.catalog);
        let Some(columns) = typed.columns else {
            continue;
        };
        let outputs = pipeline.output_columns(&key);
        let columns: Vec<(String, Option<GType>)> = columns
            .into_iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let name = c.name.or_else(|| outputs.get(i).cloned())?;
                (!name.is_empty()).then_some((name, c.ty))
            })
            .collect();
        types.insert(&key, columns, TypeSource::Inferred);
    }
    types
}

// ----------------------------------------------------------------------------- locating

/// The text of a file reduced to letters, digits, `_` and `=`, comments dropped, with the line
/// of every byte.
struct Haystack {
    text: String,
    lines: Vec<u32>,
}

fn keep(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '='
}

/// A condition in the same reduced spelling.
fn reduce(text: &str) -> String {
    text.chars()
        .filter(|c| keep(*c))
        .flat_map(char::to_lowercase)
        .collect()
}

impl Haystack {
    fn new(raw: &str) -> Haystack {
        let mut text = String::new();
        let mut lines = Vec::new();
        let mut line = 1u32;
        let chars: Vec<char> = raw.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '-' && chars.get(i + 1) == Some(&'-') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if c == '/' && chars.get(i + 1) == Some(&'*') {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    if chars[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
                i += 2;
                continue;
            }
            if c == '\n' {
                line += 1;
            }
            if c == '`' {
                i += 1;
                continue;
            }
            if keep(c) {
                for lower in c.to_lowercase() {
                    let before = text.len();
                    text.push(lower);
                    lines.extend(std::iter::repeat_n(line, text.len() - before));
                }
            }
            i += 1;
        }
        Haystack { text, lines }
    }

    /// The line of the `nth` (from 0) occurrence of the reduced `pattern`.
    fn line_of(&self, pattern: &str, nth: usize) -> Option<u32> {
        if pattern.is_empty() {
            return None;
        }
        let mut found = 0;
        let mut from = 0;
        while let Some(at) = self.text[from..].find(pattern) {
            let start = from + at;
            if found == nth {
                return self.lines.get(start).copied();
            }
            found += 1;
            from = start + pattern.len();
        }
        None
    }
}

// ----------------------------------------------------------------------------- the walk

/// One side of a comparison, resolved.
struct Side {
    table: String,
    column: String,
    /// The type of the column or expression itself.
    ty: GType,
    source: TypeSource,
    cast: Option<GType>,
    /// A literal, not a column: only a string literal against a date or time column is judged.
    literal: Option<bool>,
}

impl Side {
    fn detail(&self) -> JoinKeySide {
        JoinKeySide {
            table: self.table.clone(),
            column: self.column.clone(),
            ty: self.ty.to_sql_string(),
            type_source: self.source,
            cast_to: self.cast.as_ref().map(GType::to_sql_string),
        }
    }
}

struct Raw {
    kind: MismatchKind,
    linkage: Linkage,
    left: Side,
    right: Side,
    pattern: String,
    nth: usize,
}

struct Walker<'a> {
    pipeline: &'a Pipeline,
    types: &'a Types,
    typed: &'a TypeInferenceResult,
    probes: &'a HashMap<usize, Probe>,
    seen: HashMap<String, usize>,
    found: Vec<Raw>,
}

fn strip(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

fn conjuncts<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
    match strip(expr) {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        other => out.push(other),
    }
}

fn is_temporal(ty: &GType) -> bool {
    matches!(
        ty,
        GType::Date | GType::Datetime | GType::Time | GType::Timestamp
    )
}

impl<'a> Walker<'a> {
    fn occurrence(&mut self, pattern: &str) -> usize {
        let n = self.seen.entry(pattern.to_string()).or_insert(0);
        let nth = *n;
        *n += 1;
        nth
    }

    /// The side an expression stands for, `None` when its type is not a known scalar.
    fn side(&self, expr: &Expr) -> Option<Side> {
        let expr = strip(expr);
        if let Expr::Cast {
            expr: inner,
            data_type,
            ..
        } = expr
        {
            let target = GType::from_data_type(data_type).filter(|t| t.is_scalar())?;
            let mut side = self.base(strip(inner))?;
            side.cast = Some(target);
            return Some(side);
        }
        self.base(expr)
    }

    fn base(&self, expr: &Expr) -> Option<Side> {
        let ty = self
            .typed
            .type_of(expr)
            .filter(|t| t.is_scalar() && t.is_complete())?
            .clone();
        let blank = |literal: Option<bool>, text: String| Side {
            table: String::new(),
            column: text,
            ty: ty.clone(),
            source: TypeSource::Inferred,
            cast: None,
            literal,
        };
        match expr {
            Expr::Literal(Literal::String(_)) => {
                return Some(blank(Some(true), "a string literal".into()))
            }
            Expr::Literal(_) | Expr::Parameter(_) => {
                return Some(blank(Some(false), "a literal".into()))
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::FieldAccess { .. } => {}
            other => return Some(blank(None, clip(&expr_to_sql(other), 80))),
        }
        let text = expr_to_sql(expr);
        let probe = self.probes.get(&expr_address(expr));
        let single = probe.filter(|p| p.sources.len() == 1);
        let Some(probe) = single else {
            return Some(blank(None, clip(&text, 80)));
        };
        let origin = probe.sources.iter().next()?;
        let column = origin.dotted();
        // the declared or snapshot type applies only when the value is the stored column itself
        let source = (origin.path.is_empty()
            && matches!(probe.transform, Transform::Passthrough | Transform::Rename))
        .then(|| self.types.column(&origin.table, &origin.column))
        .flatten()
        .filter(|(t, _)| equivalent(t, &ty))
        .map(|(_, s)| *s)
        .unwrap_or(TypeSource::Inferred);
        Some(Side {
            table: origin.table.clone(),
            column,
            ty,
            source,
            cast: None,
            literal: None,
        })
    }

    fn compare(&mut self, linkage: Linkage, left: &Expr, right: &Expr, pattern: String) {
        let nth = self.occurrence(&pattern);
        let (Some(l), Some(r)) = (self.side(left), self.side(right)) else {
            return;
        };
        if let Some(kind) = judge(&l, &r) {
            self.found.push(Raw {
                kind,
                linkage,
                left: l,
                right: r,
                pattern,
                nth,
            });
        }
    }

    fn on(&mut self, condition: &Expr, linkage: Linkage) {
        let mut parts = Vec::new();
        conjuncts(condition, &mut parts);
        for part in parts {
            match part {
                Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } => {
                    let pattern = format!(
                        "{}={}",
                        reduce(&expr_to_sql(left)),
                        reduce(&expr_to_sql(right))
                    );
                    self.compare(linkage, left, right, pattern);
                }
                Expr::IsDistinctFrom {
                    left,
                    right,
                    negated: true,
                } => {
                    let pattern = format!(
                        "{}isnotdistinctfrom{}",
                        reduce(&expr_to_sql(left)),
                        reduce(&expr_to_sql(right))
                    );
                    self.compare(linkage, left, right, pattern);
                }
                _ => {}
            }
        }
    }

    fn chain(&mut self, chain: &TableWithJoins, earlier: &[&TableFactor]) {
        let mut left: Vec<&TableFactor> = earlier.to_vec();
        left.push(&chain.relation);
        for join in &chain.joins {
            self.join(join, &left);
            left.push(&join.relation);
        }
    }

    fn join(&mut self, join: &Join, left: &[&TableFactor]) {
        match &join.constraint {
            JoinConstraint::On(condition) => self.on(condition, Linkage::JoinOn),
            JoinConstraint::Using(columns) => {
                for column in columns {
                    self.using(&column.value, left, &join.relation);
                }
            }
            JoinConstraint::None => {}
        }
    }

    /// A relation's name for display and its typed column `column`, when it has one.
    fn relation_column(&self, factor: &TableFactor, column: &str) -> Option<Side> {
        let columns = self.typed.relation_of(factor)?;
        let found = columns.iter().find(|c| {
            c.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(column))
        })?;
        let ty = found
            .ty
            .clone()
            .filter(|t| t.is_scalar() && t.is_complete())?;
        let (name, alias) = match factor {
            TableFactor::Table { name, alias, .. } => (
                Some(
                    name.0
                        .iter()
                        .map(|p| p.value.as_str())
                        .collect::<Vec<_>>()
                        .join("."),
                ),
                alias.as_ref().map(|a| a.value.clone()),
            ),
            TableFactor::Derived { alias, .. } => (None, alias.as_ref().map(|a| a.value.clone())),
            _ => return None,
        };
        let key = name
            .as_ref()
            .map(|n| self.pipeline.resolve(n).unwrap_or_else(|| n.clone()));
        let source = key
            .as_ref()
            .and_then(|k| self.types.column(k, column))
            .filter(|(t, _)| equivalent(t, &ty))
            .map(|(_, s)| *s)
            .unwrap_or(TypeSource::Inferred);
        let table = key.or(alias).unwrap_or_default();
        Some(Side {
            table,
            column: column.to_string(),
            ty,
            source,
            cast: None,
            literal: None,
        })
    }

    fn using(&mut self, column: &str, left: &[&TableFactor], right: &TableFactor) {
        let pattern = format!("using{}", reduce(column));
        let nth = self.occurrence(&pattern);
        let owners: Vec<&TableFactor> = left
            .iter()
            .copied()
            .filter(|f| {
                self.typed.relation_of(f).is_some_and(|cols| {
                    cols.iter().any(|c| {
                        c.name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(column))
                    })
                })
            })
            .collect();
        let [owner] = owners.as_slice() else {
            return;
        };
        let (Some(l), Some(r)) = (
            self.relation_column(owner, column),
            self.relation_column(right, column),
        ) else {
            return;
        };
        if let Some(kind) = judge(&l, &r) {
            self.found.push(Raw {
                kind,
                linkage: Linkage::JoinUsing,
                left: l,
                right: r,
                pattern,
                nth,
            });
        }
    }

    fn in_subquery(&mut self, left: &Expr, subquery: &Query, negated: bool) {
        let pattern = format!(
            "{}{}in",
            reduce(&expr_to_sql(left)),
            if negated { "not" } else { "" }
        );
        let nth = self.occurrence(&pattern);
        let SetExpr::Select(select) = &subquery.body else {
            return;
        };
        let [SelectItem::Expr { expr: output, .. }] = select.projection.as_slice() else {
            return;
        };
        let (Some(l), Some(r)) = (self.side(left), self.side(output)) else {
            return;
        };
        if let Some(kind) = judge(&l, &r) {
            self.found.push(Raw {
                kind,
                linkage: Linkage::InSubquery,
                left: l,
                right: r,
                pattern,
                nth,
            });
        }
    }
}

impl Visitor for Walker<'_> {
    fn visit_select(&mut self, select: &Select) {
        for item in &select.from {
            self.chain(item, &[]);
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        if let TableFactor::NestedJoin { table, .. } = factor {
            self.chain(table, &[]);
        }
    }

    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => self.in_subquery(expr, subquery, *negated),
            Expr::Exists(subquery) => {
                if let SetExpr::Select(select) = &subquery.body {
                    if let Some(condition) = &select.where_clause {
                        self.on(condition, Linkage::Exists);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The verdict on two resolved sides.
fn judge(l: &Side, r: &Side) -> Option<MismatchKind> {
    if l.literal.is_some() || r.literal.is_some() {
        let (lit, other) = if l.literal.is_some() { (l, r) } else { (r, l) };
        let string_literal = lit.literal == Some(true);
        return (string_literal
            && other.literal.is_none()
            && other.cast.is_none()
            && is_temporal(&other.ty))
        .then_some(MismatchKind::ImplicitCoercion);
    }
    let differ = |a: &GType, b: &GType| -> Option<MismatchKind> {
        if equivalent(a, b) {
            None
        } else if can_coerce(a, b) || can_coerce(b, a) {
            Some(MismatchKind::ImplicitCoercion)
        } else {
            Some(MismatchKind::TypeMismatch)
        }
    };
    match (&l.cast, &r.cast) {
        (Some(a), Some(b)) => differ(a, b),
        (Some(target), None) => one_sided(l, target, &r.ty),
        (None, Some(target)) => one_sided(r, target, &l.ty),
        (None, None) => differ(&l.ty, &r.ty),
    }
}

/// A cast on one side hides a difference unless it changes nothing.
fn one_sided(casted: &Side, target: &GType, other: &GType) -> Option<MismatchKind> {
    (!(equivalent(&casted.ty, other) && equivalent(target, other)))
        .then_some(MismatchKind::OneSidedCast)
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        format!(
            "{}...",
            text.chars()
                .take(limit.saturating_sub(3))
                .collect::<String>()
        )
    }
}

// ----------------------------------------------------------------------------- the check

fn label(side: &JoinKeySide) -> String {
    let name = if side.table.is_empty() {
        side.column.clone()
    } else {
        let parts: Vec<&str> = side.table.split('.').collect();
        let tail = parts[parts.len().saturating_sub(2)..].join(".");
        format!("{tail}.{}", side.column)
    };
    match &side.cast_to {
        Some(cast) => format!("CAST({name} AS {cast})"),
        None => name,
    }
}

fn message(detail: &JoinKeyDetail) -> String {
    let place = match (&detail.file, detail.line) {
        (Some(file), Some(line)) => format!("{file}:{line}: "),
        (Some(file), None) => format!("{file}: "),
        _ => String::new(),
    };
    let what = match detail.kind {
        MismatchKind::TypeMismatch => "have types that do not coerce",
        MismatchKind::ImplicitCoercion => "differ and rely on implicit coercion",
        MismatchKind::OneSidedCast => "are compared through a cast on one side only",
    };
    let side = |s: &JoinKeySide| match &s.cast_to {
        Some(_) => format!(
            "{} (inner type {}, {})",
            label(s),
            s.ty,
            s.type_source.as_str()
        ),
        None => format!("{} {} ({})", label(s), s.ty, s.type_source.as_str()),
    };
    format!(
        "{place}{} and {} {what} ({})",
        side(&detail.left),
        side(&detail.right),
        detail.linkage.as_str()
    )
}

/// The [`CHECK`] findings of every enabled model, in model order and then the order of the
/// conditions in its query. `schema` is the schema file (`--schema`), whose column labels
/// (`declared`, `snapshot`, `inferred_from_usage`) decide where a type is said to come from; the
/// pipeline's own declarations and its warehouse snapshot are read too.
pub fn join_key_findings(pipeline: &Pipeline, schema: Option<&SchemaFile>) -> Vec<Finding> {
    let types = build_types(pipeline, schema);
    let known = known_schema(pipeline);
    let catalog = SchemaCatalog {
        pipeline,
        schema: &known,
    };
    let mut findings = Vec::new();
    for (key, query) in pipeline.parsed_queries() {
        let Some(model) = pipeline.models.get(key) else {
            continue;
        };
        if model.disabled {
            continue;
        }
        let typed = infer_ast(query, &types.catalog);
        let deadline = LineageLimits::duration(pipeline.limits.per_model_secs)
            .map(|d| std::time::Instant::now() + d);
        let Ok((_, probes)) = trace_query_with_probes(query, &catalog, deadline) else {
            continue;
        };
        let mut walker = Walker {
            pipeline,
            types: &types,
            typed: &typed,
            probes: &probes,
            seen: HashMap::new(),
            found: Vec::new(),
        };
        kumosql_sql::ast::walk_query(query, &mut walker);
        if walker.found.is_empty() {
            continue;
        }
        let haystack = model.path.as_ref().map(|_| Haystack::new(&model.raw_text));
        for raw in walker.found {
            let line = haystack
                .as_ref()
                .and_then(|h| h.line_of(&raw.pattern, raw.nth));
            let detail = JoinKeyDetail {
                kind: raw.kind,
                severity: raw.kind.severity().to_string(),
                linkage: raw.linkage,
                file: model.path.clone(),
                line,
                left: raw.left.detail(),
                right: raw.right.detail(),
            };
            let related: BTreeSet<String> = [&detail.left, &detail.right]
                .iter()
                .filter(|s| !s.table.is_empty())
                .map(|s| s.table.clone())
                .collect();
            findings.push(Finding {
                check: CHECK.into(),
                table: key.clone(),
                line: clip(&message(&detail), 300),
                related: related.into_iter().collect(),
                file: detail.file.clone(),
                join_key: Some(detail),
            });
        }
    }
    findings
}
