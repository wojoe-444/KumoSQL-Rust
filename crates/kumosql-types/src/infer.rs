//! A conservative GoogleSQL type checker: the output schema of a BigQuery query, STRUCT and ARRAY
//! included, and the type of every expression in it.
//!
//! [`infer_query`] (SQL text) and [`infer_ast`] (a parsed [`Query`]) resolve every name against a
//! [`TypeCatalog`] of table schemas and give:
//!
//! * `columns`: the output columns, each a name (`None` when anonymous) and a type (`None` when not
//!   known); `columns` is `None` when even the width is unknown (`SELECT *` over a table with no schema);
//! * `findings`: errors the query certainly has (an unknown or ambiguous column, a set operation whose
//!   branches differ in width or have no common type, a field access on a value with no such field, a
//!   `SELECT * EXCEPT` of a column the star does not have);
//! * `unknowns`: `(what, reason)` for what could not be typed (a table missing from the catalog, ...);
//! * [`TypeInferenceResult::type_of`] and [`TypeInferenceResult::relation_of`]: the type of any
//!   expression node and the columns of any `FROM` item of the tree passed to [`infer_ast`].
//!
//! The rule is that anything uncertain is unknown: a type is given only when GoogleSQL's rules fix it
//! (the supertype and literal-coercion rules of [`crate::gtype`] and the function signatures of
//! [`crate::signatures`]). A column of a table the catalog does not know is never guessed, and a
//! missing column is a finding only when the table's full schema is known.
//!
//! Names follow GoogleSQL: a column path takes its last identifier as its implicit alias, a range
//! variable on its own is a STRUCT of its table's columns (or the row value of a value table such as
//! `UNNEST`), and range variables are looked up before columns. `UNNEST` of an array of structs makes
//! the struct's fields columns.
//!
//! Pipe syntax (`FROM t |> WHERE ... |> SELECT ...`) is typed operator by operator over the running
//! relation. Findings are not reported inside a pipe query: a name it cannot resolve is an unknown
//! type, not a certain error.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use indexmap::IndexMap;
use kumosql_bq::dryrun::Field;
use kumosql_sql::ast::*;
use kumosql_sql::catalog::{date_part_position, is_date_part};
use serde::{Deserialize, Serialize};

use crate::gtype::{
    coercible, equivalent, incompatible, struct_value, supertype, ExprType, GType, LiteralKind,
    StructField as GField,
};
use crate::signatures as sig;

/// Expression and query nesting beyond this depth is not typed (its type is unknown).
const MAX_DEPTH: usize = 100;

// ============================================================================ results

/// One output column: `name` is `None` for an anonymous column, `ty` `None` when not known, and
/// `required` `Some(true)` only when the column can never be NULL.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TypedColumn {
    pub name: Option<String>,
    pub ty: Option<GType>,
    pub required: Option<bool>,
}

impl TypedColumn {
    pub fn new(name: impl Into<String>, ty: Option<GType>) -> Self {
        TypedColumn {
            name: Some(name.into()),
            ty,
            required: None,
        }
    }
}

/// What a finding reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCode {
    UnknownTable,
    UnknownColumn,
    AmbiguousColumn,
    IncompatibleOperands,
    SetOperationWidth,
    SetOperationType,
    InvalidFieldAccess,
    NoMatchingSignature,
    StarExceptMissing,
}

impl FindingCode {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingCode::UnknownTable => "unknown_table",
            FindingCode::UnknownColumn => "unknown_column",
            FindingCode::AmbiguousColumn => "ambiguous_column",
            FindingCode::IncompatibleOperands => "incompatible_operands",
            FindingCode::SetOperationWidth => "set_operation_width",
            FindingCode::SetOperationType => "set_operation_type",
            FindingCode::InvalidFieldAccess => "invalid_field_access",
            FindingCode::NoMatchingSignature => "no_matching_signature",
            FindingCode::StarExceptMissing => "star_except_missing",
        }
    }
}

/// An error the query certainly has.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TypeFinding {
    pub code: FindingCode,
    pub message: String,
}

/// The result of [`infer_query`] / [`infer_ast`]; see the module documentation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TypeInferenceResult {
    pub columns: Option<Vec<TypedColumn>>,
    pub findings: Vec<TypeFinding>,
    pub unknowns: Vec<(String, String)>,
    /// Why nothing could be typed (a parse error, not a query, too deep), when that is the case.
    pub error: Option<String>,
    #[serde(skip)]
    types: HashMap<usize, Option<GType>>,
    #[serde(skip)]
    relations: HashMap<usize, Option<Vec<TypedColumn>>>,
}

impl TypeInferenceResult {
    fn failed(error: impl Into<String>) -> Self {
        let error = error.into();
        TypeInferenceResult {
            unknowns: vec![("query".to_string(), error.clone())],
            error: Some(error),
            ..Default::default()
        }
    }

    /// The type of an expression of the tree given to [`infer_ast`]; `None` when it is not known
    /// (or the node was not typed).
    pub fn type_of(&self, expr: &Expr) -> Option<&GType> {
        self.types.get(&address(expr)).and_then(Option::as_ref)
    }

    /// Whether the expression node was typed at all (its type may still be unknown).
    pub fn was_typed(&self, expr: &Expr) -> bool {
        self.types.contains_key(&address(expr))
    }

    /// The columns of a `FROM` item of the tree given to [`infer_ast`]; `None` when not known.
    pub fn relation_of(&self, factor: &TableFactor) -> Option<&[TypedColumn]> {
        self.relations
            .get(&address(factor))
            .and_then(Option::as_deref)
    }

    /// Whether every output column has a complete type.
    pub fn is_complete(&self) -> bool {
        self.columns.as_ref().is_some_and(|cols| {
            cols.iter()
                .all(|c| c.ty.as_ref().is_some_and(GType::is_complete))
        })
    }

    /// The findings with the given code.
    pub fn findings_with(&self, code: FindingCode) -> Vec<&TypeFinding> {
        self.findings.iter().filter(|f| f.code == code).collect()
    }
}

fn address<T>(node: &T) -> usize {
    node as *const T as usize
}

// ============================================================================ catalog

/// One column of a catalog table: its type (`None` when unknown) and whether it may hold NULL
/// (`Some(false)` for REQUIRED columns, `None` when not known).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CatalogColumn {
    pub name: String,
    pub ty: Option<GType>,
    pub nullable: Option<bool>,
}

/// Table schemas, found under each spelling of their name (`project.dataset.table`,
/// `dataset.table`, `table`): an exact full name first, else the one table whose name ends with the
/// spelling (a spelling two tables share finds neither). User-defined functions are typed as
/// declared (never as the built-in of the same name). A table missing from the catalog is an
/// `unknown_table` finding only when `complete` says the catalog lists every table.
#[derive(Debug, Clone, Default)]
pub struct TypeCatalog {
    tables: IndexMap<String, Vec<CatalogColumn>>,
    functions: HashMap<String, Option<GType>>,
    table_functions: HashMap<String, Option<Vec<TypedColumn>>>,
    /// Whether the catalog lists every table the query can read.
    pub complete: bool,
}

fn catalog_key(name: &str) -> String {
    name.replace('`', "").trim().to_lowercase()
}

impl TypeCatalog {
    pub fn new() -> Self {
        TypeCatalog::default()
    }

    /// A catalog that lists every table (a missing one is a finding).
    pub fn complete(mut self) -> Self {
        self.complete = true;
        self
    }

    /// Add a table with its ordered `(column, type)` list.
    pub fn add_table(&mut self, name: &str, columns: Vec<(String, Option<GType>)>) {
        self.add_table_columns(
            name,
            columns
                .into_iter()
                .map(|(name, ty)| CatalogColumn {
                    name,
                    ty,
                    nullable: None,
                })
                .collect(),
        );
    }

    /// Add a table with `(column, type, nullable)` triples.
    pub fn add_table_with_nullability(
        &mut self,
        name: &str,
        columns: Vec<(String, Option<GType>, Option<bool>)>,
    ) {
        self.add_table_columns(
            name,
            columns
                .into_iter()
                .map(|(name, ty, nullable)| CatalogColumn { name, ty, nullable })
                .collect(),
        );
    }

    /// Add a table from catalog columns.
    pub fn add_table_columns(&mut self, name: &str, columns: Vec<CatalogColumn>) {
        self.tables.insert(catalog_key(name), columns);
    }

    /// Add a table from `(column, type text)` pairs (`INT64`, `ARRAY<STRUCT<a STRING>>`, `INTEGER`, ...);
    /// a type text this crate does not read is an unknown type.
    pub fn add_type_strings(&mut self, name: &str, columns: &[(&str, &str)]) {
        self.add_table(
            name,
            columns
                .iter()
                .map(|(c, t)| ((*c).to_string(), GType::parse(t)))
                .collect(),
        );
    }

    /// Add a table from a BigQuery schema: REPEATED fields are arrays, RECORD fields structs, and
    /// REQUIRED fields are never NULL.
    pub fn add_fields(&mut self, name: &str, fields: &[Field]) {
        self.add_table_columns(
            name,
            fields
                .iter()
                .map(|f| CatalogColumn {
                    name: f.name.clone(),
                    ty: GType::from_field(f),
                    nullable: match f.mode.to_ascii_uppercase().as_str() {
                        "REQUIRED" => Some(false),
                        "NULLABLE" | "" => Some(true),
                        _ => None,
                    },
                })
                .collect(),
        );
    }

    /// Add an upstream model with the columns its own inference gave (in dependency order). Returns
    /// false (nothing added) when its columns, or a column name, are not known.
    pub fn add_inferred(&mut self, name: &str, result: &TypeInferenceResult) -> bool {
        let Some(columns) = &result.columns else {
            return false;
        };
        if columns.iter().any(|c| c.name.is_none()) {
            return false;
        }
        self.add_table_columns(
            name,
            columns
                .iter()
                .map(|c| CatalogColumn {
                    name: c.name.clone().unwrap_or_default(),
                    ty: c.ty.clone(),
                    nullable: if c.required == Some(true) {
                        Some(false)
                    } else {
                        None
                    },
                })
                .collect(),
        );
        true
    }

    /// A catalog of `{table: [Field]}` schemas.
    pub fn from_fields<'a>(tables: impl IntoIterator<Item = (&'a str, &'a [Field])>) -> Self {
        let mut catalog = TypeCatalog::new();
        for (name, fields) in tables {
            catalog.add_fields(name, fields);
        }
        catalog
    }

    /// A catalog of `{table: [(column, type text)]}` schemas.
    pub fn from_type_strings<'a>(
        tables: impl IntoIterator<Item = (&'a str, &'a [(&'a str, &'a str)])>,
    ) -> Self {
        let mut catalog = TypeCatalog::new();
        for (name, columns) in tables {
            catalog.add_type_strings(name, columns);
        }
        catalog
    }

    /// Every table, by its lower-case name.
    pub fn tables(&self) -> &IndexMap<String, Vec<CatalogColumn>> {
        &self.tables
    }

    /// The key a spelling finds: the exact full name, else the one table whose name ends with it.
    pub fn resolve(&self, name: &str) -> Option<&str> {
        kumosql_core::names::resolve_table(
            name,
            |key| self.tables.get_key_value(key).map(|(k, _)| k),
            self.tables.keys(),
        )
    }

    /// The columns of the table spelled `name` (see [`TypeCatalog::resolve`]).
    pub fn lookup(&self, name: &str) -> Option<&[CatalogColumn]> {
        let key = self.resolve(name)?;
        self.tables.get(key).map(Vec::as_slice)
    }

    /// Whether a column may hold NULL: `Some(true)`/`Some(false)` when the schema says, else `None`.
    pub fn column_nullable(&self, table: &str, column: &str) -> Option<bool> {
        self.lookup(table)?
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(column))
            .and_then(|c| c.nullable)
    }

    /// Register a user-defined function; `returns` is its result type (`None` when not known).
    pub fn add_function(&mut self, name: &str, returns: Option<GType>) {
        self.functions.insert(catalog_key(name), returns);
    }

    /// Register a table-valued function; `columns` is its result schema (`None` when not known).
    pub fn add_table_function(&mut self, name: &str, columns: Option<Vec<TypedColumn>>) {
        let key = catalog_key(name);
        self.functions.insert(key.clone(), None);
        self.table_functions.insert(key, columns);
    }

    fn function_key(&self, name: &str) -> Option<String> {
        let key = catalog_key(name);
        if self.functions.contains_key(&key) {
            return Some(key);
        }
        let last = key.rsplit('.').next().unwrap_or("").to_string();
        self.functions.contains_key(&last).then_some(last)
    }

    /// Whether `name` (a dotted path is tried whole, then by its last part) is a user-defined function.
    pub fn is_function(&self, name: &str) -> bool {
        self.function_key(name).is_some()
    }

    /// The declared or body type of the user-defined function `name`; `None` when not known.
    pub fn function_type(&self, name: &str) -> Option<&GType> {
        self.function_key(name)
            .and_then(|k| self.functions.get(&k))
            .and_then(Option::as_ref)
    }

    /// The result schema of the table-valued function `name`, when declared.
    pub fn table_function_columns(&self, name: &str) -> Option<&[TypedColumn]> {
        let key = catalog_key(name);
        let found = self.table_functions.get(&key).or_else(|| {
            self.table_functions
                .get(key.rsplit('.').next().unwrap_or(""))
        })?;
        found.as_deref()
    }

    /// Register the function a `CREATE [TEMP] [AGGREGATE | TABLE] FUNCTION` statement defines, with the
    /// return type its `RETURNS` clause declares or, when it has none, the type its SQL body gives for
    /// the declared parameter types (`ANY TYPE` parameters give none). Returns false when the
    /// statement is not one this reads (nothing is registered).
    pub fn add_function_sql(&mut self, sql: &str) -> bool {
        let Ok(statement) =
            crate::sqlx::prepare(sql).and_then(|input| kumosql_sql::parse_statement(&input.sql))
        else {
            return false;
        };
        match statement {
            Statement::CreateFunction(f) => {
                let name = f.name.parts().join(".");
                let returns = match &f.returns {
                    Some(dt) => GType::from_data_type(dt),
                    None => self.sql_body_type(&f),
                };
                let returns = returns.filter(GType::is_complete);
                self.add_function(&name, returns);
                true
            }
            Statement::CreateTableFunction(f) => {
                let name = f.name.parts().join(".");
                let columns = f.returns.as_ref().and_then(|fields| {
                    fields
                        .iter()
                        .map(|field| {
                            let ty = GType::from_data_type(&field.data_type)?;
                            let name = field.name.as_ref()?.value.clone();
                            ty.is_complete().then(|| TypedColumn::new(name, Some(ty)))
                        })
                        .collect::<Option<Vec<_>>>()
                });
                self.add_table_function(&name, columns);
                true
            }
            _ => false,
        }
    }

    fn sql_body_type(&self, f: &CreateFunction) -> Option<GType> {
        if f.language
            .as_ref()
            .is_some_and(|l| !l.value.eq_ignore_ascii_case("sql"))
        {
            return None;
        }
        let FunctionBody::Expr(body) = &f.body else {
            return None;
        };
        let mut params = Vec::new();
        for p in &f.params {
            let ParamType::Type(dt) = &p.param_type else {
                return None;
            };
            let ty = GType::from_data_type(dt).filter(GType::is_complete)?;
            params.push((p.name.value.clone(), Some(ty)));
        }
        let names: HashSet<String> = params.iter().map(|(n, _)| n.to_lowercase()).collect();
        if names.len() != params.len() {
            return None;
        }
        let mut inner = TypeCatalog {
            functions: self.functions.clone(),
            table_functions: self.table_functions.clone(),
            ..Default::default()
        };
        let mut select = Select::new(vec![SelectItem::Expr {
            expr: body.clone(),
            alias: None,
        }]);
        if !params.is_empty() {
            inner.add_table("__udf_params", params);
            select.from = vec![TableWithJoins::table(ObjectName::new(["__udf_params"]))];
        }
        let query = Query::from_select(select);
        let typed = infer_ast(&query, &inner);
        let columns = typed.columns?;
        if columns.len() != 1 || !typed.findings.is_empty() {
            return None;
        }
        columns.into_iter().next()?.ty
    }
}

