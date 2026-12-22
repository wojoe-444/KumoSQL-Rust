//! What the prover may assume about tables: columns, types, NOT NULL columns, unique keys, foreign
//! keys and functional dependencies.
//!
//! A fact is used only when it is declared here; every proof step that relies on one lists it in
//! the result's assumptions (BigQuery does not enforce primary or foreign keys, and Dataform
//! assertions are only checked when they run).
//!
//! Relation paths are case-sensitive. An exact registration wins; an abbreviated path can
//! identify a unique longer registration, never the reverse. Facts for `sales.orders` therefore
//! cannot establish anything about `other.sales.orders`.
//!
//! A unique key means "no two different rows agree on every key column", with NULLs compared as
//! equal (primary-key semantics). Declare the key columns NOT NULL as well when they are.
//!
//! A [`ScopedUniqueKey`] is unique only among the rows its scope selects (say, active
//! customers). It is never a key of the table: only `LEFT JOIN` removal reads it, and only when
//! the join's `ON` applies every scope conjunct to the joined table itself.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

pub use crate::fd::{DeterminantMatching, FunctionalDependency};
use crate::row_conditions::RowCondition;

/// The note every result relying on declared facts carries.
pub const DECLARED_FACTS_NOTE: &str = "declared keys and NOT NULL columns hold in the data (BigQuery does not enforce primary or foreign keys; Dataform assertions are checked when they run)";

/// `columns` of this table reference `parent_columns` of `parent`: every row whose columns are
/// all non-NULL has a matching row in the parent.
///
/// This is set inclusion into the **whole** parent table (`MATCH SIMPLE`). It does not say the
/// parent columns are unique: join elimination reads uniqueness only from the parent's
/// `unique_keys`, so a rule must never infer a unique parent from a foreign key.
/// `kumosql-contracts` writes a foreign key only from an unfiltered inclusion.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
}

/// Key columns unique among the rows of one table that satisfy every `scope` conjunct.
///
/// Rows outside the scope may repeat the key, so this is not a key of the table: no rule may
/// read it as one. `LEFT JOIN` removal uses it when the `ON` pins every key column with `=` and
/// also applies every scope conjunct to the joined table, so each matched row is in scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopedUniqueKey {
    /// The key columns (lower case).
    pub columns: Vec<String>,
    /// SQL conjuncts over the table's own unqualified columns; a row is in scope when every one
    /// is `TRUE`. Never empty: a key without a scope is a [`TableSchema::unique_keys`] entry.
    pub scope: Vec<String>,
    /// How key tuples containing `NULL` compare: null-safe (`NULL` keys may not repeat in the
    /// scope) or SQL (rows with a `NULL` key column are exempt and may repeat).
    #[serde(default)]
    pub matching: DeterminantMatching,
}

impl ScopedUniqueKey {
    /// `columns` unique among the rows satisfying every conjunct of `scope`, null-safe. `None`
    /// when there are no key columns, a key column repeats or the scope is empty.
    pub fn new<I: AsRef<str>, S: Into<String>>(
        columns: impl IntoIterator<Item = I>,
        scope: impl IntoIterator<Item = S>,
    ) -> Option<Self> {
        ScopedUniqueKey {
            columns: columns
                .into_iter()
                .map(|c| c.as_ref().to_string())
                .collect(),
            scope: scope.into_iter().map(Into::into).collect(),
            matching: DeterminantMatching::NullSafe,
        }
        .normalized()
    }

    /// Read the key with SQL `=` matching: rows with a `NULL` key column are exempt.
    pub fn sql_matching(mut self) -> Self {
        self.matching = DeterminantMatching::Sql;
        self
    }

    /// Lower-case columns, trimmed non-empty scope conjuncts, or `None` as for [`Self::new`].
    pub fn normalized(&self) -> Option<Self> {
        let columns: Vec<String> = self.columns.iter().map(|c| c.to_lowercase()).collect();
        let mut distinct = columns.clone();
        distinct.sort();
        distinct.dedup();
        let scope: Vec<String> = self
            .scope
            .iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        (!columns.is_empty()
            && distinct.len() == columns.len()
            && !columns.iter().any(String::is_empty)
            && !scope.is_empty())
        .then_some(ScopedUniqueKey {
            columns,
            scope,
            matching: self.matching,
        })
    }

    /// The premise a proof records when it relies on this key of `table`.
    pub fn text(&self, table: &str) -> String {
        let matching = match self.matching {
            DeterminantMatching::NullSafe => "",
            DeterminantMatching::Sql => ", rows with a NULL key column exempt",
        };
        let condition = match self.scope.as_slice() {
            [one] => one.clone(),
            many => many
                .iter()
                .map(|s| format!("({s})"))
                .collect::<Vec<_>>()
                .join(" AND "),
        };
        format!(
            "({}) is unique in {table} among the rows where {} (declared scoped key{matching})",
            self.columns.join(", "),
            condition
        )
    }

