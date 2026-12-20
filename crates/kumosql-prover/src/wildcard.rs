//! Expand `SELECT *`, `t.*` and `* EXCEPT/REPLACE` into explicit columns, in the order a source
//! declares them.
//!
//! The expansion itself is generic: [`expand_select_wildcards`] asks a caller-supplied lookup for
//! the columns of the source a wildcard ranges over, then writes them out (minus the `EXCEPT`
//! columns, each `REPLACE` expression under its column's name). The lookup decides what a source
//! is: a declared table ([`declared_table_columns`]), a CTE, or a derived table whose output
//! columns are known. Nothing is guessed: a wildcard whose source columns are not known, or whose
//! `EXCEPT`/`REPLACE` names a column the source lacks, is a [`WildcardError`] with its own typed
//! reason. The messages name tables, CTEs, aliases and columns at most; they never echo SQL.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;

use crate::schema::{ProverSchema, TableSchema};
use crate::verdict_reason::VerdictReason;

/// A wildcard that cannot be expanded: the detail in words and the typed reason it carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WildcardError {
    /// What is missing or unsupported, in words. Names no SQL.
    pub text: String,
    /// The same, typed (`missing_schema`, `unsupported_syntax`, `invalid_request`).
    pub reason: Box<VerdictReason>,
}

impl WildcardError {
    fn new(text: String, reason: VerdictReason) -> Self {
        WildcardError {
            text,
            reason: Box::new(reason),
        }
    }

    /// A construct that is not expanded (`unsupported_syntax`).
    pub fn unsupported(scope: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self::new(
            detail.clone(),
            VerdictReason::unsupported_syntax(scope, detail),
        )
    }

    /// An input that cannot be expanded as given (`invalid_request`).
    pub fn invalid(scope: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self::new(
            detail.clone(),
            VerdictReason::invalid_request(scope, detail),
        )
    }

    /// A table, CTE or column that nothing declares (`missing_schema`).
    pub fn missing_schema(scope: &str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self::new(detail.clone(), VerdictReason::missing_schema(scope, detail))
    }

    /// The same error one level up: `context` is prefixed to the detail, the typed code is kept.
    pub fn because_of(&self, scope: &str, context: &str) -> Self {
        let detail = format!("{context}: {}", self.text);
        let mut reason = (*self.reason).clone();
        reason.location.scope = scope.to_string();
        reason.resolution.detail = detail.clone();
        WildcardError {
            text: detail,
            reason: Box::new(reason),
        }
    }
}

/// What kind of source a wildcard ranges over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// A table the schema declares.
    Table,
    /// A CTE of the enclosing `WITH`.
    Cte,
    /// A derived table (a subquery in `FROM`).
    Subquery,
}

impl SourceKind {
    fn noun(self) -> &'static str {
        match self {
            SourceKind::Table => "table",
            SourceKind::Cte => "CTE",
            SourceKind::Subquery => "subquery",
        }
    }

    /// Who declares the columns, for messages about a column the source lacks.
    fn declarer(self) -> &'static str {
        match self {
            SourceKind::Table => "the schema does not declare",
            SourceKind::Cte | SourceKind::Subquery => "its SELECT does not output",
        }
    }
}

/// The columns a wildcard ranges over: the source's name for messages, its columns in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceColumns {
    pub kind: SourceKind,
    /// The table name, CTE name or subquery alias, for messages.
    pub label: String,
    pub columns: Vec<String>,
}

impl SourceColumns {
    /// The scope a typed reason about this source is reported under.
    pub fn scope(&self) -> String {
        wildcard_scope(self.kind, &self.label)
    }
}

/// The scope of a typed reason about a wildcard over `label`.
pub fn wildcard_scope(kind: SourceKind, label: &str) -> String {
    format!("wildcard over {} {label}", kind.noun())
}

/// The lookup [`expand_select_wildcards`] calls with a FROM source (its position among the
/// select's sources, `FROM` items and joined relations in order, and the source itself).
pub type SourceLookup<'a> =
    dyn Fn(usize, &TableFactor) -> Result<SourceColumns, WildcardError> + 'a;