// ============================================================================ entry points

/// Type one query (SQL text) against `catalog`. Per-node types ([`TypeInferenceResult::type_of`])
/// are only kept by [`infer_ast`], whose caller owns the tree.
pub fn infer_query(sql: &str, catalog: &TypeCatalog) -> TypeInferenceResult {
    match crate::sqlx::prepare(sql).and_then(|input| kumosql_sql::parse_statement(&input.sql)) {
        Ok(statement) => {
            let mut result = infer_statement(&statement, catalog);
            result.types.clear();
            result.relations.clear();
            result
        }
        Err(e) => TypeInferenceResult::failed(format!("parse error: {}", e.message())),
    }
}

/// Type the query a statement reads (the statement itself, a `CREATE ... AS` query, an `INSERT`
/// source).
pub fn infer_statement(statement: &Statement, catalog: &TypeCatalog) -> TypeInferenceResult {
    match statement.query() {
        Some(query) => infer_ast(query, catalog),
        None => TypeInferenceResult::failed("not a query"),
    }
}

/// Type a parsed query against `catalog`; the result keeps the type of every node of `query`.
pub fn infer_ast(query: &Query, catalog: &TypeCatalog) -> TypeInferenceResult {
    if has_template_mask(query) {
        return TypeInferenceResult::failed("Dataform placeholder in the query");
    }
    let mut typer = Typer::new(catalog);
    let rel = typer.query(query, None, &Ctes::new());
    let columns = rel.columns.map(|cols| {
        cols.into_iter()
            .map(|c| TypedColumn {
                name: c.name,
                ty: c.t.ty,
                required: c.required,
            })
            .collect::<Vec<_>>()
    });
    let mut unknowns = std::mem::take(&mut typer.unknowns);
    let mut error = None;
    if typer.too_deep {
        error = Some("query too deep".to_string());
        unknowns.push(("query".into(), "nested too deeply to type".into()));
    }
    match &columns {
        None => unknowns.push((
            "output columns".into(),
            "the width of the result is not known".into(),
        )),
        Some(cols) => {
            for (i, c) in cols.iter().enumerate() {
                if c.ty.is_none() {
                    let label = c.name.clone().unwrap_or_else(|| format!("#{}", i + 1));
                    unknowns.push((
                        format!("column {label}"),
                        "its type is not fixed by the catalog and GoogleSQL's rules".into(),
                    ));
                }
            }
        }
    }
    let mut seen = HashSet::new();
    unknowns.retain(|u| seen.insert(u.clone()));
    TypeInferenceResult {
        columns,
        findings: typer.findings,
        unknowns,
        error,
        types: typer.types,
        relations: typer.relations,
    }
}

fn has_template_mask(query: &Query) -> bool {
    struct Finder(bool);
    impl Visitor for Finder {
        fn visit_expr(&mut self, expr: &Expr) {
            let hit = |i: &Ident| i.value.contains("__sqlx_");
            match expr {
                Expr::Identifier(i) => self.0 |= hit(i),
                Expr::CompoundIdentifier(parts) => self.0 |= parts.iter().any(hit),
                _ => {}
            }
        }
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table { name, .. } = factor {
                self.0 |= name.0.iter().any(|i| i.value.contains("__sqlx_"));
            }
        }
    }
    let mut finder = Finder(false);
    walk_query(query, &mut finder);
    finder.0
}

// ============================================================================ internals

#[derive(Debug, Clone)]
struct Col {
    name: Option<String>,
    t: ExprType,
    required: Option<bool>,
}

impl Col {
    fn new(name: Option<String>, t: ExprType) -> Self {
        Col {
            name,
            t,
            required: None,
        }
    }

    fn plain(&self) -> Col {
        Col {
            name: self.name.clone(),
            t: self.t.plain(),
            required: self.required,
        }
    }

    fn named(&self, key: &str) -> bool {
        self.name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(key))
    }
}

#[derive(Debug, Clone, Default)]
struct Rel {
    columns: Option<Vec<Col>>,
    value: Option<ExprType>,
    as_struct: bool,
}

impl Rel {
    fn unknown() -> Rel {
        Rel::default()
    }

    fn of(columns: Vec<Col>) -> Rel {
        Rel {
            columns: Some(columns),
            value: None,
            as_struct: false,
        }
    }
}

type Ctes = HashMap<String, Option<Rel>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeKind {
    Table,
    Cte,
    Derived,
    Unnest,
    Offset,
    Lambda,
    Opaque,
}

#[derive(Debug, Clone)]
struct Range {
    /// Lower case; `None` when the item has no name.
    name: Option<String>,
    columns: Option<Vec<Col>>,
    /// For a value table (UNNEST, SELECT AS VALUE): the row value the range variable stands for.
    value: Option<ExprType>,
    /// The alias as written: the column name `SELECT *` gives a value table.
    display: Option<String>,
    kind: RangeKind,
}

impl Range {
    fn new(name: Option<&str>, columns: Option<Vec<Col>>, kind: RangeKind) -> Range {
        Range {
            name: name.map(str::to_lowercase),
            columns,
            value: None,
            display: None,
            kind,
        }
    }

    fn valued(
        name: Option<&str>,
        value: ExprType,
        display: Option<String>,
        kind: RangeKind,
    ) -> Range {
        Range {
            name: name.map(str::to_lowercase),
            columns: None,
            value: Some(value),
            display,
            kind,
        }
    }

    fn struct_type(&self) -> Option<GType> {
        if let Some(v) = &self.value {
            return v.ty.clone();
        }
        let cols = self.columns.as_ref()?;
        if cols.iter().any(|c| c.t.ty.is_none()) {
            return None;
        }
        Some(GType::Struct(
            cols.iter()
                .map(|c| GField::maybe(c.name.clone(), c.t.ty.clone()))
                .collect(),
        ))
    }

    /// The columns a bare name can reach: the columns, or the fields of a STRUCT value table.
    fn addressable(&self) -> Option<Cow<'_, [Col]>> {
        if let Some(v) = &self.value {
            return match &v.ty {
                None => None,
                Some(GType::Struct(fields)) => Some(Cow::Owned(
                    fields
                        .iter()
                        .filter(|f| f.name.is_some())
                        .map(|f| Col::new(f.name.clone(), ExprType::known(f.ty.clone())))
                        .collect(),
                )),
                Some(_) => Some(Cow::Owned(Vec::new())),
            };
        }
        self.columns.as_deref().map(Cow::Borrowed)
    }

    /// The columns `SELECT *` gives for this range.
    fn star_columns(&self) -> Option<Vec<Col>> {
        if let Some(v) = &self.value {
            return match &v.ty {
                None => None,
                Some(GType::Struct(fields)) => Some(
                    fields
                        .iter()
                        .map(|f| Col::new(f.name.clone(), ExprType::known(f.ty.clone())))
                        .collect(),
                ),
                Some(_) => Some(vec![Col::new(self.display.clone(), v.clone())]),
            };
        }
        self.columns.clone()
    }
}

#[derive(Debug, Clone)]
struct Scope<'p> {
    parent: Option<&'p Scope<'p>>,
    ranges: Vec<Range>,
    /// USING columns, by lower name.
    merged: IndexMap<String, Col>,
    /// SELECT * columns in order; `None` when unknown.
    star: Option<Vec<Col>>,
    /// Range variables an earlier pipe operator dropped.
    dropped: HashSet<String>,
}

enum Found {
    Range(Range),
    Column(Col),
    Ambiguous,
    Unknown,
    None,
}

impl<'p> Scope<'p> {
    fn new(parent: Option<&'p Scope<'p>>) -> Self {
        Scope {
            parent,
            ranges: Vec::new(),
            merged: IndexMap::new(),
            star: Some(Vec::new()),
            dropped: HashSet::new(),
        }
    }

    fn lookup(&self, name: &str) -> Found {
        let key = name.to_lowercase();
        let mut ranges = self
            .ranges
            .iter()
            .filter(|r| r.name.as_deref() == Some(&key));
        match (ranges.next(), ranges.next()) {
            (Some(_), Some(_)) => return Found::Ambiguous,
            (Some(r), None) => return Found::Range(r.clone()),
            _ => {}
        }
        if let Some(c) = self.merged.get(&key) {
            return Found::Column(c.clone());
        }
        let mut found: Vec<Col> = Vec::new();
        let mut unknown = false;
        for r in &self.ranges {
            match r.addressable() {
                None => unknown = true,
                Some(cols) => found.extend(cols.iter().filter(|c| c.named(&key)).cloned()),
            }
        }
        if found.len() > 1 {
            return Found::Ambiguous;
        }
        if unknown {
            return Found::Unknown;
        }
        match found.pop() {
            Some(c) => Found::Column(c),
            None => Found::None,
        }
    }

    /// Whether the column `parts` names (`col` or `range.col`) can never be NULL here. A field of a
    /// STRUCT, a whole row and a name this scope cannot settle are not known.
    fn column_required(&self, parts: &[&str]) -> Option<bool> {
        if parts.iter().any(|p| crate::sqlx::dynamic(p)) {
            return None;
        }
        let mut s = Some(self);
        while let Some(scope) = s {
            match (scope.lookup(parts.first()?), parts) {
                (Found::None, _) => s = scope.parent,
                (Found::Column(c), [_]) => return c.required,
                (Found::Range(r), [_, column]) if r.value.is_none() => {
                    let mut named = r.columns.iter().flatten().filter(|c| c.named(column));
                    return match (named.next(), named.next()) {
                        (Some(c), None) => c.required,
                        _ => None,
                    };
                }
                _ => return None,
            }
        }
        None
    }

    fn complete_chain(&self) -> bool {
        let mut s = Some(self);
        while let Some(scope) = s {
            if scope.ranges.iter().any(|r| r.addressable().is_none()) {
                return false;
            }
            s = scope.parent;
        }
        true
    }
}

enum PathValue {
    Range(Range),
    Value(ExprType),
}

enum Step<'a> {
    Field(String),
    Index(SubscriptKind, &'a Expr),
}

#[derive(Clone)]
enum SetMode {
    Positional,
    /// `strict`, `inner`, `left` or `full`, with the BY / ON list.
    ByName(&'static str, Option<Vec<String>>),
    Unknown,
}

/// Pseudo columns BigQuery adds to some tables; their presence depends on the table, so they are
/// never typed nor reported.
const PSEUDO_COLUMNS: [&str; 6] = [
    "_PARTITIONTIME",
    "_PARTITIONDATE",
    "_TABLE_SUFFIX",
    "_FILE_NAME",
    "_CHANGE_TYPE",
    "_CHANGE_TIMESTAMP",
];

struct Typer<'c> {
    catalog: &'c TypeCatalog,
    types: HashMap<usize, Option<GType>>,
    relations: HashMap<usize, Option<Vec<TypedColumn>>>,
    findings: Vec<TypeFinding>,
    unknowns: Vec<(String, String)>,
    /// Select-list names HAVING or QUALIFY may name: never reported as unknown.
    alias_suppress: HashSet<String>,
    /// Select-list aliases that may shadow a source column there: typed as unknown.
    alias_shadow: HashSet<String>,
    with_variables: Vec<HashMap<String, ExprType>>,
    suppress_unknown_names: bool,
    depth: usize,
    too_deep: bool,
}

impl<'c> Typer<'c> {
    fn new(catalog: &'c TypeCatalog) -> Self {
        Typer {
            catalog,
            types: HashMap::new(),
            relations: HashMap::new(),
            findings: Vec::new(),
            unknowns: Vec::new(),
            alias_suppress: HashSet::new(),
            alias_shadow: HashSet::new(),
            with_variables: Vec::new(),
            suppress_unknown_names: false,
            depth: 0,
            too_deep: false,
        }
    }

    fn finding(&mut self, code: FindingCode, message: String) {
        self.findings.push(TypeFinding { code, message });
    }

    fn unknown(&mut self, what: String, reason: &str) {
        self.unknowns.push((what, reason.to_string()));
    }

    fn note(&mut self, e: &Expr, t: ExprType) -> ExprType {
        self.types.insert(address(e), t.ty.clone());
        t
    }

    fn note_relation(&mut self, factor: &TableFactor, columns: Option<&[Col]>) {
        self.relations.insert(
            address(factor),
            columns.map(|cols| {
                cols.iter()
                    .map(|c| TypedColumn {
                        name: c.name.clone(),
                        ty: c.t.ty.clone(),
                        required: c.required,
                    })
                    .collect()
            }),
        );
    }