    /// A query that returns **no rows exactly when** the key holds on `table`: key groups with
    /// more than one in-scope row. Null-safe matching groups `NULL` keys together (`GROUP BY`);
    /// SQL matching leaves rows with a `NULL` key column out.
    pub fn violation_sql(&self, table: &str) -> String {
        let key: Vec<String> = self
            .columns
            .iter()
            .map(|c| crate::util::quote_ident(c))
            .collect();
        let mut filters: Vec<String> = self.scope.iter().map(|s| format!("({s})")).collect();
        if self.matching == DeterminantMatching::Sql {
            filters.extend(key.iter().map(|c| format!("{c} IS NOT NULL")));
        }
        format!(
            "SELECT {k} FROM {t} WHERE {f} GROUP BY {k} HAVING COUNT(*) > 1",
            k = key.join(", "),
            t = crate::util::quote_path(table),
            f = filters.join(" AND ")
        )
    }
}

/// Declared facts about one table. Column names are lower-case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    /// The columns in order, when known.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Column -> BigQuery type name (`INT64`, `STRING`, ...), when known.
    #[serde(default)]
    pub types: IndexMap<String, String>,
    #[serde(default)]
    pub not_null: Vec<String>,
    #[serde(default)]
    pub unique_keys: Vec<Vec<String>>,
    /// Keys unique only within a scope ([`ScopedUniqueKey`]): never read as table keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scoped_unique_keys: Vec<ScopedUniqueKey>,
    #[serde(default)]
    pub foreign_keys: Vec<ForeignKey>,
    /// Functional dependencies (null-safe on the dependents; see [`crate::fd`]). A dependency holds
    /// on duplicate identical rows: it never implies a unique key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functional_dependencies: Vec<FunctionalDependency>,
    /// Scoped row conditions (ranges, enums, cross-column inequalities, guarded nullability).
    /// They hold for the rows each one's scope selects; see [`crate::row_conditions`].
    #[serde(default)]
    pub row_conditions: Vec<RowCondition>,
    /// FLOAT64 columns declared never to hold NaN. An unchecked premise like `not_null`: a proof
    /// that relies on it lists the fact and is conditional on it holding in the data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_nan: Vec<String>,
    /// Column -> SQL text of its `DEFAULT` expression, when the table's defaults are known: a
    /// column not listed has none (an omitted value is `NULL`). `None` when they are not
    /// recorded: a statement that omits a column, or sets it to `DEFAULT`, then rests on a
    /// disclosed premise that the default is deterministic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<IndexMap<String, String>>,
    /// Whether the entry names a stored table or a view, when recorded. `None` when it is not
    /// recorded: an identical statement that reads the relation then rests on a disclosed premise
    /// that it is a table, or a view whose body is deterministic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RelationKind>,
}

/// What a schema entry names: a stored table, or a logical view whose body runs each time a
/// statement reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    /// A stored table (JSON `"table"`).
    Table,
    /// A logical view and the SQL text of its body, as in `INFORMATION_SCHEMA.VIEWS`
    /// `view_definition` (JSON `{"view": "SELECT ..."}`).
    View(String),
}

impl TableSchema {
    pub fn new<I: AsRef<str>>(columns: impl IntoIterator<Item = I>) -> Self {
        TableSchema {
            columns: columns
                .into_iter()
                .map(|c| c.as_ref().to_lowercase())
                .collect(),
            ..TableSchema::default()
        }
    }

    pub fn with_types<I: AsRef<str>, T: AsRef<str>>(
        mut self,
        types: impl IntoIterator<Item = (I, T)>,
    ) -> Self {
        for (c, t) in types {
            let c = c.as_ref().to_lowercase();
            if !self.columns.contains(&c) {
                self.columns.push(c.clone());
            }
            self.types.insert(c, t.as_ref().to_ascii_uppercase());
        }
        self
    }

    pub fn with_not_null<I: AsRef<str>>(mut self, columns: impl IntoIterator<Item = I>) -> Self {
        for c in columns {
            let c = c.as_ref().to_lowercase();
            if !self.not_null.contains(&c) {
                self.not_null.push(c);
            }
        }
        self
    }

    pub fn with_unique_key<I: AsRef<str>>(mut self, key: impl IntoIterator<Item = I>) -> Self {
        let key: Vec<String> = key.into_iter().map(|c| c.as_ref().to_lowercase()).collect();
        if !key.is_empty() && !self.unique_keys.contains(&key) {
            self.unique_keys.push(key);
        }
        self
    }

    /// Declare a key unique only among the rows its scope selects ([`ScopedUniqueKey`]). A key
    /// that does not [normalize](ScopedUniqueKey::normalized) is ignored.
    pub fn with_scoped_unique_key(mut self, key: ScopedUniqueKey) -> Self {
        if let Some(key) = key.normalized() {
            if !self.scoped_unique_keys.contains(&key) {
                self.scoped_unique_keys.push(key);
            }
        }
        self
    }