/// The sources of a select in the order [`SourceLookup`] numbers them: each `FROM` item's
/// relation followed by the relations it joins.
pub fn from_sources(select: &Select) -> Vec<&TableFactor> {
    select
        .from
        .iter()
        .flat_map(|item| {
            std::iter::once(&item.relation).chain(item.joins.iter().map(|j| &j.relation))
        })
        .collect()
}

fn lookup_table<'a>(schema: &'a ProverSchema, name: &ObjectName) -> Option<&'a TableSchema> {
    let dotted = name.dotted();
    let base = name.base_name();
    schema
        .tables
        .get(&dotted)
        .or_else(|| schema.tables.get(&dotted.to_lowercase()))
        .or_else(|| schema.tables.get(&base))
        .or_else(|| schema.tables.get(&base.to_lowercase()))
}

/// The declared columns of table `name`, in schema order, or why they are not known.
pub fn declared_table_columns(
    schema: Option<&ProverSchema>,
    name: &ObjectName,
) -> Result<SourceColumns, WildcardError> {
    let table = name.dotted();
    let scope = wildcard_scope(SourceKind::Table, &table);
    let Some(schema) = schema else {
        return Err(WildcardError::missing_schema(
            &scope,
            format!("cannot expand a wildcard over table '{table}' without schema metadata; supply a schema that declares its columns"),
        ));
    };
    let columns = match lookup_table(schema, name) {
        Some(declared) if !declared.columns.is_empty() => declared.columns.clone(),
        Some(_) => {
            return Err(WildcardError::missing_schema(
                &scope,
                format!("the schema declares no columns for table '{table}'"),
            ))
        }
        None => {
            return Err(WildcardError::missing_schema(
                &scope,
                format!("the schema does not declare table '{table}'"),
            ))
        }
    };
    Ok(SourceColumns {
        kind: SourceKind::Table,
        label: table,
        columns,
    })
}

/// The name a select item gives its output column: its alias, or the column it reads. `None` for
/// an expression with no name.
pub fn item_output_name(item: &SelectItem) -> Option<String> {
    match item {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => Some(alias.value.clone()),
        SelectItem::Expr {
            expr: Expr::Identifier(i),
            ..
        } => Some(i.value.clone()),
        SelectItem::Expr {
            expr: Expr::CompoundIdentifier(parts),
            ..
        } => parts.last().map(|i| i.value.clone()),
        _ => None,
    }
}

/// The output columns of a select with no wildcard left, or why they are not known.
pub fn select_output_columns(select: &Select, scope: &str) -> Result<Vec<String>, WildcardError> {
    if select.select_as.is_some() {
        return Err(WildcardError::unsupported(
            scope,
            "SELECT AS STRUCT or AS VALUE has no column list",
        ));
    }
    let mut names: Vec<String> = Vec::with_capacity(select.projection.len());
    for (i, item) in select.projection.iter().enumerate() {
        if item.is_star() {
            return Err(WildcardError::missing_schema(
                scope,
                "its SELECT still has a wildcard whose columns are not known",
            ));
        }
        match item_output_name(item) {
            Some(name) => names.push(name),
            None => {
                return Err(WildcardError::unsupported(
                    scope,
                    format!("output column {} has no name; give it an alias", i + 1),
                ))
            }
        }
    }
    let distinct: BTreeSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    if distinct.len() != names.len() {
        return Err(WildcardError::unsupported(
            scope,
            "two output columns share a name",
        ));
    }
    Ok(names)
}

/// Replace every wildcard of `select`'s projection (`*`, `t.*`, each with `EXCEPT` and `REPLACE`)
/// by the explicit columns it stands for. Returns whether anything was expanded. `lookup` supplies
/// the columns of the source a wildcard ranges over; on an error `select` is left as it was.
pub fn expand_select_wildcards(
    select: &mut Select,
    lookup: &SourceLookup<'_>,
) -> Result<bool, WildcardError> {
    if !select.projection.iter().any(SelectItem::is_star) {
        return Ok(false);
    }
    let mut expanded = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        match item {
            SelectItem::Expr { .. } => expanded.push(item.clone()),
            SelectItem::Wildcard(options) => {
                expanded.extend(expand_wildcard(select, None, options, lookup)?);
            }
            SelectItem::QualifiedWildcard { qualifier, options } => {
                expanded.extend(expand_wildcard(select, Some(qualifier), options, lookup)?);
            }
        }
    }
    select.projection = expanded;
    Ok(true)
}