    fn enter(&mut self) -> bool {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.too_deep = true;
            self.depth -= 1;
            return false;
        }
        true
    }

    // ------------------------------------------------------------------ queries

    fn query(&mut self, q: &Query, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Rel {
        if !self.enter() {
            return Rel::unknown();
        }
        let rel = self.query_inner(q, outer, ctes);
        self.depth -= 1;
        rel
    }

    fn query_inner(&mut self, q: &Query, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Rel {
        let local;
        let ctes = match &q.with {
            Some(with) => {
                local = self.with_clause(with, outer, ctes);
                &local
            }
            None => ctes,
        };
        if q.is_pipe() {
            return self.pipe_query(q, outer, ctes);
        }
        self.set_expr(&q.body, outer, ctes)
    }

    fn set_expr(&mut self, body: &SetExpr, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Rel {
        match body {
            SetExpr::Select(s) => self.select(s, outer, ctes),
            SetExpr::Query(q) => self.query(q, outer, ctes),
            SetExpr::SetOperation { .. } => self.set_operation(body, outer, ctes),
            SetExpr::From(_) => {
                // a pipe query with no operators: typed as one
                let q = Query::from_body(body.clone());
                self.pipe_query(&q, outer, ctes)
            }
        }
    }

    fn with_clause(&mut self, with: &With, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Ctes {
        let mut ctes = ctes.clone();
        for cte in &with.ctes {
            let name = cte.name.value.to_lowercase();
            let rel = if with.recursive && references(&cte.query, &name) {
                if cte.query.is_pipe() {
                    self.recursive_chain(&cte.query, &name, outer, &ctes)
                } else {
                    self.recursive_cte(&cte.query, &name, outer, &ctes)
                }
            } else {
                self.query(&cte.query, outer, &ctes)
            };
            ctes.insert(name, Some(rel));
        }
        ctes
    }

    /// A recursive CTE is typed by its non-recursive term; the recursive term must give the same types.
    fn recursive_cte(
        &mut self,
        body: &Query,
        name: &str,
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> Rel {
        let SetExpr::SetOperation {
            op: SetOperator::Union,
            left,
            right,
            ..
        } = &body.body
        else {
            return Rel::unknown();
        };
        let local;
        let ctes = match &body.with {
            Some(with) => {
                local = self.with_clause(with, outer, ctes);
                &local
            }
            None => ctes,
        };
        let base = self.set_expr(left, outer, ctes);
        let Some(base_cols) = base.columns else {
            return Rel::unknown();
        };
        let base_cols: Vec<Col> = base_cols.iter().map(Col::plain).collect();
        let mut step_ctes = ctes.clone();
        step_ctes.insert(name.to_string(), Some(Rel::of(base_cols.clone())));
        let step = self.set_expr(right, outer, &step_ctes);
        let Some(step_cols) = step.columns else {
            return Rel::unknown();
        };
        if step_cols.len() != base_cols.len() {
            return Rel::unknown();
        }
        for (b, s) in base_cols.iter().zip(&step_cols) {
            let same = s.t.ty == b.t.ty;
            let fits = b.t.ty.as_ref().is_some_and(|bt| coercible(&s.t, bt));
            if !same && !fits {
                return Rel::of(
                    base_cols
                        .iter()
                        .map(|c| Col::new(c.name.clone(), ExprType::unknown()))
                        .collect(),
                );
            }
        }
        Rel::of(base_cols)
    }

    /// `WITH RECURSIVE t AS ((base) |> UNION ALL (step reading t))`.
    fn recursive_chain(
        &mut self,
        q: &Query,
        name: &str,
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> Rel {
        let Some(PipeOperator::SetOperation {
            op: SetOperator::Union,
            ..
        }) = q.pipes.first()
        else {
            return Rel::unknown();
        };
        let local;
        let ctes = match &q.with {
            Some(with) => {
                local = self.with_clause(with, outer, ctes);
                &local
            }
            None => ctes,
        };
        let mark = self.findings.len();
        let head = self.pipe_head(q, outer, ctes);
        self.findings.truncate(mark);
        let Some(state) = head else {
            return Rel::unknown();
        };
        if state.ranges.iter().any(|r| r.value.is_some()) {
            return Rel::unknown();
        }
        let Some(base) = pipe_star(&state) else {
            return Rel::unknown();
        };
        let base: Vec<Col> = base.iter().map(Col::plain).collect();
        if base
            .iter()
            .any(|c| !c.t.ty.as_ref().is_some_and(GType::is_complete))
        {
            return Rel::unknown();
        }
        let mut step_ctes = ctes.clone();
        step_ctes.insert(name.to_string(), Some(Rel::of(base.clone())));
        let result = self.pipe_query(q, outer, &step_ctes);
        let Some(cols) = result.columns else {
            return Rel::unknown();
        };
        if cols.len() != base.len() {
            return Rel::unknown();
        }
        let all_named = base.iter().all(|c| c.name.is_some());
        for (position, column) in cols.iter().enumerate() {
            let expected = if all_named {
                base.iter()
                    .find(|b| b.named(column.name.as_deref().unwrap_or("")))
            } else {
                base.get(position)
            };
            match expected {
                Some(e) if e.t.ty == column.t.ty => {}
                _ => return Rel::unknown(),
            }
        }
        Rel::of(base)
    }

    fn set_operation(&mut self, body: &SetExpr, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Rel {
        let SetExpr::SetOperation {
            mode,
            corresponding,
            ..
        } = body
        else {
            return Rel::unknown();
        };
        let set_mode = set_mode(mode, corresponding);
        let leaves = set_leaves(body);
        let rels: Vec<Rel> = leaves
            .iter()
            .map(|leaf| self.set_expr(leaf, outer, ctes))
            .collect();
        self.combine_sets(set_mode, rels)
    }

    fn combine_sets(&mut self, mode: SetMode, rels: Vec<Rel>) -> Rel {
        if matches!(mode, SetMode::Unknown) || rels.iter().any(|r| r.columns.is_none()) {
            return Rel::unknown();
        }
        if let SetMode::ByName(kind, on) = mode {
            return self.by_name(&rels, kind, on);
        }
        if rels.iter().all(|r| r.value.is_some()) {
            let branch: Vec<ExprType> = rels.iter().filter_map(|r| r.value.clone()).collect();
            let common = self.set_output(&branch, "value");
            if common.ty.is_none() {
                return Rel::unknown();
            }
            return Rel {
                columns: Some(vec![Col::new(None, common.clone())]),
                value: Some(common),
                as_struct: false,
            };
        }
        let any_struct = rels.iter().any(|r| r.as_struct);
        let all_struct = rels.iter().all(|r| r.as_struct);
        if rels.iter().any(|r| r.value.is_some()) || any_struct != all_struct {
            return Rel::unknown();
        }
        let widths: BTreeSet<usize> = rels
            .iter()
            .map(|r| r.columns.as_ref().map_or(0, Vec::len))
            .collect();
        if widths.len() > 1 {
            let list: Vec<String> = widths.iter().map(usize::to_string).collect();
            self.finding(
                FindingCode::SetOperationWidth,
                format!("set operation branches have [{}] columns", list.join(", ")),
            );
            return Rel::unknown();
        }
        let first = rels[0].columns.clone().unwrap_or_default();
        let mut columns = Vec::with_capacity(first.len());
        for (position, column) in first.iter().enumerate() {
            let label = column
                .name
                .clone()
                .unwrap_or_else(|| format!("#{}", position + 1));
            let branch: Vec<ExprType> = rels
                .iter()
                .map(|r| r.columns.as_ref().expect("checked")[position].t.clone())
                .collect();
            columns.push(Col::new(
                column.name.clone(),
                self.set_output(&branch, &label),
            ));
        }
        Rel {
            columns: Some(columns),
            value: None,
            as_struct: all_struct,
        }
    }

    /// One output column of a set operation: the supertype of its branches, no longer a literal.
    fn set_output(&mut self, branch: &[ExprType], label: &str) -> ExprType {
        match supertype(branch) {
            Some(t) => t.plain(),
            None => {
                let complete = branch
                    .iter()
                    .all(|b| b.ty.as_ref().is_some_and(GType::is_complete));
                if complete && incompatible(branch) {
                    let types: Vec<String> = branch
                        .iter()
                        .map(|b| b.ty.as_ref().expect("complete").to_sql_string())
                        .collect();
                    self.finding(
                        FindingCode::SetOperationType,
                        format!(
                            "set operation output {label} has no common type: {}",
                            types.join(", ")
                        ),
                    );
                }
                ExprType::unknown()
            }
        }
    }

    /// BY NAME and CORRESPONDING: inputs matched by column name.
    fn by_name(&mut self, rels: &[Rel], mode: &str, written: Option<Vec<String>>) -> Rel {
        let on: Option<Vec<String>> = written
            .as_ref()
            .map(|w| w.iter().map(|n| n.to_lowercase()).collect());
        let mut names: Vec<Vec<Option<String>>> = Vec::new();
        for r in rels {
            if r.value.is_some() || r.as_struct {
                return Rel::unknown();
            }
            let lower: Vec<Option<String>> = r
                .columns
                .as_ref()
                .expect("checked")
                .iter()
                .map(|c| c.name.as_ref().map(|n| n.to_lowercase()))
                .collect();
            let matched: Vec<&Option<String>> = lower
                .iter()
                .filter(|k| match (&on, k) {
                    (None, _) => true,
                    (Some(on), Some(k)) => on.contains(k),
                    (Some(_), None) => false,
                })
                .collect();
            let distinct: HashSet<&Option<String>> = matched.iter().copied().collect();
            if matched.iter().any(|k| k.is_none()) || distinct.len() != matched.len() {
                return Rel::unknown();
            }
            names.push(lower);
        }
        let has = |n: &Vec<Option<String>>, key: &str| n.iter().any(|k| k.as_deref() == Some(key));
        let output: Vec<String> = if let Some(on) = &on {
            let distinct: HashSet<&String> = on.iter().collect();
            if distinct.len() != on.len() {
                return Rel::unknown();
            }
            let missing_any = |n: &Vec<Option<String>>| on.iter().any(|k| !has(n, k));
            match mode {
                "strict" | "inner" if names.iter().any(missing_any) => return Rel::unknown(),
                "left" if missing_any(&names[0]) => return Rel::unknown(),
                "full" if on.iter().any(|k| !names.iter().any(|n| has(n, k))) => {
                    return Rel::unknown()
                }
                _ => {}
            }
            on.clone()
        } else {
            let flat =
                |n: &Vec<Option<String>>| -> Vec<String> { n.iter().flatten().cloned().collect() };
            match mode {
                "strict" => {
                    let first: BTreeSet<String> = flat(&names[0]).into_iter().collect();
                    if names
                        .iter()
                        .any(|n| flat(n).into_iter().collect::<BTreeSet<_>>() != first)
                    {
                        return Rel::unknown();
                    }
                    flat(&names[0])
                }
                "inner" => flat(&names[0])
                    .into_iter()
                    .filter(|k| names[1..].iter().all(|n| has(n, k)))
                    .collect(),
                "left" => {
                    let out = flat(&names[0]);
                    if names[1..].iter().any(|n| !out.iter().any(|k| has(n, k))) {
                        return Rel::unknown();
                    }
                    out
                }
                _ => {
                    let mut out: Vec<String> = Vec::new();
                    for n in &names {
                        for k in flat(n) {
                            if !out.contains(&k) {
                                out.push(k);
                            }
                        }
                    }
                    out
                }
            }
        };
        if output.is_empty() {
            return Rel::unknown();
        }
        let mut columns = Vec::new();
        for (position, key) in output.iter().enumerate() {
            let having: Vec<(usize, usize)> = names
                .iter()
                .enumerate()
                .filter_map(|(r, n)| {
                    n.iter()
                        .position(|k| k.as_deref() == Some(key.as_str()))
                        .map(|i| (r, i))
                })
                .collect();
            let display = match &written {
                Some(w) => Some(w[position].clone()),
                None => {
                    let (r, i) = having[0];
                    rels[r].columns.as_ref().expect("checked")[i].name.clone()
                }
            };
            let branch: Vec<ExprType> = having
                .iter()
                .map(|(r, i)| rels[*r].columns.as_ref().expect("checked")[*i].t.clone())
                .collect();
            let label = display.clone().unwrap_or_default();
            columns.push(Col::new(display, self.set_output(&branch, &label)));
        }
        Rel::of(columns)
    }

    fn select(&mut self, s: &Select, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Rel {
        let mut scope = self.scope_of_from(&s.from, outer, ctes);
        if has_outer_join(&s.from) {
            weaken(&mut scope);
        }
        let mut columns: Option<Vec<Col>> = Some(Vec::new());
        let grouping_sets = has_grouping_sets(s);
        for item in &s.projection {
            let mut expanded = self.select_item(item, &scope, ctes);
            let computed = matches!(item, SelectItem::Expr { expr, .. } if !is_column(expr));
            if grouping_sets && !computed {
                // a key is NULL in the rows of a grouping set that leaves it out
                for c in expanded.iter_mut().flatten() {
                    c.required = None;
                }
            }
            match (expanded, columns.as_mut()) {
                (Some(cols), Some(out)) => out.extend(cols),
                _ => columns = None,
            }
        }
        self.check_clauses(s, &scope, ctes);
        match s.select_as {
            Some(SelectAs::Value) => match columns {
                Some(cols) if cols.len() == 1 => {
                    let t = cols[0].t.clone();
                    Rel {
                        columns: Some(vec![Col::new(None, t.clone())]),
                        value: Some(t),
                        as_struct: false,
                    }
                }
                _ => Rel::unknown(),
            },
            Some(SelectAs::Struct) => Rel {
                columns,
                value: None,
                as_struct: true,
            },
            None => Rel {
                columns,
                value: None,
                as_struct: false,
            },
        }
    }

    /// Type WHERE, HAVING and QUALIFY for their findings and node types.
    fn check_clauses(&mut self, s: &Select, scope: &Scope<'_>, ctes: &Ctes) {
        if let Some(e) = &s.where_clause {
            self.expr(e, Some(scope), ctes);
        }
        let mut suppress = HashSet::new();
        let mut shadow = HashSet::new();
        for item in &s.projection {
            if let SelectItem::Expr { expr, alias } = item {
                match alias {
                    Some(a) => {
                        let key = a.value.to_lowercase();
                        suppress.insert(key.clone());
                        let same = matches!(expr.unnested(), Expr::Identifier(i) if i.value.eq_ignore_ascii_case(&a.value));
                        if !same {
                            shadow.insert(key);
                        }
                    }
                    None => {
                        if let Some(name) = expr.implicit_name() {
                            let key = name.to_lowercase();
                            suppress.insert(key.clone());
                            if !matches!(expr.unnested(), Expr::Identifier(_)) {
                                shadow.insert(key);
                            }
                        }
                    }
                }
            }
        }
        let before = (self.alias_suppress.clone(), self.alias_shadow.clone());
        self.alias_suppress.extend(suppress);
        self.alias_shadow.extend(shadow);
        for e in s.having.iter().chain(s.qualify.iter()) {
            self.expr(e, Some(scope), ctes);
        }
        self.alias_suppress = before.0;
        self.alias_shadow = before.1;
    }

    // ------------------------------------------------------------------ FROM

    fn scope_of_from<'s>(
        &mut self,
        from: &[TableWithJoins],
        outer: Option<&'s Scope<'s>>,
        ctes: &Ctes,
    ) -> Scope<'s> {
        let mut scope = Scope::new(outer);
        for twj in from {
            self.add_item(&twj.relation, &mut scope, outer, ctes, None);
            for join in &twj.joins {
                self.add_item(&join.relation, &mut scope, outer, ctes, Some(join));
                if let JoinConstraint::On(e) = &join.constraint {
                    self.expr(e, Some(&scope), ctes);
                }
            }
        }
        scope
    }

    fn add_item(
        &mut self,
        factor: &TableFactor,
        scope: &mut Scope<'_>,
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
        join: Option<&Join>,
    ) {
        if let TableFactor::NestedJoin { table, alias: None } = factor {
            let using = |j: &Join| matches!(j.constraint, JoinConstraint::Using(_));
            if !table.joins.iter().any(using) && !join.is_some_and(using) {
                // (S JOIN T ON ..): the nested tables take part in the join like the others
                self.add_item(&table.relation, scope, outer, ctes, join);
                for nested in &table.joins {
                    self.add_item(&nested.relation, scope, outer, ctes, Some(nested));
                    if let JoinConstraint::On(e) = &nested.constraint {
                        self.expr(e, Some(scope), ctes);
                    }
                }
                return;
            }
        }
        let before = scope.star.clone();
        let new = self.range_of(factor, scope, outer, ctes);
        if let Some(first) = new.first() {
            let cols = if first.value.is_none() {
                first.columns.clone()
            } else {
                first.addressable().map(|c| c.into_owned())
            };
            self.note_relation(factor, cols.as_deref());
        }
        match join.map(|j| &j.constraint) {
            Some(JoinConstraint::Using(names)) => {
                let kind = join.map_or(JoinKind::Inner, |j| j.kind);
                self.merge_using(scope, new, names, kind, before);
            }
            _ => {
                scope.ranges.extend(new.iter().cloned());
                if let Some(star) = scope.star.as_mut() {
                    for r in &new {
                        match r.star_columns() {
                            Some(cols) => star.extend(cols),
                            None => {
                                scope.star = None;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if join.is_some_and(|j| j.natural) {
            scope.star = None;
        }
    }

    fn merge_using(
        &mut self,
        scope: &mut Scope<'_>,
        new: Vec<Range>,
        names: &[Ident],
        kind: JoinKind,
        before: Option<Vec<Col>>,
    ) {
        let left_ranges = scope.ranges.clone();
        scope.ranges.extend(new.iter().cloned());
        let mut right_cols: Option<Vec<Col>> = Some(Vec::new());
        for r in &new {
            match (r.star_columns(), right_cols.as_mut()) {
                (Some(cols), Some(out)) => out.extend(cols),
                _ => right_cols = None,
            }
        }
        let mut merged_star = Vec::new();
        for name in names {
            let key = name.value.to_lowercase();
            let left = unique(&left_ranges, &scope.merged, &key, &name.value);
            let right = unique(&new, &IndexMap::new(), &key, &name.value);
            let col = match (left, right) {
                (Some(l), Some(r)) => {
                    let col_name = if kind == JoinKind::Right {
                        r.name.clone()
                    } else {
                        l.name.clone()
                    };
                    let t = match (&l.t.ty, &r.t.ty) {
                        (Some(a), Some(b)) if a == b => ExprType::of(a.clone()),
                        _ => ExprType::unknown(),
                    };
                    Col::new(col_name, t)
                }
                _ => Col::new(Some(name.value.clone()), ExprType::unknown()),
            };
            scope.merged.insert(key, col.clone());
            merged_star.push(col);
        }
        let (Some(star_left), Some(right_cols)) = (before, right_cols) else {
            scope.star = None;
            return;
        };
        let keys: HashSet<String> = names.iter().map(|n| n.value.to_lowercase()).collect();
        let in_keys = |c: &Col| {
            c.name
                .as_ref()
                .is_some_and(|n| keys.contains(&n.to_lowercase()))
        };
        if star_left.iter().filter(|c| in_keys(c)).count() != keys.len()
            || right_cols.iter().filter(|c| in_keys(c)).count() != keys.len()
        {
            scope.star = None;
            return;
        }
        let mut star = merged_star;
        star.extend(star_left.into_iter().filter(|c| !in_keys(c)));
        star.extend(right_cols.into_iter().filter(|c| !in_keys(c)));
        scope.star = Some(star);
    }

    /// The range variables one FROM item adds (an UNNEST WITH OFFSET adds two).
    fn range_of(
        &mut self,
        factor: &TableFactor,
        scope: &Scope<'_>,
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> Vec<Range> {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                vec![self.table_range(name, alias.as_ref(), scope, ctes)]
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                // a subquery may read the FROM items to its left (a correlated join)
                let rel = self.query(subquery, Some(scope), ctes);
                let alias_name = alias.as_ref().map(|a| a.value.as_str());
                vec![rel_range(rel, alias_name, RangeKind::Derived)]
            }
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => self.unnest_range(array, alias.as_ref(), with_offset.as_ref(), scope, ctes),
            TableFactor::TableFunction { function, alias } => {
                for arg in &function.args {
                    if let FunctionArg::Expr(e) = arg {
                        self.expr(e, Some(scope), ctes);
                    }
                }
                let fname = function.name.parts().join(".");
                let range_name = alias
                    .as_ref()
                    .map_or_else(|| function.name.base_name(), |a| a.value.clone());
                match self.catalog.table_function_columns(&fname) {
                    Some(cols) => {
                        let cols = cols
                            .iter()
                            .map(|c| Col::new(c.name.clone(), ExprType::known(c.ty.clone())))
                            .collect();
                        vec![Range::new(
                            Some(&range_name),
                            Some(cols),
                            RangeKind::Derived,
                        )]
                    }
                    None => {
                        self.unknown(
                            format!("table function {fname}"),
                            "its result schema is not in the catalog",
                        );
                        vec![Range::new(
                            alias.as_ref().map(|a| a.value.as_str()),
                            None,
                            RangeKind::Opaque,
                        )]
                    }
                }
            }
            TableFactor::NestedJoin { alias, .. } => vec![Range::new(
                alias.as_ref().map(|a| a.value.as_str()),
                None,
                RangeKind::Opaque,
            )],
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let base = self.range_of(table, scope, outer, ctes);
                let columns = match base.as_slice() {
                    [b] if b.value.is_none() && b.columns.is_some() => {
                        self.pivot(b, aggregates, value_column, values, outer, ctes)
                    }
                    _ => None,
                };
                vec![Range::new(
                    alias.as_ref().map(|a| a.value.as_str()),
                    columns,
                    RangeKind::Derived,
                )]
            }
            TableFactor::Unpivot {
                table,
                value_columns,
                name_column,
                columns,
                alias,
                ..
            } => {
                let base = self.range_of(table, scope, outer, ctes);
                let out = match base.as_slice() {
                    [b] if b.value.is_none() && b.columns.is_some() => {
                        unpivot(b, value_columns, name_column, columns)
                    }
                    _ => None,
                };
                vec![Range::new(
                    alias.as_ref().map(|a| a.value.as_str()),
                    out,
                    RangeKind::Derived,
                )]
            }
            TableFactor::MatchRecognize { table, spec, alias } => {
                let base = self.range_of(table, scope, outer, ctes);
                let out = match base.as_slice() {
                    [b] if b.value.is_none() && b.columns.is_some() => {
                        let taken: Vec<String> = b.name.iter().cloned().collect();
                        self.match_recognize(b, &taken, spec, outer, ctes)
                    }
                    _ => None,
                };
                vec![Range::new(
                    alias.as_ref().map(|a| a.value.as_str()),
                    out,
                    RangeKind::Derived,
                )]
            }
            TableFactor::Align { table, spec, alias } => {
                let base = self.range_of(table, scope, outer, ctes);
                let out = match base.as_slice() {
                    [b] if b.value.is_none() && b.columns.is_some() => {
                        self.align(b, spec, outer, ctes)
                    }
                    _ => None,
                };
                vec![Range::new(
                    alias.as_ref().map(|a| a.value.as_str()),
                    out,
                    RangeKind::Derived,
                )]
            }
        }
    }

    fn table_range(
        &mut self,
        name: &ObjectName,
        alias: Option<&Ident>,
        scope: &Scope<'_>,
        ctes: &Ctes,
    ) -> Range {
        let parts = name.parts();
        let last = parts.last().cloned().unwrap_or_default();
        let range_name = alias.map_or(last.clone(), |a| a.value.clone());
        let display = alias.map_or(last.clone(), |a| a.value.clone());
        // A path whose first part is a range variable or column to its left is an array to unnest.
        if parts.len() > 1 && matches!(visible(scope, &parts[0]), Visible::Range | Visible::Column)
        {
            let array = self.path_value(&parts, Some(scope), ctes);
            let element = match &array.ty {
                Some(GType::Array(e)) => ExprType::known(e.as_deref().cloned()),
                _ => ExprType::unknown(),
            };
            return Range::valued(Some(&range_name), element, Some(display), RangeKind::Unnest);
        }
        if parts.len() == 1 {
            if let Some(rel) = ctes.get(&parts[0].to_lowercase()) {
                return match rel {
                    Some(rel) => {
                        let mut r = rel_range(rel.clone(), Some(&range_name), RangeKind::Cte);
                        if r.value.is_some() {
                            r.display = Some(display);
                        }
                        r
                    }
                    None => Range::new(Some(&range_name), None, RangeKind::Cte),
                };
            }
        }
        let dotted = parts.join(".");
        match self.catalog.lookup(&dotted) {
            Some(columns) => {
                let cols = columns
                    .iter()
                    .map(|c| Col {
                        name: Some(c.name.clone()),
                        t: ExprType::known(c.ty.clone()),
                        required: (c.nullable == Some(false)).then_some(true),
                    })
                    .collect();
                Range::new(Some(&range_name), Some(cols), RangeKind::Table)
            }
            None => {
                if self.catalog.complete && !crate::sqlx::dynamic(&dotted) {
                    self.finding(
                        FindingCode::UnknownTable,
                        format!("table {dotted} is not in the catalog"),
                    );
                }
                self.unknown(format!("table {dotted}"), "no schema for it in the catalog");
                Range::new(Some(&range_name), None, RangeKind::Table)
            }
        }
    }

    fn unnest_range(
        &mut self,
        array: &Expr,
        alias: Option<&Ident>,
        with_offset: Option<&Option<Ident>>,
        scope: &Scope<'_>,
        ctes: &Ctes,
    ) -> Vec<Range> {
        let t = if is_path(array) {
            self.array_path(array, Some(scope), ctes)
        } else {
            self.expr(array, Some(scope), ctes)
        };
        let element = match &t.ty {
            Some(GType::Array(e)) if !t.is_null_literal() => ExprType::known(e.as_deref().cloned()),
            _ => ExprType::unknown(),
        };
        let name = alias.map(|a| a.value.clone());
        let mut ranges = vec![Range::valued(
            name.as_deref(),
            element,
            name.clone(),
            RangeKind::Unnest,
        )];
        if let Some(offset) = with_offset {
            let off = offset
                .as_ref()
                .map_or_else(|| "offset".to_string(), |o| o.value.clone());
            ranges.push(Range::valued(
                Some(&off),
                ExprType::of(GType::Int64),
                Some(off.clone()),
                RangeKind::Offset,
            ));
        }
        ranges
    }

    /// `MATCH_RECOGNIZE`: the `PARTITION BY` columns, then the `MEASURES`. A pattern variable ranges over the input's
    /// rows (`up.a` is column `a`); `MATCH_NUMBER()` and `MATCH_ROW_NUMBER()` are INT64, `CLASSIFIER()` STRING, and
    /// `FIRST(e)` / `LAST(e)` have the type of `e`. A variable named like a column or a range variable (`taken`)
    /// could be read either way, and a `PARTITION BY` item that is not a column has no name: both are unknown.
    fn match_recognize(
        &mut self,
        base: &Range,
        taken: &[String],
        spec: &MatchRecognize,
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> Option<Vec<Col>> {
        let base_cols = base.columns.as_ref()?;
        let variables: Vec<String> = spec
            .variables()
            .iter()
            .map(|v| v.value.to_lowercase())
            .collect();
        let shadowed = variables.iter().any(|v| {
            taken.iter().any(|t| t.eq_ignore_ascii_case(v))
                || base_cols
                    .iter()
                    .any(|c| c.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(v)))
        });
        if shadowed {
            return None;
        }
        let mut scope = Scope::new(outer);
        scope.ranges.push(base.clone());
        let mut columns = Vec::new();
        for p in &spec.partition_by {
            if !matches!(p, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                return None;
            }
            let name = p.implicit_name()?;
            let t = self.expr(p, Some(&scope), ctes);
            columns.push(Col::new(Some(name), t.plain()));
        }
        for (measure, name) in &spec.measures {
            let rewritten = match_measure(measure, &variables);
            let t = self.expr(&rewritten, Some(&scope), ctes);
            columns.push(Col::new(Some(name.value.clone()), t.plain()));
        }
        let lower: Vec<String> = columns
            .iter()
            .filter_map(|c| c.name.as_ref().map(|n| n.to_lowercase()))
            .collect();
        if lower.iter().collect::<HashSet<_>>().len() != columns.len() {
            return None;
        }
        Some(columns)
    }

    /// `ALIGN`: the `PARTITION BY` columns, then the `METRICS`, then the aligned timestamp column (`timestamp` unless
    /// named; TIMESTAMP when the input column is one). A metric is typed as the aggregate it applies (SUM, COUNT, MIN,
    /// MAX, AVG) without its `WITHIN` range; any other metric is unknown.
    fn align(
        &mut self,
        base: &Range,
        spec: &Align,
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> Option<Vec<Col>> {
        let base_cols = base.columns.as_ref()?;
        let stamp_name = spec
            .timestamp
            .as_ref()
            .map(|t| t.value.clone())
            .unwrap_or_else(|| "timestamp".to_string());
        let matching: Vec<&Col> = base_cols
            .iter()
            .filter(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&stamp_name))
            })
            .collect();
        let stamp = match matching.as_slice() {
            [c] if c.t.ty == Some(GType::Timestamp) => ExprType::known(Some(GType::Timestamp)),
            _ => ExprType::unknown(),
        };
        let mut scope = Scope::new(outer);
        scope.ranges.push(base.clone());
        let mut columns = Vec::new();
        for p in &spec.partition_by {
            let name = p
                .alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| p.expr.implicit_name())?;
            let t = self.expr(&p.expr, Some(&scope), ctes);
            columns.push(Col::new(Some(name), t.plain()));
        }
        // a metric may name a PARTITION BY alias the input does not have
        let input_names: HashSet<String> = base_cols
            .iter()
            .filter_map(|c| c.name.as_ref().map(|n| n.to_lowercase()))
            .collect();
        let extra: Vec<Col> = columns
            .iter()
            .filter(|c| {
                c.name
                    .as_ref()
                    .is_some_and(|n| !input_names.contains(&n.to_lowercase()))
            })
            .cloned()
            .collect();
        let mut metric_scope = Scope::new(outer);
        metric_scope.ranges.push(base.clone());
        if !extra.is_empty() {
            metric_scope
                .ranges
                .push(Range::new(None, Some(extra), RangeKind::Derived));
        }
        for m in &spec.metrics {
            let name = m
                .alias
                .as_ref()
                .map(|a| a.value.clone())
                .or_else(|| m.expr.implicit_name());
            let aggregate = matches!(
                &m.expr,
                Expr::Function(f) if f.over.is_none()
                    && f.name.0.len() == 1
                    && ["SUM", "COUNT", "MIN", "MAX", "AVG"]
                        .iter()
                        .any(|a| f.name.0[0].value.eq_ignore_ascii_case(a))
            );
            let t = if m.within.is_some() && aggregate {
                self.expr(&m.expr, Some(&metric_scope), ctes).plain()
            } else {
                ExprType::unknown()
            };
            columns.push(Col::new(name, t));
        }
        columns.push(Col::new(Some(spec.output_timestamp_name()), stamp));
        Some(columns)
    }

    fn pivot(
        &mut self,
        base: &Range,
        aggregates: &[ExprWithAlias],
        value_column: &Expr,
        values: &[ExprWithAlias],
        outer: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> Option<Vec<Col>> {
        let base_cols = base.columns.as_ref()?;
        let mut scope = Scope::new(outer);
        scope.ranges.push(base.clone());
        let mut aggs = Vec::new();
        for agg in aggregates {
            let t = self.expr(&agg.expr, Some(&scope), ctes);
            aggs.push((agg.alias.as_ref().map(|a| a.value.clone()), t));
        }
        if aggs.len() > 1 && aggs.iter().any(|(p, _)| p.is_none()) {
            return None;
        }
        let source = self.expr(value_column, Some(&scope), ctes);
        let lower: Vec<String> = base_cols
            .iter()
            .map(|c| c.name.as_ref().map(|n| n.to_lowercase()))
            .collect::<Option<Vec<_>>>()?;
        if lower.iter().collect::<HashSet<_>>().len() != lower.len() {
            return None;
        }
        let mut read = HashSet::new();
        for e in aggregates
            .iter()
            .map(|a| &a.expr)
            .chain(std::iter::once(value_column))
        {
            for parts in column_refs(e)? {
                let parts: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
                if parts.len() > 1
                    && base.name.as_deref() == Some(parts[0].as_str())
                    && lower.contains(&parts[1])
                {
                    read.insert(parts[1].clone());
                } else if lower.contains(&parts[0]) {
                    read.insert(parts[0].clone());
                }
            }
        }
        let mut columns: Vec<Col> = base_cols
            .iter()
            .filter(|c| !read.contains(&c.name.as_deref().unwrap_or("").to_lowercase()))
            .map(Col::plain)
            .collect();
        for value in values {
            let label = pivot_value_name(value, source.ty.as_ref())?;
            for (prefix, t) in &aggs {
                let name = match prefix {
                    Some(p) => format!("{p}_{label}"),
                    None => label.clone(),
                };
                columns.push(Col::new(Some(name), t.plain()));
            }
        }
        Some(columns)
    }

    // ------------------------------------------------------------------ array paths

    /// The value a dotted name denotes before any array flattening.
    fn path_value(&mut self, parts: &[String], scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        let head = self.path(&parts[..1], scope, ctes);
        let mut rest = &parts[1..];
        let head = match head {
            PathValue::Value(t) => t,
            PathValue::Range(r) => {
                if let Some(v) = r.value {
                    v
                } else if !rest.is_empty() {
                    let t = match self.path(&parts[..2], scope, ctes) {
                        PathValue::Value(t) => t,
                        PathValue::Range(r) => ExprType::known(r.struct_type()),
                    };
                    rest = &parts[2..];
                    t
                } else {
                    ExprType::known(r.struct_type())
                }
            }
        };
        let steps: Vec<Step> = rest.iter().map(|n| Step::Field(n.clone())).collect();
        flatten_steps(&head.plain(), &steps)
    }

    /// An array path in a position that flattens it (`UNNEST(arr.field)`): a field access on an ARRAY
    /// of STRUCTs reads the field of every element, and the result is an ARRAY of it.
    fn array_path(&mut self, node: &Expr, scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        let mut steps: Vec<Step> = Vec::new();
        let mut current = node;
        loop {
            match current {
                Expr::Nested(inner) => current = inner,
                Expr::FieldAccess { expr, field } => {
                    steps.insert(0, Step::Field(field.value.clone()));
                    current = expr;
                }
                Expr::Subscript { expr, kind, index } => {
                    steps.insert(0, Step::Index(*kind, index));
                    current = expr;
                }
                _ => break,
            }
        }
        for step in &steps {
            if let Step::Index(_, index) = step {
                self.expr(index, scope, ctes);
            }
        }
        let base = match current {
            Expr::CompoundIdentifier(parts) => {
                let parts: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
                let t = self.path_value(&parts, scope, ctes);
                self.note(current, t)
            }
            other => self.expr(other, scope, ctes),
        };
        let t = flatten_steps(&base, &steps);
        self.note(node, t)
    }

    // ------------------------------------------------------------------ SELECT list

    fn select_item(
        &mut self,
        item: &SelectItem,
        scope: &Scope<'_>,
        ctes: &Ctes,
    ) -> Option<Vec<Col>> {
        match item {
            SelectItem::Wildcard(options) => {
                let star = scope.star.clone()?;
                self.except_replace(star, options, scope, ctes)
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                let target = match qualifier {
                    Expr::Identifier(i) => {
                        self.path(std::slice::from_ref(&i.value), Some(scope), ctes)
                    }
                    Expr::CompoundIdentifier(parts) => {
                        let parts: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
                        self.path(&parts, Some(scope), ctes)
                    }
                    other => PathValue::Value(self.expr(other, Some(scope), ctes)),
                };
                let columns = match target {
                    PathValue::Range(r) => match &r.value {
                        Some(v) => match &v.ty {
                            Some(GType::Struct(fields)) => struct_cols(fields),
                            _ => return None,
                        },
                        None => r.columns.clone()?,
                    },
                    PathValue::Value(t) => match &t.ty {
                        Some(GType::Struct(fields)) => struct_cols(fields),
                        _ => return None,
                    },
                };
                self.except_replace(columns, options, scope, ctes)
            }
            SelectItem::Expr { expr, alias } => {
                let t = self.expr(expr, Some(scope), ctes);
                let name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| expr.implicit_name())
                    .filter(|n| !crate::sqlx::dynamic(n));
                let required = required(expr, &t, scope);
                Some(vec![Col { name, t, required }])
            }
        }
    }

    fn except_replace(
        &mut self,
        mut columns: Vec<Col>,
        options: &WildcardOptions,
        scope: &Scope<'_>,
        ctes: &Ctes,
    ) -> Option<Vec<Col>> {
        for e in &options.except {
            if !columns.iter().any(|c| c.named(&e.value)) {
                self.finding(
                    FindingCode::StarExceptMissing,
                    format!("column {} in SELECT * EXCEPT is not in the star", e.value),
                );
                return None;
            }
            columns.retain(|c| !c.named(&e.value));
        }
        for r in &options.replace {
            let alias = r.alias.as_ref()?;
            let t = self.expr(&r.expr, Some(scope), ctes);
            let positions: Vec<usize> = columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.named(&alias.value))
                .map(|(i, _)| i)
                .collect();
            if positions.len() != 1 {
                if positions.is_empty() {
                    self.finding(
                        FindingCode::StarExceptMissing,
                        format!(
                            "column {} in SELECT * REPLACE is not in the star",
                            alias.value
                        ),
                    );
                }
                return None;
            }
            let p = positions[0];
            columns[p] = Col::new(columns[p].name.clone(), t);
        }
        Some(columns)
    }

    // ------------------------------------------------------------------ names

    /// Resolve a dotted path: a range when it names a whole range variable, else a value.
    fn path(&mut self, parts: &[String], scope: Option<&Scope<'_>>, _ctes: &Ctes) -> PathValue {
        let unknown = PathValue::Value(ExprType::unknown());
        if parts.is_empty() || parts.iter().any(|p| crate::sqlx::dynamic(p)) {
            return unknown;
        }
        let first = &parts[0];
        if parts.len() == 1 {
            if self.alias_shadow.contains(&first.to_lowercase()) {
                return unknown;
            }
            if PSEUDO_COLUMNS.contains(&first.to_ascii_uppercase().as_str()) {
                return unknown;
            }
        }
        let mut s = scope;
        while let Some(current) = s {
            match current.lookup(first) {
                Found::None => {
                    s = current.parent;
                    continue;
                }
                Found::Ambiguous => {
                    self.finding(
                        FindingCode::AmbiguousColumn,
                        format!("{first} is ambiguous"),
                    );
                    return unknown;
                }
                Found::Unknown => return unknown,
                Found::Range(target) => {
                    let rest = &parts[1..];
                    if let Some(v) = &target.value {
                        if rest.is_empty() {
                            return PathValue::Range(target);
                        }
                        return PathValue::Value(self.fields(v.clone(), rest));
                    }
                    if rest.is_empty() {
                        return PathValue::Range(target);
                    }
                    let Some(columns) = &target.columns else {
                        return unknown;
                    };
                    let matches: Vec<&Col> = columns.iter().filter(|c| c.named(&rest[0])).collect();
                    if matches.len() != 1 {
                        if matches.is_empty() {
                            self.finding(
                                FindingCode::UnknownColumn,
                                format!(
                                    "{} has no column {}",
                                    target.name.as_deref().unwrap_or("the table"),
                                    rest[0]
                                ),
                            );
                        }
                        return unknown;
                    }
                    let t = matches[0].t.plain();
                    return PathValue::Value(self.fields(t, &rest[1..]));
                }
                Found::Column(col) => {
                    return PathValue::Value(self.fields(col.t.plain(), &parts[1..]));
                }
            }
        }
        if let Some(scope) = scope {
            if scope.complete_chain()
                && !self.alias_suppress.contains(&first.to_lowercase())
                && !self.suppress_unknown_names
            {
                self.finding(
                    FindingCode::UnknownColumn,
                    format!("unrecognized name {first}"),
                );
            }
        }
        unknown
    }

    fn fields(&mut self, mut t: ExprType, names: &[String]) -> ExprType {
        for name in names {
            let Some(ty) = t.ty.clone() else {
                return ExprType::unknown();
            };
            match &ty {
                GType::Json => {
                    t = ExprType::of(GType::Json);
                    continue;
                }
                GType::Struct(fields) => {
                    let matches: Vec<&GField> = fields
                        .iter()
                        .filter(|f| {
                            f.name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                        })
                        .collect();
                    if matches.len() != 1 {
                        if matches.is_empty() && ty.is_complete() {
                            self.finding(
                                FindingCode::InvalidFieldAccess,
                                format!("field {name} is not in {}", ty.to_sql_string()),
                            );
                        }
                        return ExprType::unknown();
                    }
                    t = ExprType::known(matches[0].ty.clone());
                }
                other => {
                    if other.is_scalar() {
                        self.finding(
                            FindingCode::InvalidFieldAccess,
                            format!(
                                "cannot access field {name} on a value of type {}",
                                other.to_sql_string()
                            ),
                        );
                    }
                    return ExprType::unknown();
                }
            }
        }
        t
    }

    // ------------------------------------------------------------------ expressions

    fn expr(&mut self, e: &Expr, scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        if !self.enter() {
            return self.note(e, ExprType::unknown());
        }
        let t = self.expr_inner(e, scope, ctes);
        self.depth -= 1;
        self.note(e, t)
    }

    fn expr_inner(&mut self, e: &Expr, scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        match e {
            Expr::Nested(inner) => {
                let t = self.expr(inner, scope, ctes);
                if t.lit == Some(LiteralKind::EmptyArray) {
                    t.plain()
                } else {
                    t
                }
            }
            Expr::Literal(lit) => self.literal(lit, scope, ctes),
            Expr::Identifier(ident) => {
                let key = ident.value.to_lowercase();
                for env in self.with_variables.iter().rev() {
                    if let Some(t) = env.get(&key) {
                        return t.clone();
                    }
                }
                self.resolve(std::slice::from_ref(&ident.value), scope, ctes)
            }
            Expr::CompoundIdentifier(parts) => {
                let parts: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
                self.resolve(&parts, scope, ctes)
            }
            Expr::Parameter(_) | Expr::Default | Expr::Lambda { .. } => ExprType::unknown(),
            Expr::NamedArg { value, .. } => self.expr(value, scope, ctes),
            Expr::UnaryOp { op, expr } => {
                let t = self.expr(expr, scope, ctes);
                match op {
                    UnaryOperator::Not => ExprType::of(GType::Bool),
                    UnaryOperator::Minus => sig::negate(&t),
                    UnaryOperator::Plus => {
                        if t.ty
                            .as_ref()
                            .is_some_and(|g| g.is_numeric() || *g == GType::Interval)
                        {
                            t
                        } else {
                            ExprType::unknown()
                        }
                    }
                    UnaryOperator::BitNot => sig::bitwise(&t),
                }
            }
            Expr::BinaryOp { left, op, right } => self.binary(left, *op, right, scope, ctes),
            Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => {
                self.expr(expr, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::IsDistinctFrom { left, right, .. } => {
                self.expr(left, scope, ctes);
                self.expr(right, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::InList { expr, list, .. } => {
                self.expr(expr, scope, ctes);
                for item in list {
                    self.expr(item, scope, ctes);
                }
                ExprType::of(GType::Bool)
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr, scope, ctes);
                self.query(subquery, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::InUnnest { expr, array, .. } => {
                self.expr(expr, scope, ctes);
                self.expr(array, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr, scope, ctes);
                self.expr(low, scope, ctes);
                self.expr(high, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::Like { expr, pattern, .. } => {
                self.expr(expr, scope, ctes);
                self.expr(pattern, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                self.expr(expr, scope, ctes);
                match patterns {
                    LikePatterns::List(list) => {
                        for p in list {
                            self.expr(p, scope, ctes);
                        }
                    }
                    LikePatterns::Unnest(a) => {
                        self.expr(a, scope, ctes);
                    }
                    LikePatterns::Subquery(q) => {
                        self.query(q, scope, ctes);
                    }
                }
                ExprType::of(GType::Bool)
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => self.case(
                operand.as_deref(),
                branches,
                else_result.as_deref(),
                scope,
                ctes,
            ),
            Expr::Cast {
                expr,
                data_type,
                format,
                time_zone,
                ..
            } => {
                self.expr(expr, scope, ctes);
                for x in format.iter().chain(time_zone.iter()) {
                    self.expr(x, scope, ctes);
                }
                ExprType::known(GType::from_data_type(data_type))
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                let source = self.expr(expr, scope, ctes);
                if let Some(tz) = time_zone {
                    self.expr(tz, scope, ctes);
                }
                let part_name = match part.as_ref() {
                    Expr::Identifier(i) => i.value.clone(),
                    Expr::Function(f) => f.upper_name(),
                    _ => return ExprType::unknown(),
                };
                sig::extract(&part_name, &source, time_zone.is_some())
            }
            Expr::Struct { fields, typed } => self.struct_expr(fields, typed.as_ref(), scope, ctes),
            Expr::Tuple(items) => {
                let ts: Vec<ExprType> = items.iter().map(|i| self.expr(i, scope, ctes)).collect();
                if ts.len() < 2 || ts.iter().any(|t| t.ty.is_none()) {
                    return ExprType::unknown();
                }
                struct_value(
                    ts.into_iter()
                        .zip(items)
                        .map(|(t, e)| (None, t, is_bool_literal(e)))
                        .collect(),
                )
            }
            Expr::Array {
                elements,
                element_type,
                ..
            } => self.array(elements, element_type.as_deref(), scope, ctes),
            Expr::ArraySubquery(q) => {
                let rel = self.query(q, scope, ctes);
                let element = single_value(&rel);
                match element.ty {
                    Some(t) => ExprType::of(GType::array(t)),
                    None => ExprType::unknown(),
                }
            }
            Expr::Subscript { expr, kind, index } => {
                self.subscript(expr, *kind, index, scope, ctes)
            }
            Expr::FieldAccess { expr, field } => {
                let inner = self.expr(expr, scope, ctes);
                self.fields(inner.plain(), std::slice::from_ref(&field.value))
            }
            Expr::Function(f) => self.function(f, scope, ctes),
            Expr::Subquery(q) => {
                let rel = self.query(q, scope, ctes);
                single_value(&rel)
            }
            Expr::Exists(q) => {
                self.query(q, scope, ctes);
                ExprType::of(GType::Bool)
            }
            Expr::ScalarWith { bindings, body } => {
                self.with_variables.push(HashMap::new());
                for (name, value) in bindings {
                    let t = self.expr(value, scope, ctes).plain();
                    if let Some(env) = self.with_variables.last_mut() {
                        env.insert(name.value.to_lowercase(), t);
                    }
                }
                let t = self.expr(body, scope, ctes).plain();
                self.with_variables.pop();
                t
            }
        }
    }

    fn resolve(&mut self, parts: &[String], scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        match self.path(parts, scope, ctes) {
            PathValue::Range(r) => ExprType::known(r.struct_type()),
            PathValue::Value(t) => t,
        }
    }

    fn literal(&mut self, lit: &Literal, scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        match lit {
            Literal::Null => ExprType::null_literal(),
            Literal::Bool(_) => ExprType::of(GType::Bool),
            Literal::Int(text) => {
                let value = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                    Some(hex) => i128::from_str_radix(hex, 16).ok(),
                    None => text.parse::<i128>().ok(),
                };
                match value {
                    Some(v) if v <= i64::MAX as i128 => {
                        ExprType::literal(GType::Int64, LiteralKind::Int)
                    }
                    _ => ExprType::unknown(),
                }
            }
            Literal::Float(_) => ExprType::literal(GType::Float64, LiteralKind::Float),
            Literal::Numeric(_) => ExprType::of(GType::Numeric),
            Literal::BigNumeric(_) => ExprType::of(GType::BigNumeric),
            Literal::String(_) => ExprType::literal(GType::String, LiteralKind::String),
            Literal::Bytes(_) => ExprType::literal(GType::Bytes, LiteralKind::Bytes),
            Literal::Date(_) => ExprType::of(GType::Date),
            Literal::Datetime(_) => ExprType::of(GType::Datetime),
            Literal::Time(_) => ExprType::of(GType::Time),
            Literal::Timestamp(_) => ExprType::of(GType::Timestamp),
            Literal::Interval(i) => {
                self.expr(&i.value, scope, ctes);
                ExprType::of(GType::Interval)
            }
            Literal::Json(_) => ExprType::of(GType::Json),
            Literal::Range { element, .. } => match GType::from_data_type(element) {
                Some(t) => ExprType::of(GType::range(t)),
                None => ExprType::unknown(),
            },
        }
    }

    fn binary(
        &mut self,
        left: &Expr,
        op: BinaryOperator,
        right: &Expr,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        let l = self.expr(left, scope, ctes);
        let r = self.expr(right, scope, ctes);
        match op {
            BinaryOperator::Or
            | BinaryOperator::And
            | BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq => ExprType::of(GType::Bool),
            BinaryOperator::Plus => sig::arithmetic("+", &l, &r),
            BinaryOperator::Minus => sig::arithmetic("-", &l, &r),
            BinaryOperator::Multiply => sig::arithmetic("*", &l, &r),
            BinaryOperator::Divide => sig::arithmetic("/", &l, &r),
            BinaryOperator::BitOr | BinaryOperator::BitXor | BinaryOperator::BitAnd => {
                sig::bitwise_pair(&l, &r.plain())
            }
            BinaryOperator::ShiftLeft | BinaryOperator::ShiftRight => sig::bitwise(&l),
            BinaryOperator::Concat => sig::concat(&[l, r]),
        }
    }

    fn case(
        &mut self,
        operand: Option<&Expr>,
        branches: &[CaseWhen],
        else_result: Option<&Expr>,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        if let Some(o) = operand {
            self.expr(o, scope, ctes);
        }
        let mut results = Vec::new();
        for b in branches {
            self.expr(&b.condition, scope, ctes);
            results.push(self.expr(&b.result, scope, ctes));
        }
        results.push(match else_result {
            Some(e) => self.expr(e, scope, ctes),
            None => ExprType::null_literal(),
        });
        branch_result(&results)
    }

    fn struct_expr(
        &mut self,
        fields: &[StructExprField],
        typed: Option<&Vec<StructField>>,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        let ts: Vec<ExprType> = fields
            .iter()
            .map(|f| self.expr(&f.expr, scope, ctes))
            .collect();
        if let Some(typed) = typed {
            return ExprType::known(GType::from_data_type(&DataType::Struct(typed.clone())));
        }
        if ts.iter().any(|t| t.ty.is_none()) {
            return ExprType::unknown();
        }
        struct_value(
            fields
                .iter()
                .zip(ts)
                .map(|(f, t)| {
                    let name = f
                        .alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| f.expr.implicit_name());
                    (name, t, is_bool_literal(&f.expr))
                })
                .collect(),
        )
    }

    fn array(
        &mut self,
        elements: &[Expr],
        element_type: Option<&DataType>,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        let ts: Vec<ExprType> = elements.iter().map(|e| self.expr(e, scope, ctes)).collect();
        if let Some(dt) = element_type {
            return match GType::from_data_type(dt) {
                Some(t) => ExprType::of(GType::array(t)),
                None => ExprType::unknown(),
            };
        }
        if ts.is_empty() {
            return ExprType::literal(GType::array(GType::Int64), LiteralKind::EmptyArray);
        }
        match supertype(&ts) {
            Some(st) if st.ty.is_some() => ExprType::of(GType::array(st.ty.expect("checked"))),
            _ => ExprType::unknown(),
        }
    }

    fn subscript(
        &mut self,
        base: &Expr,
        kind: SubscriptKind,
        index: &Expr,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        let b = self.expr(base, scope, ctes);
        self.expr(index, scope, ctes);
        match &b.ty {
            Some(GType::Array(e)) => ExprType::known(e.as_deref().cloned()),
            Some(GType::Json) => ExprType::of(GType::Json),
            Some(st @ GType::Struct(fields)) => {
                if let Expr::Literal(Literal::String(s)) = index.unnested() {
                    return ExprType::known(st.field(&s.value).cloned());
                }
                let offset = match kind {
                    SubscriptKind::Plain | SubscriptKind::Offset => 0,
                    SubscriptKind::Ordinal => 1,
                    _ => return ExprType::unknown(),
                };
                match index.unnested() {
                    Expr::Literal(Literal::Int(text))
                        if text.chars().all(|c| c.is_ascii_digit()) =>
                    {
                        let position = text.parse::<i64>().ok().map(|p| p - offset);
                        match position {
                            Some(p) if p >= 0 && (p as usize) < fields.len() => {
                                ExprType::known(fields[p as usize].ty.clone())
                            }
                            _ => ExprType::unknown(),
                        }
                    }
                    _ => ExprType::unknown(),
                }
            }
            _ => ExprType::unknown(),
        }
    }

    fn function(&mut self, f: &Function, scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        let written = f.name.parts().join(".");
        let (name, _safe) = sig::strip_safe(&written);
        if let Some(WindowType::Spec(spec)) = &f.over {
            for p in &spec.partition_by {
                self.expr(p, scope, ctes);
            }
        }
        if let Some(h) = &f.having {
            self.expr(&h.expr, scope, ctes);
        }
        if self.catalog.is_function(&written) || self.catalog.is_function(&name) {
            self.visit_args(f, scope, ctes);
            let t = self
                .catalog
                .function_type(&written)
                .or_else(|| self.catalog.function_type(&name))
                .cloned();
            if t.is_none() {
                self.unknown(
                    format!("function {written}"),
                    "user-defined function with no known return type",
                );
            }
            return ExprType::known(t);
        }
        let has_lambda = f
            .args
            .iter()
            .any(|a| matches!(a, FunctionArg::Expr(Expr::Lambda { .. })));
        if name == "ARRAY_TRANSFORM" || (name == "ARRAY_FILTER" && has_lambda) {
            return self.lambda_call(f, &name, scope, ctes);
        }
        if name == "ARRAY_ZIP" {
            return self.array_zip(f, scope, ctes);
        }
        if sig::ARRAY_LAMBDA_RESULTS.contains(&name.as_str()) && has_lambda {
            return self.array_lambda_call(f, &name, scope, ctes);
        }
        if has_lambda {
            self.visit_args(f, scope, ctes);
            return ExprType::unknown();
        }
        if name == "IF" {
            let args = expr_args(f);
            if args.len() != 3 {
                self.visit_args(f, scope, ctes);
                return ExprType::unknown();
            }
            self.expr(args[0], scope, ctes);
            let results = [
                self.expr(args[1], scope, ctes),
                self.expr(args[2], scope, ctes),
            ];
            return branch_result(&results);
        }
        let part_position = date_part_position(&name);
        let mut ts = Vec::new();
        for (i, arg) in f.args.iter().enumerate() {
            let FunctionArg::Expr(e) = arg else {
                continue;
            };
            if Some(i) == part_position && e.is_date_part_word() {
                ts.push(ExprType::unknown());
                continue;
            }
            let date_part_like = matches!(e, Expr::Identifier(id) if is_date_part(&id.value));
            let before = self.suppress_unknown_names;
            self.suppress_unknown_names |= date_part_like;
            ts.push(self.expr(e, scope, ctes));
            self.suppress_unknown_names = before;
        }
        for o in &f.order_by {
            self.expr(&o.expr, scope, ctes);
        }
        if !sig::is_builtin(&name) {
            self.unknown(
                format!("function {written}"),
                "not a built-in function this typer knows, nor a declared user-defined function",
            );
        }
        sig::call_type(&name, &ts)
    }

    fn visit_args(&mut self, f: &Function, scope: Option<&Scope<'_>>, ctes: &Ctes) {
        for arg in &f.args {
            if let FunctionArg::Expr(e) = arg {
                if !matches!(e, Expr::Lambda { .. }) {
                    self.expr(e, scope, ctes);
                }
            }
        }
    }

    /// ARRAY_TRANSFORM(array, e -> expr) and ARRAY_FILTER(array, e -> cond).
    fn lambda_call(
        &mut self,
        f: &Function,
        name: &str,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        let args = expr_args(f);
        let lambda = match args.as_slice() {
            [_, Expr::Lambda { params, body }] => Some((params, body)),
            _ => None,
        };
        let Some((params, body)) = lambda else {
            self.visit_args(f, scope, ctes);
            return ExprType::unknown();
        };
        let array = self.expr(args[0], scope, ctes);
        let element = match &array.ty {
            Some(GType::Array(Some(e))) => (**e).clone(),
            _ => return ExprType::unknown(),
        };
        if params.is_empty() || params.len() > 2 {
            return ExprType::unknown();
        }
        let mut inner = Scope::new(scope);
        inner.ranges.push(Range::valued(
            Some(&params[0].value),
            ExprType::of(element),
            None,
            RangeKind::Lambda,
        ));
        if params.len() == 2 {
            inner.ranges.push(Range::valued(
                Some(&params[1].value),
                ExprType::of(GType::Int64),
                None,
                RangeKind::Lambda,
            ));
        }
        let mark = self.findings.len();
        let body_t = self.expr(body, Some(&inner), ctes);
        self.findings.truncate(mark);
        if name == "ARRAY_FILTER" {
            return array.plain();
        }
        match body_t.ty {
            Some(t) => ExprType::of(GType::array(t)),
            None => ExprType::unknown(),
        }
    }

    /// ARRAY_FIND / ARRAY_FIND_ALL / ARRAY_OFFSET / ARRAY_OFFSETS / ARRAY_INCLUDES with a lambda.
    fn array_lambda_call(
        &mut self,
        f: &Function,
        name: &str,
        scope: Option<&Scope<'_>>,
        ctes: &Ctes,
    ) -> ExprType {
        let args = expr_args(f);
        if args.is_empty() || matches!(args[0], Expr::Lambda { .. }) {
            self.visit_args(f, scope, ctes);
            return ExprType::unknown();
        }
        let array = self.expr(args[0], scope, ctes);
        for a in &args[1..] {
            if !matches!(a, Expr::Lambda { .. }) {
                self.expr(a, scope, ctes);
            }
        }
        let typed_array = array.lit == Some(LiteralKind::EmptyArray)
            || (array.lit.is_none() && array.ty.as_ref().is_some_and(GType::is_array))
            || array_syntax(args[0]);
        if matches!(name, "ARRAY_OFFSET" | "ARRAY_OFFSETS" | "ARRAY_INCLUDES") && typed_array {
            return match name {
                "ARRAY_OFFSET" => ExprType::of(GType::Int64),
                "ARRAY_OFFSETS" => ExprType::of(GType::array(GType::Int64)),
                _ => ExprType::of(GType::Bool),
            };
        }
        let element = match (&array.ty, array.lit) {
            (Some(GType::Array(Some(e))), None) => (**e).clone(),
            _ => return ExprType::unknown(),
        };
        match name {
            "ARRAY_FIND" => ExprType::of(element),
            "ARRAY_FIND_ALL" => array.plain(),
            "ARRAY_OFFSET" => ExprType::of(GType::Int64),
            "ARRAY_OFFSETS" => ExprType::of(GType::array(GType::Int64)),
            _ => ExprType::of(GType::Bool),
        }
    }

    /// ARRAY_ZIP(a1 [AS n1], a2 [AS n2], .. [, transformation => lambda] [, mode => 'PAD']).
    fn array_zip(&mut self, f: &Function, scope: Option<&Scope<'_>>, ctes: &Ctes) -> ExprType {
        let mut arrays: Vec<&Expr> = Vec::new();
        let mut lambda: Option<(&Vec<Ident>, &Expr)> = None;
        for arg in expr_args(f) {
            match arg {
                Expr::NamedArg { name, value } => {
                    if name.value.eq_ignore_ascii_case("mode") {
                        self.expr(value, scope, ctes);
                        continue;
                    }
                    match (
                        name.value.to_ascii_lowercase().as_str(),
                        value.as_ref(),
                        lambda,
                    ) {
                        ("transformation", Expr::Lambda { params, body }, None) => {
                            lambda = Some((params, &**body))
                        }
                        _ => return ExprType::unknown(),
                    }
                }
                Expr::Lambda { params, body } => {
                    if lambda.is_some() {
                        return ExprType::unknown();
                    }
                    lambda = Some((params, &**body));
                }
                other => {
                    if lambda.is_some() {
                        return ExprType::unknown();
                    }
                    arrays.push(other);
                }
            }
        }
        if arrays.len() < 2 {
            return ExprType::unknown();
        }
        let mut elements = Vec::new();
        for a in arrays {
            let mut t = self.expr(a, scope, ctes);
            if t.is_null_literal() {
                t = ExprType::of(GType::array(GType::Int64));
            }
            match (&t.ty, t.lit) {
                (Some(GType::Array(Some(e))), None | Some(LiteralKind::EmptyArray)) => {
                    if matches!(
                        a,
                        Expr::Identifier(_)
                            | Expr::CompoundIdentifier(_)
                            | Expr::FieldAccess { .. }
                    ) {
                        return ExprType::unknown(); // a path may lend its name to the field
                    }
                    elements.push((**e).clone());
                }
                _ => return ExprType::unknown(),
            }
        }
        let Some((params, body)) = lambda else {
            return ExprType::of(GType::array(GType::Struct(
                elements.into_iter().map(GField::anonymous).collect(),
            )));
        };
        if params.len() != elements.len() {
            return ExprType::unknown();
        }
        let mut inner = Scope::new(scope);
        for (p, e) in params.iter().zip(elements) {
            inner.ranges.push(Range::valued(
                Some(&p.value),
                ExprType::of(e),
                None,
                RangeKind::Lambda,
            ));
        }
        let mark = self.findings.len();
        let t = self.expr(body, Some(&inner), ctes);
        self.findings.truncate(mark);
        match (&t.ty, t.is_null_literal()) {
            (Some(ty), false) => ExprType::of(GType::array(ty.clone())),
            _ => ExprType::unknown(),
        }
    }

    // ------------------------------------------------------------------ pipe syntax

    fn pipe_query(&mut self, q: &Query, outer: Option<&Scope<'_>>, ctes: &Ctes) -> Rel {
        let mark = self.findings.len();
        let mut state = self.pipe_head(q, outer, ctes);
        for op in &q.pipes {
            state = self.apply_pipe(op, state, outer, ctes);
        }
        // a name this module could not resolve in a pipe query is an unknown type, not a certain error
        self.findings.truncate(mark);
        match state.as_ref().and_then(pipe_star) {
            Some(cols) => Rel::of(cols.iter().map(Col::plain).collect()),
            None => Rel::unknown(),
        }
    }

    /// The relation of the first query of a chain.
    fn pipe_head<'s>(
        &mut self,
        q: &Query,
        outer: Option<&'s Scope<'s>>,
        ctes: &Ctes,
    ) -> Option<Scope<'s>> {
        if let SetExpr::From(items) = &q.body {
            let mut scope = self.scope_of_from(items, outer, ctes);
            if has_outer_join(items) {
                weaken(&mut scope);
            }
            return (!clash(&scope)).then_some(scope);
        }
        let rel = self.set_expr(&q.body, outer, ctes);
        if rel.as_struct {
            return None;
        }
        let columns = rel.columns?;
        if let Some(v) = rel.value {
            let mut scope = Scope::new(outer);
            let range = Range::valued(None, v.plain(), None, RangeKind::Derived);
            scope.star = range.star_columns();
            scope.ranges = vec![range];
            return Some(scope);
        }
        Some(flat(columns, outer))
    }

    fn apply_pipe<'s>(
        &mut self,
        op: &PipeOperator,
        state: Option<Scope<'s>>,
        outer: Option<&'s Scope<'s>>,
        ctes: &Ctes,
    ) -> Option<Scope<'s>> {
        let state = state?;
        match op {
            PipeOperator::Where(e) => {
                self.expr(e, Some(&state), ctes);
                return Some(state);
            }
            PipeOperator::Assert { condition, payload } => {
                self.expr(condition, Some(&state), ctes);
                for p in payload {
                    self.expr(p, Some(&state), ctes);
                }
                return Some(state);
            }
            PipeOperator::OrderBy(_) | PipeOperator::Limit(_) | PipeOperator::TableSample(_) => {
                return Some(state)
            }
            _ => {}
        }
        if clash(&state) {
            return None;
        }
        let new = match op {
            PipeOperator::Select {
                select_as, items, ..
            } => {
                if select_as.is_some() {
                    None
                } else {
                    self.pipe_items(items, &state, ctes).map(|c| flat(c, outer))
                }
            }
            PipeOperator::Extend(items) | PipeOperator::Window(items) => {
                let base = pipe_star(&state);
                let added = self.pipe_items(items, &state, ctes);
                match (base, added) {
                    (Some(mut base), Some(added)) => {
                        base.extend(added);
                        Some(flat(base, outer))
                    }
                    _ => None,
                }
            }
            PipeOperator::Set(assignments) => self.pipe_set(assignments, &state, outer, ctes),
            PipeOperator::Drop(names) => pipe_drop(names, &state, outer),
            PipeOperator::Rename(pairs) => pipe_rename(pairs, &state, outer),
            PipeOperator::As(alias) => pipe_as(alias, &state, outer),
            PipeOperator::Distinct => pipe_columns(&state).map(|c| flat(c, outer)),
            PipeOperator::Aggregate {
                items, group_by, ..
            } => self.pipe_aggregate(items, group_by, &state, outer, ctes),
            PipeOperator::Join(join) => {
                let mut scope = state.clone();
                self.add_item(&join.relation, &mut scope, outer, ctes, Some(join));
                if let JoinConstraint::On(e) = &join.constraint {
                    self.expr(e, Some(&scope), ctes);
                }
                if matches!(join.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full) {
                    weaken(&mut scope);
                }
                (!clash(&scope)).then_some(scope)
            }
            PipeOperator::SetOperation {
                mode,
                corresponding,
                queries,
                ..
            } => {
                let columns = pipe_columns(&state);
                match columns {
                    None => None,
                    Some(columns) => {
                        let mut rels = vec![Rel::of(columns)];
                        for q in queries {
                            rels.push(self.query(q, outer, ctes));
                        }
                        let rel = self.combine_sets(set_mode(mode, corresponding), rels);
                        match (rel.columns, rel.value) {
                            (Some(cols), None) => Some(flat(cols, outer)),
                            _ => None,
                        }
                    }
                }
            }
            PipeOperator::Call { function, .. } => {
                for arg in &function.args {
                    if let FunctionArg::Expr(e) = arg {
                        self.expr(e, Some(&state), ctes);
                    }
                }
                let fname = function.name.parts().join(".");
                match self.catalog.table_function_columns(&fname) {
                    Some(cols) => Some(flat(
                        cols.iter()
                            .map(|c| Col::new(c.name.clone(), ExprType::known(c.ty.clone())))
                            .collect(),
                        outer,
                    )),
                    None => {
                        self.unknown(
                            format!("table function {fname}"),
                            "its result schema is not in the catalog",
                        );
                        None
                    }
                }
            }
            PipeOperator::Pivot {
                aggregates,
                value_column,
                values,
                ..
            } => pipe_columns(&state).and_then(|columns| {
                let base = Range::new(None, Some(columns), RangeKind::Derived);
                self.pivot(&base, aggregates, value_column, values, outer, ctes)
                    .map(|c| flat(c, outer))
            }),
            PipeOperator::Unpivot {
                value_columns,
                name_column,
                columns,
                ..
            } => pipe_columns(&state).and_then(|base_cols| {
                let base = Range::new(None, Some(base_cols), RangeKind::Derived);
                unpivot(&base, value_columns, name_column, columns).map(|c| flat(c, outer))
            }),
            PipeOperator::MatchRecognize { spec, .. } => pipe_columns(&state).and_then(|columns| {
                let taken: Vec<String> = range_names(&state).into_iter().collect();
                let base = Range::new(None, Some(columns), RangeKind::Derived);
                self.match_recognize(&base, &taken, spec, outer, ctes)
                    .map(|c| flat(c, outer))
            }),
            PipeOperator::Align { spec, .. } => pipe_columns(&state).and_then(|columns| {
                let base = Range::new(None, Some(columns), RangeKind::Derived);
                self.align(&base, spec, outer, ctes).map(|c| flat(c, outer))
            }),
            PipeOperator::Where(_)
            | PipeOperator::Assert { .. }
            | PipeOperator::OrderBy(_)
            | PipeOperator::Limit(_)
            | PipeOperator::TableSample(_) => Some(state.clone()),
        };
        new.map(|mut after| {
            let mut dropped = state.dropped.clone();
            let kept = range_names(&after);
            dropped.extend(
                range_names(&state)
                    .into_iter()
                    .filter(|n| !kept.contains(n)),
            );
            after.dropped.extend(dropped);
            after
        })
    }

    fn pipe_items(
        &mut self,
        items: &[SelectItem],
        state: &Scope<'_>,
        ctes: &Ctes,
    ) -> Option<Vec<Col>> {
        let mut out = Vec::new();
        for item in items {
            out.extend(self.select_item(item, state, ctes)?);
        }
        Some(out)
    }

    fn pipe_set<'s>(
        &mut self,
        assignments: &[Assignment],
        state: &Scope<'_>,
        outer: Option<&'s Scope<'s>>,
        ctes: &Ctes,
    ) -> Option<Scope<'s>> {
        let base = pipe_columns(state)?;
        let mut seen = HashSet::new();
        let mut columns = base.clone();
        for a in assignments {
            let [target] = a.target.as_slice() else {
                return None;
            };
            if !seen.insert(target.value.to_lowercase()) {
                return None;
            }
            let position = unique_position(&base, &target.value)?;
            let t = self.expr(&a.value, Some(state), ctes);
            columns[position] = Col::new(base[position].name.clone(), t);
        }
        if seen.is_empty() {
            return None;
        }
        Some(flat(columns, outer))
    }

    fn pipe_aggregate<'s>(
        &mut self,
        items: &[PipeExprItem],
        group_by: &[PipeExprItem],
        state: &Scope<'_>,
        outer: Option<&'s Scope<'s>>,
        ctes: &Ctes,
    ) -> Option<Scope<'s>> {
        let mut columns = Vec::new();
        for item in group_by {
            match &item.expr {
                Expr::Literal(Literal::Int(_)) => return None, // GROUP BY 1: not settled here
                Expr::Function(f)
                    if matches!(
                        f.upper_name().as_str(),
                        "ROLLUP" | "CUBE" | "GROUPING" | "GROUPING SETS"
                    ) =>
                {
                    return None
                }
                _ => {}
            }
            columns.push(self.pipe_item(item, state, ctes));
        }
        for item in items {
            columns.push(self.pipe_item(item, state, ctes));
        }
        if columns.is_empty() {
            return None;
        }
        Some(flat(columns, outer))
    }

    fn pipe_item(&mut self, item: &PipeExprItem, state: &Scope<'_>, ctes: &Ctes) -> Col {
        let t = self.expr(&item.expr, Some(state), ctes);
        let name = item
            .alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| item.expr.implicit_name());
        let required = required(&item.expr, &t, state);
        Col { name, t, required }
    }
}

// ============================================================================ helpers

enum Visible {
    Range,
    Column,
    Other,
}

/// What a name is where it is first found, looking outward through the enclosing scopes.
fn visible(scope: &Scope<'_>, name: &str) -> Visible {
    let mut s = Some(scope);
    while let Some(current) = s {
        match current.lookup(name) {
            Found::None => s = current.parent,
            Found::Range(_) => return Visible::Range,
            Found::Column(_) => return Visible::Column,
            _ => return Visible::Other,
        }
    }
    Visible::Other
}

fn rel_range(rel: Rel, alias: Option<&str>, kind: RangeKind) -> Range {
    if let Some(v) = &rel.value {
        return Range::valued(alias, v.plain(), alias.map(str::to_string), kind);
    }
    let columns = rel
        .columns
        .map(|cols| cols.iter().map(Col::plain).collect());
    Range::new(alias, columns, kind)
}

fn struct_cols(fields: &[GField]) -> Vec<Col> {
    fields
        .iter()
        .map(|f| Col::new(f.name.clone(), ExprType::known(f.ty.clone())))
        .collect()
}

fn unique(
    ranges: &[Range],
    merged: &IndexMap<String, Col>,
    key: &str,
    spelling: &str,
) -> Option<Col> {
    if let Some(c) = merged.get(key) {
        return Some(c.clone());
    }
    let mut found = Vec::new();
    for r in ranges {
        let cols = r.addressable()?;
        found.extend(cols.iter().filter(|c| c.named(key)).cloned());
        if let Some(v) = &r.value {
            let own = v.ty.as_ref().is_some_and(|t| !t.is_struct());
            if own && r.display.as_deref() == Some(spelling) {
                // UNNEST(arr) AS a: the column is named a, like the range
                found.push(Col::new(r.display.clone(), v.clone()));
            }
        }
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}

fn unique_position(columns: &[Col], name: &str) -> Option<usize> {
    let found: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.named(name))
        .map(|(i, _)| i)
        .collect();
    (found.len() == 1).then(|| found[0])
}

fn is_path(e: &Expr) -> bool {
    match e {
        Expr::FieldAccess { .. } | Expr::Subscript { .. } | Expr::CompoundIdentifier(_) => true,
        Expr::Nested(inner) => is_path(inner),
        _ => false,
    }
}

/// Apply field and subscript steps to `base` as an array path. A field read on an ARRAY applies to
/// each element from then on, and the value is an ARRAY of what the steps give.
fn flatten_steps(base: &ExprType, steps: &[Step<'_>]) -> ExprType {
    let mut current = base.ty.clone();
    let mut mapped = false;
    for step in steps {
        let Some(cur) = current.clone() else {
            return ExprType::unknown();
        };
        match step {
            Step::Index(kind, _) => {
                if cur == GType::Json {
                    continue;
                }
                let subscript = !matches!(kind, SubscriptKind::Plain);
                match cur {
                    GType::Array(e) if subscript => current = e.map(|e| *e),
                    _ => return ExprType::unknown(),
                }
            }
            Step::Field(name) => {
                let mut cur = cur;
                if let GType::Array(e) = &cur {
                    mapped = true;
                    match e.as_deref() {
                        None | Some(GType::Array(_)) => return ExprType::unknown(),
                        Some(inner) => cur = inner.clone(),
                    }
                }
                match &cur {
                    GType::Json => {
                        current = Some(GType::Json);
                        continue;
                    }
                    GType::Struct(_) => current = cur.field(name).cloned(),
                    _ => return ExprType::unknown(),
                }
            }
        }
    }
    let Some(current) = current else {
        return ExprType::unknown();
    };
    if !mapped {
        return ExprType::of(current);
    }
    match current {
        GType::Array(e) => match e {
            Some(inner) if !inner.is_array() => ExprType::of(GType::array(*inner)),
            _ => ExprType::unknown(),
        },
        other => ExprType::of(GType::array(other)),
    }
}

fn single_value(rel: &Rel) -> ExprType {
    let Some(columns) = &rel.columns else {
        return ExprType::unknown();
    };
    if let Some(v) = &rel.value {
        return v.plain();
    }
    if rel.as_struct {
        if columns.iter().any(|c| c.t.ty.is_none()) {
            return ExprType::unknown();
        }
        return ExprType::of(GType::Struct(
            columns
                .iter()
                .map(|c| GField::maybe(c.name.clone(), c.t.ty.clone()))
                .collect(),
        ));
    }
    if columns.len() != 1 {
        return ExprType::unknown();
    }
    columns[0].t.plain()
}

fn branch_result(results: &[ExprType]) -> ExprType {
    match supertype(results) {
        None => ExprType::unknown(),
        Some(r) if r.is_null_literal() => ExprType::of(GType::Int64),
        Some(r) => r.plain(),
    }
}

fn is_bool_literal(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Bool(_)))
}

fn required(e: &Expr, t: &ExprType, scope: &Scope<'_>) -> Option<bool> {
    match e.unnested() {
        Expr::Identifier(name) => scope.column_required(&[&name.value]),
        Expr::CompoundIdentifier(parts) => {
            let parts: Vec<&str> = parts.iter().map(|p| p.value.as_str()).collect();
            scope.column_required(&parts)
        }
        Expr::Literal(Literal::Null) => None,
        Expr::Literal(_) if !t.is_null_literal() => Some(true),
        Expr::Function(f)
            if matches!(f.upper_name().as_str(), "COUNT" | "COUNTIF" | "COUNT_IF")
                && f.over.is_none() =>
        {
            Some(true)
        }
        _ => None,
    }
}

/// The plain expression arguments of a call.
pub(crate) fn expr_args(f: &Function) -> Vec<&Expr> {
    f.args
        .iter()
        .filter_map(|a| match a {
            FunctionArg::Expr(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn array_syntax(e: &Expr) -> bool {
    match e {
        Expr::Nested(inner) => array_syntax(inner),
        Expr::Array { .. } => true,
        Expr::Cast { data_type, .. } => matches!(data_type, DataType::Array(_)),
        _ => false,
    }
}

fn references(q: &Query, name: &str) -> bool {
    q.referenced_tables()
        .iter()
        .any(|t| t.project.is_none() && t.dataset.is_none() && t.name.eq_ignore_ascii_case(name))
}

fn set_mode(mode: &Option<SetOpMode>, corresponding: &Option<Corresponding>) -> SetMode {
    let on = |cols: &[Ident]| -> Option<Vec<String>> {
        (!cols.is_empty()).then(|| cols.iter().map(|c| c.value.clone()).collect())
    };
    match corresponding {
        None => match mode {
            None => SetMode::Positional,
            Some(_) => SetMode::Unknown,
        },
        Some(Corresponding::ByName(cols)) => {
            let kind = match mode {
                None => "strict",
                Some(SetOpMode::Full) => "full",
                Some(SetOpMode::Left) => "left",
                Some(SetOpMode::Inner) => "inner",
            };
            SetMode::ByName(kind, on(cols))
        }
        Some(Corresponding::Corresponding { strict, by }) => {
            let kind = match (strict, mode) {
                (true, None) => "strict",
                (true, Some(_)) => return SetMode::Unknown,
                (false, None) | (false, Some(SetOpMode::Inner)) => "inner",
                (false, Some(SetOpMode::Full)) => "full",
                (false, Some(SetOpMode::Left)) => "left",
            };
            SetMode::ByName(kind, on(by))
        }
    }
}

/// The inputs of one n-ary set operation: directly nested operations of the same kind and mode.
fn set_leaves(body: &SetExpr) -> Vec<&SetExpr> {
    let SetExpr::SetOperation {
        op,
        quantifier,
        mode,
        corresponding,
        left,
        right,
    } = body
    else {
        return vec![body];
    };
    let mut out = Vec::new();
    for child in [left.as_ref(), right.as_ref()] {
        let same = matches!(child, SetExpr::SetOperation { op: o, quantifier: q, mode: m, corresponding: c, .. }
            if o == op && q == quantifier && m == mode && c == corresponding);
        if same {
            out.extend(set_leaves(child));
        } else {
            out.push(child);
        }
    }
    out
}

fn is_column(e: &Expr) -> bool {
    matches!(
        e.unnested(),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_)
    )
}

fn has_grouping_sets(s: &Select) -> bool {
    matches!(&s.group_by, Some(GroupBy::Items(items))
        if items.iter().any(|i| !matches!(i, GroupByItem::Expr(_))))
}

fn has_outer_join(from: &[TableWithJoins]) -> bool {
    fn twj(t: &TableWithJoins) -> bool {
        t.joins
            .iter()
            .any(|j| matches!(j.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full))
            || t.joins.iter().any(|j| factor(&j.relation))
            || factor(&t.relation)
    }
    fn factor(f: &TableFactor) -> bool {
        matches!(f, TableFactor::NestedJoin { table, .. } if twj(table))
    }
    from.iter().any(twj)
}

/// Outer joins may make any column NULL: forget what was known about NULLs.
fn weaken(scope: &mut Scope<'_>) {
    for r in &mut scope.ranges {
        if let Some(cols) = r.columns.as_mut() {
            for c in cols {
                c.required = None;
            }
        }
    }
    if let Some(star) = scope.star.as_mut() {
        for c in star {
            c.required = None;
        }
    }
    for c in scope.merged.values_mut() {
        c.required = None;
    }
}

/// The column references inside an expression, as name parts; `None` when it holds a subquery.
fn column_refs(e: &Expr) -> Option<Vec<Vec<String>>> {
    struct Refs {
        out: Vec<Vec<String>>,
        query: bool,
    }
    impl Visitor for Refs {
        fn visit_expr(&mut self, expr: &Expr) {
            match expr {
                Expr::Identifier(i) => self.out.push(vec![i.value.clone()]),
                Expr::CompoundIdentifier(parts) => self
                    .out
                    .push(parts.iter().map(|p| p.value.clone()).collect()),
                Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::InSubquery { .. }
                | Expr::ArraySubquery(_) => self.query = true,
                _ => {}
            }
        }
    }
    let mut refs = Refs {
        out: Vec::new(),
        query: false,
    };
    walk_expr(e, &mut refs);
    (!refs.query).then_some(refs.out)
}

/// The column name PIVOT gives one IN value.
fn pivot_value_name(value: &ExprWithAlias, source: Option<&GType>) -> Option<String> {
    if let Some(alias) = &value.alias {
        return Some(alias.value.clone());
    }
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    match value.expr.unnested() {
        Expr::Literal(Literal::Null) => return Some("NULL".into()),
        _ if source.is_none() => return None,
        _ => {}
    }
    let source = source?;
    let integer = matches!(source, GType::Int64 | GType::Numeric | GType::BigNumeric);
    match value.expr.unnested() {
        Expr::Literal(Literal::Int(text)) if integer && digits(text) => Some(format!("_{text}")),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } if integer => match expr.unnested() {
            Expr::Literal(Literal::Int(text)) if digits(text) => Some(format!("minus_{text}")),
            _ => None,
        },
        Expr::Literal(Literal::String(s)) if *source == GType::String => Some(s.value.clone()),
        Expr::Literal(Literal::Bool(b)) if *source == GType::Bool => {
            Some(if *b { "TRUE" } else { "FALSE" }.to_string())
        }
        _ => None,
    }
}

/// UNPIVOT: the input columns not unpivoted, the value columns (typed as the first column set when
/// the sets have equal types) and the name column (STRING, or INT64 for integer labels).
/// A `MEASURES` expression with what `MATCH_RECOGNIZE` adds written as plain expressions of the same type:
/// pattern-variable qualifiers dropped (`up.a` is `a`), `MATCH_NUMBER()` and `MATCH_ROW_NUMBER()` as INT64,
/// `CLASSIFIER()` as STRING, and `FIRST(e)` / `LAST(e)` as `e`.
fn match_measure(measure: &Expr, variables: &[String]) -> Expr {
    let mut e = measure.clone();
    walk_expr_mut(&mut e, false, &mut |x: &mut Expr| {
        let replacement = match x {
            Expr::CompoundIdentifier(parts)
                if parts.len() >= 2 && variables.contains(&parts[0].value.to_lowercase()) =>
            {
                let rest = parts[1..].to_vec();
                Some(if rest.len() == 1 {
                    Expr::Identifier(rest[0].clone())
                } else {
                    Expr::CompoundIdentifier(rest)
                })
            }
            Expr::Function(f) if f.over.is_none() && f.name.0.len() == 1 => {
                let name = f.name.0[0].value.to_ascii_uppercase();
                let typed_null = |t: DataType| Expr::Cast {
                    expr: Box::new(Expr::Literal(Literal::Null)),
                    data_type: t,
                    safe: false,
                    format: None,
                    time_zone: None,
                };
                match (name.as_str(), f.args.as_slice()) {
                    ("MATCH_NUMBER" | "MATCH_ROW_NUMBER", []) => Some(typed_null(DataType::Int64)),
                    ("CLASSIFIER", []) => Some(typed_null(DataType::String(None))),
                    ("FIRST" | "LAST", [FunctionArg::Expr(inner)]) => Some(inner.clone()),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(r) = replacement {
            *x = r;
        }
    });
    e
}

fn unpivot(
    base: &Range,
    value_columns: &[Ident],
    name_column: &Ident,
    sets_in: &[UnpivotColumns],
) -> Option<Vec<Col>> {
    let base_cols = base.columns.as_ref()?;
    if value_columns.is_empty() {
        return None;
    }
    let mut by_name: HashMap<String, Option<&Col>> = HashMap::new();
    for c in base_cols {
        let Some(n) = &c.name else { continue };
        let key = n.to_lowercase();
        let dup = by_name.contains_key(&key);
        by_name.insert(key, if dup { None } else { Some(c) });
    }
    let mut sets: Vec<Vec<&Col>> = Vec::new();
    let mut labels = BTreeSet::new();
    for entry in sets_in {
        if entry.columns.len() != value_columns.len() {
            return None;
        }
        let cols: Option<Vec<&Col>> = entry
            .columns
            .iter()
            .map(|m| by_name.get(&m.value.to_lowercase()).copied().flatten())
            .collect();
        sets.push(cols?);
        labels.insert(match &entry.alias {
            None => "string",
            Some(Expr::Literal(Literal::String(_))) => "string",
            Some(Expr::Literal(Literal::Int(t))) if t.chars().all(|c| c.is_ascii_digit()) => "int",
            Some(_) => "other",
        });
    }
    if sets.is_empty() || labels.len() != 1 || labels.contains("other") {
        return None;
    }
    let used: HashSet<String> = sets
        .iter()
        .flatten()
        .filter_map(|c| c.name.as_ref().map(|n| n.to_lowercase()))
        .collect();
    let mut columns: Vec<Col> = base_cols
        .iter()
        .filter(|c| {
            !c.name
                .as_ref()
                .is_some_and(|n| used.contains(&n.to_lowercase()))
        })
        .map(Col::plain)
        .collect();
    for (position, target) in value_columns.iter().enumerate() {
        let types: Vec<Option<&GType>> = sets.iter().map(|s| s[position].t.ty.as_ref()).collect();
        let first = types[0];
        let same = first.is_some_and(|f| types.iter().all(|t| t.is_some_and(|t| equivalent(t, f))));
        columns.push(Col::new(
            Some(target.value.clone()),
            if same {
                ExprType::known(first.cloned())
            } else {
                ExprType::unknown()
            },
        ));
    }
    let label_type = if labels.contains("string") {
        GType::String
    } else {
        GType::Int64
    };
    columns.push(Col {
        name: Some(name_column.value.clone()),
        t: ExprType::of(label_type),
        required: Some(true),
    });
    Some(columns)
}

// ------------------------------------------------------------------ pipe helpers

/// The relation of `columns` alone: no range variable, every type a plain column type.
fn flat<'s>(columns: Vec<Col>, outer: Option<&'s Scope<'s>>) -> Scope<'s> {
    let plain: Vec<Col> = columns.iter().map(Col::plain).collect();
    let mut scope = Scope::new(outer);
    scope.ranges = vec![Range::new(None, Some(plain.clone()), RangeKind::Derived)];
    scope.star = Some(plain);
    scope
}

/// The columns `SELECT *` gives; a value table gives them only when it is an UNNEST.
fn pipe_star(scope: &Scope<'_>) -> Option<Vec<Col>> {
    let star = scope.star.as_ref()?;
    if scope
        .ranges
        .iter()
        .any(|r| r.value.is_some() && !matches!(r.kind, RangeKind::Unnest | RangeKind::Offset))
    {
        return None;
    }
    Some(star.clone())
}

/// The columns `SELECT *` gives; `None` when unknown or when the relation is a value table.
fn pipe_columns(scope: &Scope<'_>) -> Option<Vec<Col>> {
    if scope.ranges.iter().any(|r| r.value.is_some()) {
        return None;
    }
    scope.star.clone()
}

fn range_names(scope: &Scope<'_>) -> HashSet<String> {
    scope
        .ranges
        .iter()
        .filter_map(|r| {
            let name = r.name.clone()?;
            let own = r
                .value
                .as_ref()
                .is_some_and(|v| !v.ty.as_ref().is_some_and(GType::is_struct));
            (!own).then_some(name)
        })
        .collect()
}

/// Whether a range variable (or one an earlier operator dropped) has the name of a column.
fn clash(scope: &Scope<'_>) -> bool {
    let mut names = range_names(scope);
    names.extend(scope.dropped.iter().cloned());
    if names.is_empty() {
        return false;
    }
    let hit = |c: &Col| {
        c.name
            .as_ref()
            .is_some_and(|n| names.contains(&n.to_lowercase()))
    };
    if scope.star.iter().flatten().any(hit) {
        return true;
    }
    scope
        .ranges
        .iter()
        .any(|r| r.addressable().is_some_and(|cols| cols.iter().any(hit)))
}

fn pipe_drop<'s>(
    names: &[Ident],
    state: &Scope<'_>,
    outer: Option<&'s Scope<'s>>,
) -> Option<Scope<'s>> {
    let base = pipe_columns(state)?;
    let lower: HashSet<String> = names.iter().map(|n| n.value.to_lowercase()).collect();
    if names.is_empty() || lower.len() != names.len() {
        return None;
    }
    let positions: Option<Vec<usize>> = names
        .iter()
        .map(|n| unique_position(&base, &n.value))
        .collect();
    let positions = positions?;
    Some(flat(
        base.into_iter()
            .enumerate()
            .filter(|(i, _)| !positions.contains(i))
            .map(|(_, c)| c)
            .collect(),
        outer,
    ))
}

fn pipe_rename<'s>(
    pairs: &[(Ident, Ident)],
    state: &Scope<'_>,
    outer: Option<&'s Scope<'s>>,
) -> Option<Scope<'s>> {
    let base = pipe_columns(state)?;
    let lower: HashSet<String> = pairs.iter().map(|(a, _)| a.value.to_lowercase()).collect();
    if pairs.is_empty() || lower.len() != pairs.len() {
        return None;
    }
    let mut columns = base.clone();
    for (old, new) in pairs {
        let p = unique_position(&base, &old.value)?;
        columns[p] = Col {
            name: Some(new.value.clone()),
            t: base[p].t.clone(),
            required: base[p].required,
        };
    }
    Some(flat(columns, outer))
}

fn pipe_as<'s>(
    alias: &Ident,
    state: &Scope<'_>,
    outer: Option<&'s Scope<'s>>,
) -> Option<Scope<'s>> {
    let columns = pipe_columns(state)?;
    if columns.iter().any(|c| c.named(&alias.value)) {
        return None;
    }
    let plain: Vec<Col> = columns.iter().map(Col::plain).collect();
    let mut scope = Scope::new(outer);
    scope.ranges = vec![Range::new(
        Some(&alias.value),
        Some(plain.clone()),
        RangeKind::Derived,
    )];
    scope.star = Some(plain);
    Some(scope)
}