    pub fn with_foreign_key<I: AsRef<str>, J: AsRef<str>>(
        mut self,
        columns: impl IntoIterator<Item = I>,
        parent: &str,
        parent_columns: impl IntoIterator<Item = J>,
    ) -> Self {
        let fk = ForeignKey {
            columns: columns
                .into_iter()
                .map(|c| c.as_ref().to_lowercase())
                .collect(),
            parent: normalize_table_key(parent),
            parent_columns: parent_columns
                .into_iter()
                .map(|c| c.as_ref().to_lowercase())
                .collect(),
        };
        if !fk.columns.is_empty()
            && fk.columns.len() == fk.parent_columns.len()
            && !self.foreign_keys.contains(&fk)
        {
            self.foreign_keys.push(fk);
        }
        self
    }

    /// Declare a functional dependency (its columns and scope are kept as given, columns lower-cased).
    pub fn with_functional_dependency(mut self, fd: FunctionalDependency) -> Self {
        if let Some(fd) = fd.normalized() {
            if !self.functional_dependencies.contains(&fd) {
                self.functional_dependencies.push(fd);
            }
        }
        self
    }

    /// Declare that the named FLOAT64 columns never hold NaN. Nothing checks it: a proof that
    /// relies on it lists the fact and depends on it holding in the data.
    pub fn with_not_nan<I: AsRef<str>>(mut self, columns: impl IntoIterator<Item = I>) -> Self {
        for c in columns {
            let c = c.as_ref().to_lowercase();
            if !self.not_nan.contains(&c) {
                self.not_nan.push(c);
            }
        }
        self
    }

    /// Record the table's column defaults (column, `DEFAULT` SQL): every column not listed has
    /// none. Without this the defaults are unknown.
    pub fn with_defaults<I: AsRef<str>, T: AsRef<str>>(
        mut self,
        defaults: impl IntoIterator<Item = (I, T)>,
    ) -> Self {
        let known = self.defaults.get_or_insert_with(IndexMap::new);
        for (c, e) in defaults {
            known.insert(c.as_ref().to_lowercase(), e.as_ref().to_string());
        }
        self
    }

    /// Record that the entry names a stored table.
    pub fn with_base_table(mut self) -> Self {
        self.kind = Some(RelationKind::Table);
        self
    }

    /// Record that the entry names a logical view with this body (a query's SQL text).
    pub fn with_view_query(mut self, sql: impl Into<String>) -> Self {
        self.kind = Some(RelationKind::View(sql.into()));
        self
    }

    /// Whether the column is declared never to hold NaN ([`TableSchema::with_not_nan`]).
    pub fn is_not_nan(&self, column: &str) -> bool {
        self.not_nan.contains(&column.to_lowercase())
    }

    pub fn is_not_null(&self, column: &str) -> bool {
        let column = column.to_lowercase();
        self.not_null.contains(&column)
    }

    pub fn has_column(&self, column: &str) -> Option<bool> {
        if self.columns.is_empty() {
            return None;
        }
        let column = column.to_lowercase();
        Some(self.columns.contains(&column))
    }

    pub fn type_of(&self, column: &str) -> Option<&str> {
        self.types.get(&column.to_lowercase()).map(String::as_str)
    }

    /// The declared type of a column with BigQuery's aliases and parameters resolved (`INT`,
    /// `TINYINT` -> `INT64`; `DECIMAL(15, 2)` -> `NUMERIC`; `VARCHAR(10)` -> `STRING`).
    pub fn base_type_of(&self, column: &str) -> Option<String> {
        self.type_of(column).map(base_type)
    }

    /// Whether `columns` contain a declared unique key.
    pub fn key_within(&self, columns: &[String]) -> Option<&Vec<String>> {
        self.unique_keys
            .iter()
            .find(|key| key.iter().all(|k| columns.iter().any(|c| c == k)))
    }

    fn has_facts(&self) -> bool {
        !self.not_null.is_empty()
            || !self.unique_keys.is_empty()
            || !self.scoped_unique_keys.is_empty()
            || !self.foreign_keys.is_empty()
            || !self.functional_dependencies.is_empty()
            || !self.row_conditions.is_empty()
            || !self.not_nan.is_empty()
    }
}

/// Whether every value of a column of this base type (from [`base_type`]) is NaN-free: types
/// known to BigQuery other than FLOAT64. Unknown names are not.
pub fn type_excludes_nan(base: &str) -> bool {
    matches!(
        base,
        "INT64"
            | "NUMERIC"
            | "BIGNUMERIC"
            | "STRING"
            | "BOOL"
            | "BYTES"
            | "DATE"
            | "DATETIME"
            | "TIME"
            | "TIMESTAMP"
            | "INTERVAL"
    )
}