/// The source a wildcard ranges over, with the qualifier its columns are written with (none for
/// `*`).
struct WildcardSource {
    source: SourceColumns,
    qualifier: Vec<Ident>,
}

fn wildcard_source(
    select: &Select,
    qualifier: Option<&Expr>,
    lookup: &SourceLookup<'_>,
) -> Result<WildcardSource, WildcardError> {
    let factors = from_sources(select);
    let (index, qualifier_idents) = match qualifier {
        None => match factors.as_slice() {
            [] => {
                return Err(WildcardError::invalid(
                    "wildcard",
                    "SELECT * has no FROM source to expand",
                ))
            }
            [_] => (0, Vec::new()),
            _ => {
                return Err(WildcardError::unsupported(
                    "wildcard over several sources",
                    "SELECT * ranges over several FROM sources; write t.* for each source, or list the columns",
                ))
            }
        },
        Some(q) => {
            let idents: Vec<Ident> = match q {
                Expr::Identifier(i) => vec![i.clone()],
                Expr::CompoundIdentifier(parts) => parts.clone(),
                _ => {
                    return Err(WildcardError::unsupported(
                        "qualified wildcard",
                        "a wildcard over an expression or a STRUCT value is not expanded; list the fields",
                    ))
                }
            };
            let wanted: Vec<String> = idents.iter().map(|i| i.value.to_lowercase()).collect();
            let found = factors.iter().position(|factor| match factor {
                TableFactor::Table { name, alias, .. } => match alias {
                    Some(a) => wanted.len() == 1 && a.value.to_lowercase() == wanted[0],
                    None => {
                        let parts: Vec<String> =
                            name.parts().iter().map(|p| p.to_lowercase()).collect();
                        parts == wanted || (wanted.len() == 1 && parts.last() == wanted.first())
                    }
                },
                other => {
                    wanted.len() == 1
                        && other
                            .alias()
                            .is_some_and(|a| a.value.to_lowercase() == wanted[0])
                }
            });
            match found {
                Some(index) => (index, idents),
                None if idents.len() == 1 => {
                    return Err(WildcardError::invalid(
                        "qualified wildcard",
                        format!(
                            "the wildcard qualifier '{}' names no source in FROM",
                            idents[0].value
                        ),
                    ))
                }
                None => {
                    return Err(WildcardError::unsupported(
                        "qualified wildcard",
                        "a wildcard over a STRUCT field path is not expanded; list the fields",
                    ))
                }
            }
        }
    };
    let source = lookup(index, factors[index])?;
    Ok(WildcardSource {
        source,
        qualifier: qualifier_idents,
    })
}