/// The assumption a proof records when it relies on a declared NaN-free column.
pub fn not_nan_fact(table: &str, column: &str) -> String {
    format!("{table}.{column} is not NaN (declared)")
}

/// A declared type name reduced to the BigQuery type it means: the integer aliases are `INT64`,
/// `DECIMAL` is `NUMERIC`, `BIGDECIMAL` is `BIGNUMERIC`, and type parameters (`(15, 2)`, `(10)`)
/// are dropped. Names BigQuery does not know are returned upper-cased and unchanged.
pub fn base_type(name: &str) -> String {
    let upper = name.trim().to_ascii_uppercase();
    let head = upper.split('(').next().unwrap_or("").trim();
    match head {
        "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => {
            "INT64".to_string()
        }
        "FLOAT64" | "FLOAT" | "DOUBLE" => "FLOAT64".to_string(),
        "NUMERIC" | "DECIMAL" => "NUMERIC".to_string(),
        "BIGNUMERIC" | "BIGDECIMAL" => "BIGNUMERIC".to_string(),
        "STRING" | "VARCHAR" | "CHAR" | "TEXT" => "STRING".to_string(),
        "BOOL" | "BOOLEAN" => "BOOL".to_string(),
        _ => upper,
    }
}

/// Record the type of each join operand independently. Admission can then
/// check the two inputs without enumerating every pair of catalog columns.
pub(crate) fn column_type_premise(column: &str, ty: &str) -> String {
    format!("{column} holds {ty} values (declared type)")
}

/// The declared type a `USING` join rests on: both of its sides are declared this type. A
/// declared type of any kind, unlike [`column_type_premise`].
pub(crate) fn using_type_fact(column: &str, ty: &str) -> String {
    format!("{column} holds {ty} values{USING_TYPE_SUFFIX}")
}

pub(crate) const USING_TYPE_SUFFIX: &str = " (declared type of a USING column)";

/// What a proof assumes about a column whose type does not say how `DISTINCT`, `GROUP BY` and
/// `PARTITION BY` compare its values: no type is declared, or the declared type is not classified.
/// A recorded premise reads `<column> ` followed by this text. Admission does not recognize it, so
/// a proof that consumes it is conditional and is not applied automatically.
pub const EXACT_VALUE_PREMISE: &str =
    "compares by exact value: binary collation, no FLOAT64 (assumed; its type does not say)";

/// The premise a proof records for a declared `STRING` column with no other collation declared.
pub const BINARY_COLLATION_PREMISE: &str =
    "holds STRING values compared by binary collation (declared type; no other collation declared)";

/// How `DISTINCT`, `GROUP BY` and `PARTITION BY` compare the values of a column, for a rule that
/// needs grouping to be value identity, such as dropping `DISTINCT` over a unique key (F-01).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyComparison {
    /// The declared type groups by value identity. The text is the premise to record.
    Exact(String),
    /// No type, or an unclassified one, is declared. The rule holds only if the column compares
    /// by exact value. The text is that premise ([`EXACT_VALUE_PREMISE`]), to record and disclose.
    Assumed(String),
    /// The declared type groups distinct values together: `FLOAT64` (`0.0` and `-0.0`),
    /// `INTERVAL`, or `STRING` with a non-binary collation (`'A'` and `'a'` under `und:ci`).
    Inexact,
}

/// A declared type split into the type and its `COLLATE` specification, if any:
/// `STRING COLLATE 'und:ci'` is `("STRING", Some("und:ci"))`.
pub fn split_collation(declared: &str) -> (&str, Option<&str>) {
    let upper = declared.to_ascii_uppercase();
    match upper.find(" COLLATE ") {
        Some(i) => {
            let spec = declared[i + " COLLATE ".len()..]
                .trim()
                .trim_matches(|c: char| c == '\'' || c == '"');
            (declared[..i].trim(), Some(spec))
        }
        None => (declared.trim(), None),
    }
}

/// How the values of `column` (the label premises name it by, such as `t.k`) are compared by
/// grouping, given its declared type. A declared `COLLATE` is read from the type (BigQuery's
/// `STRING COLLATE 'und:ci'`); a `STRING` without one compares by binary collation, as BigQuery's
/// default does.
pub fn key_comparison(column: &str, declared: Option<&str>) -> KeyComparison {
    use crate::comparison::{compare, Domain, Relation};
    let assumed = || KeyComparison::Assumed(format!("{column} {EXACT_VALUE_PREMISE}"));
    let Some(declared) = declared else {
        return assumed();
    };
    let (ty, collation) = split_collation(declared);
    if collation.is_some_and(|c| {
        let c = c.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':');
        !(c.is_empty() || c.eq_ignore_ascii_case("binary"))
    }) {
        return KeyComparison::Inexact;
    }
    let inexact_part = ty
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|t| {
            ["FLOAT64", "FLOAT", "DOUBLE", "INTERVAL"]
                .iter()
                .any(|f| t.eq_ignore_ascii_case(f))
        });
    if inexact_part {
        return KeyComparison::Inexact;
    }
    let base = base_type(ty);
    let domain = Domain::from_base_type(&base);
    if domain != Domain::Unknown
        && domain != Domain::Float64
        && compare(domain, domain, domain, Relation::Grouping)
            .reflects_identity
            .established()
    {
        return KeyComparison::Exact(column_type_premise(column, &base));
    }
    match base.as_str() {
        "STRING" => KeyComparison::Exact(format!("{column} {BINARY_COLLATION_PREMISE}")),
        "BYTES" => KeyComparison::Exact(column_type_premise(column, "BYTES")),
        _ => assumed(),
    }
}

/// Case-preserving dotted table key without backticks.
pub fn normalize_table_key(name: &str) -> String {
    kumosql_sql::TableName::parse(name).dotted()
}

pub(crate) fn resolve_table<'a, T>(
    tables: &'a IndexMap<String, T>,
    wanted: &str,
) -> Option<(&'a String, &'a T)> {
    if let Some(entry) = tables.get_key_value(wanted) {
        return Some(entry);
    }
    let suffix = format!(".{wanted}");
    let mut matches = tables.iter().filter(|(key, _)| key.ends_with(&suffix));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Resolve a table key strictly first, falling back to an unambiguous case-insensitive exact or
/// suffix match. Used only for `SELECT *` column expansion where `SchemaFile`-backed catalogs
/// fold table keys to lowercase. Never matches when two registered tables differ only by case.
pub(crate) fn resolve_table_ci<'a, T>(
    tables: &'a IndexMap<String, T>,
    wanted: &str,
) -> Option<(&'a String, &'a T)> {
    if let Some(entry) = resolve_table(tables, wanted) {
        return Some(entry);
    }
    let wanted_lower = wanted.to_lowercase();
    let mut ci_exact = tables
        .iter()
        .filter(|(key, _)| key.to_lowercase() == wanted_lower);
    if let Some(first) = ci_exact.next() {
        return ci_exact.next().is_none().then_some(first);
    }
    let suffix_lower = format!(".{wanted_lower}");
    let mut ci_matches = tables
        .iter()
        .filter(|(key, _)| key.to_lowercase().ends_with(&suffix_lower));
    let first = ci_matches.next()?;
    ci_matches.next().is_none().then_some(first)
}

/// Columns, types and constraints per table, ready for the prover.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProverSchema {
    pub tables: IndexMap<String, TableSchema>,
}

impl ProverSchema {
    pub fn new() -> Self {
        ProverSchema::default()
    }

    /// Register (or merge into) a table.
    pub fn add_table(&mut self, name: &str, table: TableSchema) -> &mut Self {
        let key = normalize_table_key(name);
        match self.tables.get_mut(&key) {
            Some(existing) => {
                if existing.columns.is_empty() {
                    existing.columns = table.columns;
                } else {
                    for c in table.columns {
                        if !existing.columns.contains(&c) {
                            existing.columns.push(c);
                        }
                    }
                }
                existing.types.extend(table.types);
                for c in table.not_null {
                    if !existing.not_null.contains(&c) {
                        existing.not_null.push(c);
                    }
                }
                for k in table.unique_keys {
                    if !existing.unique_keys.contains(&k) {
                        existing.unique_keys.push(k);
                    }
                }
                for k in table.scoped_unique_keys {
                    if !existing.scoped_unique_keys.contains(&k) {
                        existing.scoped_unique_keys.push(k);
                    }
                }
                for f in table.foreign_keys {
                    if !existing.foreign_keys.contains(&f) {
                        existing.foreign_keys.push(f);
                    }
                }
                for f in table.functional_dependencies {
                    if !existing.functional_dependencies.contains(&f) {
                        existing.functional_dependencies.push(f);
                    }
                }
                for c in table.not_nan {
                    if !existing.not_nan.contains(&c) {
                        existing.not_nan.push(c);
                    }
                }
                for c in table.row_conditions {
                    if !existing.row_conditions.contains(&c) {
                        existing.row_conditions.push(c);
                    }
                }
                if let Some(defaults) = table.defaults {
                    existing
                        .defaults
                        .get_or_insert_with(IndexMap::new)
                        .extend(defaults);
                }
                if table.kind.is_some() {
                    existing.kind = table.kind;
                }
            }
            None => {
                self.tables.insert(key, table);
            }
        }
        self
    }

    pub fn with_table(mut self, name: &str, table: TableSchema) -> Self {
        self.add_table(name, table);
        self
    }