/// One wildcard as explicit select items: the source's columns in order, minus the `EXCEPT`
/// columns, with each `REPLACE` expression under its column's name.
fn expand_wildcard(
    select: &Select,
    qualifier: Option<&Expr>,
    options: &WildcardOptions,
    lookup: &SourceLookup<'_>,
) -> Result<Vec<SelectItem>, WildcardError> {
    let WildcardSource { source, qualifier } = wildcard_source(select, qualifier, lookup)?;
    let scope = source.scope();
    let declarer = source.kind.declarer();
    let noun = source.kind.noun();
    let declared = |name: &str| -> Option<String> {
        source
            .columns
            .iter()
            .find(|c| c.eq_ignore_ascii_case(name))
            .map(|c| c.to_lowercase())
    };

    let mut excluded: BTreeSet<String> = BTreeSet::new();
    for ident in &options.except {
        match declared(&ident.value) {
            Some(col) => {
                excluded.insert(col);
            }
            None => {
                return Err(WildcardError::missing_schema(
                    &scope,
                    format!(
                        "EXCEPT names column '{}', which {declarer} for {noun} '{}'",
                        ident.value, source.label
                    ),
                ))
            }
        }
    }
    let mut replaced: BTreeMap<String, &Expr> = BTreeMap::new();
    for entry in &options.replace {
        let Some(alias) = &entry.alias else {
            return Err(WildcardError::invalid(
                &scope,
                "a REPLACE entry has no AS column name",
            ));
        };
        let Some(col) = declared(&alias.value) else {
            return Err(WildcardError::missing_schema(
                &scope,
                format!(
                    "REPLACE names column '{}', which {declarer} for {noun} '{}'",
                    alias.value, source.label
                ),
            ));
        };
        if excluded.contains(&col) {
            return Err(WildcardError::invalid(
                &scope,
                format!("column '{col}' is both excluded by EXCEPT and replaced by REPLACE"),
            ));
        }
        if replaced.insert(col.clone(), &entry.expr).is_some() {
            return Err(WildcardError::invalid(
                &scope,
                format!("REPLACE names column '{col}' more than once"),
            ));
        }
    }

    let items: Vec<SelectItem> = source
        .columns
        .iter()
        .filter(|c| !excluded.contains(&c.to_lowercase()))
        .map(|c| match replaced.get(&c.to_lowercase()) {
            Some(expr) => SelectItem::Expr {
                expr: (*expr).clone(),
                alias: Some(Ident::new(c.clone())),
            },
            None => {
                let mut parts = qualifier.clone();
                parts.push(Ident::new(c.clone()));
                let expr = if parts.len() == 1 {
                    Expr::Identifier(parts.remove(0))
                } else {
                    Expr::CompoundIdentifier(parts)
                };
                SelectItem::Expr { expr, alias: None }
            }
        })
        .collect();
    if items.is_empty() {
        return Err(WildcardError::invalid(
            &scope,
            format!("EXCEPT excludes every column of {noun} '{}'", source.label),
        ));
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> ProverSchema {
        ProverSchema::new().with_table("t", TableSchema::new(["a", "b", "c"]))
    }

    fn expand(sql: &str) -> Result<String, WildcardError> {
        let schema = schema();
        let mut query = kumosql_sql::parse_query(sql).unwrap();
        let SetExpr::Select(select) = &mut query.body else {
            panic!("a plain select");
        };
        expand_select_wildcards(select, &|_, factor| match factor {
            TableFactor::Table { name, .. } => declared_table_columns(Some(&schema), name),
            _ => Err(WildcardError::unsupported("derived", "no derived sources")),
        })?;
        Ok(kumosql_sql::printer::query_to_sql_compact(&query))
    }

    #[test]
    fn star_expands_in_schema_order() {
        assert_eq!(expand("SELECT * FROM t").unwrap(), "SELECT a, b, c FROM t");
    }

    #[test]
    fn qualified_star_keeps_the_qualifier() {
        assert_eq!(
            expand("SELECT x.* EXCEPT (b) FROM t AS x").unwrap(),
            "SELECT x.a, x.c FROM t AS x"
        );
    }

    #[test]
    fn replace_keeps_the_column_name() {
        assert_eq!(
            expand("SELECT * REPLACE (a + 1 AS a) FROM t").unwrap(),
            "SELECT a + 1 AS a, b, c FROM t"
        );
    }

    #[test]
    fn undeclared_table_is_missing_schema() {
        let err = expand("SELECT * FROM nope").unwrap_err();
        assert_eq!(
            err.reason.code,
            crate::verdict_reason::UnknownReasonCode::MissingSchema
        );
        assert!(err.text.contains("'nope'"), "{}", err.text);
    }

    #[test]
    fn output_columns_need_names() {
        let q = kumosql_sql::parse_query("SELECT a, b + 1 FROM t").unwrap();
        let SetExpr::Select(select) = &q.body else {
            panic!();
        };
        let err = select_output_columns(select, "subquery s").unwrap_err();
        assert!(err.text.contains("output column 2"), "{}", err.text);
    }
}