    /// Assume the columns together form a unique key, comparing NULLs as equal.
    /// This does not imply [`Self::with_not_null`] or declare a complete column list.
    /// Proofs using the key list it in their assumptions. No data or evidence is checked.
    pub fn with_unique_key<I: AsRef<str>>(
        self,
        table: &str,
        key: impl IntoIterator<Item = I>,
    ) -> Self {
        self.with_table(table, TableSchema::default().with_unique_key(key))
    }

    /// Assume the named FLOAT64 columns never hold NaN ([`TableSchema::with_not_nan`]).
    pub fn with_not_nan<I: AsRef<str>>(
        self,
        table: &str,
        columns: impl IntoIterator<Item = I>,
    ) -> Self {
        self.with_table(table, TableSchema::default().with_not_nan(columns))
    }

    /// Assume each named column is NOT NULL without declaring a complete column list.
    /// Proofs using these facts list them in their assumptions. No data or evidence is checked.
    pub fn with_not_null<I: AsRef<str>>(
        self,
        table: &str,
        columns: impl IntoIterator<Item = I>,
    ) -> Self {
        self.with_table(table, TableSchema::default().with_not_null(columns))
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Resolve an exact path or an unambiguous, case-sensitive abbreviation.
    pub fn resolve_key(&self, name: &str) -> Option<String> {
        resolve_table(&self.tables, &normalize_table_key(name)).map(|(key, _)| key.clone())
    }

    pub fn table(&self, name: &str) -> Option<&TableSchema> {
        resolve_table(&self.tables, &normalize_table_key(name)).map(|(_, table)| table)
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut TableSchema> {
        let key = self.resolve_key(name)?;
        self.tables.get_mut(&key)
    }

    /// The notes a result relying on this schema's facts carries.
    pub fn notes(&self) -> Vec<String> {
        if self.tables.values().any(TableSchema::has_facts) {
            vec![DECLARED_FACTS_NOTE.to_string()]
        } else {
            Vec::new()
        }
    }

    /// Facts from BigQuery table metadata (`{"schema": {"fields": [...]}, "tableConstraints": ...}`
    /// or `{"schema": [...], "constraints": ...}`): column names, `REQUIRED` columns, primary and
    /// foreign keys.
    pub fn add_bigquery_table(&mut self, name: &str, metadata: &serde_json::Value) {
        let fields = metadata
            .get("schema")
            .and_then(|s| s.get("fields").or(Some(s)))
            .and_then(|f| f.as_array())
            .cloned()
            .unwrap_or_default();
        let mut table = TableSchema::default();
        for field in &fields {
            let Some(column) = field.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            let column = column.to_lowercase();
            table.columns.push(column.clone());
            if let Some(t) = field.get("type").and_then(|t| t.as_str()) {
                let mut t = match t.to_ascii_uppercase().as_str() {
                    "INTEGER" => "INT64".to_string(),
                    "FLOAT" => "FLOAT64".to_string(),
                    "BOOLEAN" => "BOOL".to_string(),
                    other => other.to_string(),
                };
                // A collation changes how the column groups and compares (F-01): keep it in the
                // type, as DDL writes it. The table default applies to a field without its own.
                let collation = field
                    .get("collation")
                    .or_else(|| metadata.get("defaultCollation"))
                    .and_then(|c| c.as_str())
                    .filter(|c| !c.trim().is_empty());
                if let (Some(c), "STRING") = (collation, t.as_str()) {
                    t = format!("STRING COLLATE '{c}'");
                }
                let repeated = field
                    .get("mode")
                    .and_then(|m| m.as_str())
                    .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"));
                table.types.insert(
                    column.clone(),
                    if repeated { format!("ARRAY<{t}>") } else { t },
                );
            }
            if field
                .get("mode")
                .and_then(|m| m.as_str())
                .is_some_and(|m| m.eq_ignore_ascii_case("REQUIRED"))
            {
                table.not_null.push(column);
            }
        }
        let constraints = metadata
            .get("tableConstraints")
            .or_else(|| metadata.get("constraints"));
        if let Some(constraints) = constraints {
            if let Some(primary) = constraints
                .get("primaryKey")
                .and_then(|p| p.get("columns"))
                .and_then(|c| c.as_array())
            {
                let key: Vec<String> = primary
                    .iter()
                    .filter_map(|c| c.as_str())
                    .map(str::to_lowercase)
                    .collect();
                if !key.is_empty() {
                    for c in &key {
                        if !table.not_null.contains(c) {
                            table.not_null.push(c.clone());
                        }
                    }
                    table.unique_keys.push(key);
                }
            }
            for fk in constraints
                .get("foreignKeys")
                .and_then(|f| f.as_array())
                .into_iter()
                .flatten()
            {
                let referenced = fk.get("referencedTable");
                let parent: Vec<String> = ["projectId", "datasetId", "tableId"]
                    .iter()
                    .filter_map(|k| referenced.and_then(|r| r.get(*k)).and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .collect();
                let refs = fk
                    .get("columnReferences")
                    .and_then(|c| c.as_array())
                    .cloned()
                    .unwrap_or_default();
                let cols: Vec<String> = refs
                    .iter()
                    .filter_map(|r| r.get("referencingColumn").and_then(|c| c.as_str()))
                    .map(str::to_lowercase)
                    .collect();
                let parent_cols: Vec<String> = refs
                    .iter()
                    .filter_map(|r| r.get("referencedColumn").and_then(|c| c.as_str()))
                    .map(str::to_lowercase)
                    .collect();
                if !parent.is_empty() && !cols.is_empty() && cols.len() == parent_cols.len() {
                    table.foreign_keys.push(ForeignKey {
                        columns: cols,
                        parent: parent.join("."),
                        parent_columns: parent_cols,
                    });
                }
            }
        }
        self.add_table(name, table);
    }

    /// Read a schema from JSON: `{"tables": {"name": {columns, types, not_null, unique_keys,
    /// foreign_keys, defaults}}}`. `defaults` maps a column to the SQL of its `DEFAULT`; give it
    /// (even empty) only when the table's defaults are known.
    pub fn from_json(text: &str) -> Result<ProverSchema, serde_json::Error> {
        let raw: ProverSchema = serde_json::from_str(text)?;
        let mut schema = ProverSchema::new();
        for (name, table) in raw.tables {
            let table = TableSchema {
                columns: table.columns.iter().map(|c| c.to_lowercase()).collect(),
                types: table
                    .types
                    .into_iter()
                    .map(|(c, t)| (c.to_lowercase(), t.to_ascii_uppercase()))
                    .collect(),
                not_null: table.not_null.iter().map(|c| c.to_lowercase()).collect(),
                unique_keys: table
                    .unique_keys
                    .iter()
                    .map(|k| k.iter().map(|c| c.to_lowercase()).collect())
                    .collect(),
                scoped_unique_keys: table
                    .scoped_unique_keys
                    .iter()
                    .filter_map(ScopedUniqueKey::normalized)
                    .collect(),
                foreign_keys: table
                    .foreign_keys
                    .into_iter()
                    .map(|f| ForeignKey {
                        columns: f.columns.iter().map(|c| c.to_lowercase()).collect(),
                        parent: normalize_table_key(&f.parent),
                        parent_columns: f.parent_columns.iter().map(|c| c.to_lowercase()).collect(),
                    })
                    .collect(),
                functional_dependencies: table
                    .functional_dependencies
                    .iter()
                    .filter_map(FunctionalDependency::normalized)
                    .collect(),
                row_conditions: table.row_conditions,
                not_nan: table.not_nan.iter().map(|c| c.to_lowercase()).collect(),
                defaults: table.defaults.map(|defaults| {
                    defaults
                        .into_iter()
                        .map(|(c, e)| (c.to_lowercase(), e))
                        .collect()
                }),
                kind: table.kind,
            };
            schema.add_table(&name, table);
        }
        Ok(schema)
    }

    /// What the tie analysis may assume: unique keys, `NOT NULL` columns and functional dependencies.
    pub fn tie_facts(&self) -> crate::tie_determinism::TieFacts {
        crate::tie_determinism::TieFacts {
            unique_keys: self.unique_key_map(),
            types: self
                .tables
                .iter()
                .map(|(k, t)| (k.clone(), t.types.clone().into_iter().collect()))
                .collect(),
            not_null: self
                .tables
                .iter()
                .filter(|(_, t)| !t.not_null.is_empty())
                .map(|(k, t)| (k.clone(), t.not_null.clone()))
                .collect(),
            functional_dependencies: self
                .tables
                .iter()
                .filter(|(_, t)| !t.functional_dependencies.is_empty())
                .map(|(k, t)| (k.clone(), t.functional_dependencies.clone()))
                .collect(),
        }
    }

    /// Whether any table declares a functional dependency.
    pub fn has_functional_dependencies(&self) -> bool {
        self.tables
            .values()
            .any(|t| !t.functional_dependencies.is_empty())
    }

    /// Unique keys per table, in the shape [`crate::tie_determinism::check_tie_determinism`] takes.
    pub fn unique_key_map(&self) -> std::collections::HashMap<String, Vec<Vec<String>>> {
        self.tables
            .iter()
            .filter(|(_, t)| !t.unique_keys.is_empty())
            .map(|(k, t)| (k.clone(), t.unique_keys.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffix_lookup_is_unique_or_nothing() {
        let schema = ProverSchema::new()
            .with_table("p.sales.orders", TableSchema::new(["id", "amount"]))
            .with_table("p.ops.orders", TableSchema::new(["id"]))
            .with_table("p.sales.customers", TableSchema::new(["id"]));
        assert!(schema.table("customers").is_some());
        assert!(schema.table("sales.customers").is_some());
        assert!(schema.table("`p.sales.orders`").is_some());
        assert!(schema.table("orders").is_none(), "ambiguous spelling");
    }

    #[test]
    fn bigquery_metadata_facts() {
        let meta = serde_json::json!({
            "schema": {"fields": [
                {"name": "id", "type": "INTEGER", "mode": "REQUIRED"},
                {"name": "customer_id", "type": "INTEGER"}
            ]},
            "tableConstraints": {
                "primaryKey": {"columns": ["id"]},
                "foreignKeys": [{
                    "referencedTable": {"projectId": "p", "datasetId": "d", "tableId": "Customers"},
                    "columnReferences": [{"referencingColumn": "customer_id", "referencedColumn": "id"}]
                }]
            }
        });
        let mut schema = ProverSchema::new();
        schema.add_bigquery_table("p.d.orders", &meta);
        let t = schema.table("orders").unwrap();
        assert_eq!(t.columns, vec!["id", "customer_id"]);
        assert_eq!(t.type_of("ID"), Some("INT64"));
        assert!(t.is_not_null("id"));
        assert_eq!(t.unique_keys, vec![vec!["id".to_string()]]);
        assert_eq!(t.foreign_keys[0].parent, "p.d.Customers");
        assert_eq!(schema.notes().len(), 1);
    }

    #[test]
    fn json_round_trip() {
        let schema = ProverSchema::new().with_table(
            "d.t",
            TableSchema::new(["a", "b"])
                .with_not_null(["a"])
                .with_unique_key(["a"]),
        );
        let text = serde_json::to_string(&schema).unwrap();
        let back = ProverSchema::from_json(&text).unwrap();
        assert_eq!(back, schema);
    }

    #[test]
    fn resolve_table_ci_handles_case_mismatch_and_refuses_ambiguity() {
        let schema = ProverSchema::new()
            .with_table("proj.ds.orders", TableSchema::new(["c0", "c1"]))
            .with_table("proj.ds.items", TableSchema::new(["id"]));
        let (key, table) = resolve_table_ci(&schema.tables, "PROJ.DS.ORDERS").unwrap();
        assert_eq!(key, "proj.ds.orders");
        assert_eq!(table.columns, vec!["c0", "c1"]);
        assert_eq!(
            resolve_table_ci(&schema.tables, "ITEMS").map(|(k, _)| k.as_str()),
            Some("proj.ds.items")
        );
        // Strict lookup remains case-sensitive.
        assert!(schema.table("PROJ.DS.ORDERS").is_none());

        // Two tables differing only by case: exact matches win, third casing is refused.
        let ambiguous = ProverSchema::new()
            .with_table("proj.ds.Orders", TableSchema::new(["a"]))
            .with_table("proj.ds.orders", TableSchema::new(["b"]));
        assert_eq!(
            resolve_table_ci(&ambiguous.tables, "proj.ds.Orders").map(|(k, _)| k.as_str()),
            Some("proj.ds.Orders")
        );
        assert_eq!(
            resolve_table_ci(&ambiguous.tables, "proj.ds.orders").map(|(k, _)| k.as_str()),
            Some("proj.ds.orders")
        );
        assert!(resolve_table_ci(&ambiguous.tables, "PROJ.DS.ORDERS").is_none());
        assert!(resolve_table_ci(&ambiguous.tables, "ORDERS").is_none());
    }
}

/// Declared facts of one table in the JSON shape `ties --facts` and `rewrite --facts` read:
/// `{"unique_keys": [["id"]], "not_null": ["id"], "not_nan": ["score"],
/// "functional_dependencies": [...]}`. A whole document maps table names to these.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableFactsSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unique_keys: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_null: Vec<String>,
    /// `FLOAT64` columns that never hold `NaN`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_nan: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functional_dependencies: Vec<FunctionalDependency>,
}

impl ProverSchema {
    /// Merge the table facts of a JSON document mapping table names to [`TableFactsSpec`].
    /// Nothing the document says is checked: the caller vouches that the data satisfies it.
    /// An invalid document changes nothing and returns `Err(())`; the error never quotes it.
    #[allow(clippy::result_unit_err)]
    pub fn add_table_facts_json(&mut self, text: &str) -> Result<(), ()> {
        let facts: std::collections::BTreeMap<String, TableFactsSpec> =
            serde_json::from_str(text).map_err(|_| ())?;
        for (name, spec) in facts {
            let mut table = TableSchema {
                unique_keys: spec.unique_keys,
                ..TableSchema::default()
            };
            for column in spec.not_null {
                let lower = column.to_lowercase();
                if !table.not_null.contains(&lower) {
                    table.not_null.push(lower);
                }
            }
            table = table.with_not_nan(spec.not_nan);
            table.functional_dependencies = spec.functional_dependencies;
            self.add_table(&name, table);
        }
        Ok(())
    }
}
