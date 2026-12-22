//! Read-only check SQL for the assumptions a proof rests on.
//!
//! [`assumption_checks`] reads typed [`Assumption`]s (see [`crate::assumptions`]) and returns one
//! [`AssumptionCheck`] for every `data` and `execution` assumption: a query that returns no rows,
//! or a count of zero, when the assumption holds in the warehouse, or an explanation with a reason
//! when no query can say. Nothing is run and nothing is read; the generator returns text.
//!
//! Every statement passes [`kumosql_sql::validate_readonly_query`] (this is checked before a
//! statement is returned; one that fails becomes an explanation). A statement holds identifiers
//! from the assumption and the declared schema, never data values, and an identifier that cannot be
//! quoted safely (a backtick, quote, backslash, line break or other control character) is refused
//! with an explanation instead of being escaped.
//!
//! With a [`SnapshotPin`] the table reads of a statement are pinned with the same
//! `FOR SYSTEM_TIME AS OF` clause the reconciliation SQL uses ([`SnapshotPin::pin_query`]), so a
//! check and the reconciliation it supports see one snapshot. `INFORMATION_SCHEMA` views are not
//! covered by time travel: those statements are marked `pinned: false` with a note.
//!
//! # What each code checks
//!
//! | code | check |
//! |---|---|
//! | `declared_columns` | `INFORMATION_SCHEMA.COLUMNS` of the dataset against the declared list: rows `missing` and `undeclared` |
//! | `declared_type`, `exact_numeric_type` | `INFORMATION_SCHEMA.COLUMNS`: the column exists with another type |
//! | `unique_key` | `COUNT(*)` of key groups with more than one row |
//! | `not_null` | `COUNT(*)` of rows where the column is `NULL` |
//! | `not_nan` | `COUNT(*)` of rows where the column is `NaN` |
//! | `foreign_key` | `COUNT(*)` of rows with a non-`NULL` key and no parent row (anti-join) |
//! | `star_columns` | explained: the claim is that two reads see one column list, which no query over one table can state |
//!
//! Every other `data` code gets an explanation that says why no query is generated, and every
//! `execution` assumption an explanation that it describes how BigQuery runs the queries, not the
//! data. [`DATA_CODES`] lists the data codes the generator knows, and a test checks each of them.

use serde::Serialize;

use crate::assumptions::{Assumption, AssumptionCategory};
use crate::reconcile::SnapshotPin;
use crate::schema::{base_type, ProverSchema};
use crate::smt::Condition;

/// What a statement returns when its assumption holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckExpectation {
    /// No rows at all.
    NoRows,
    /// One row whose count (`violations`) is zero.
    ZeroViolations,
}

/// The check of one assumption: a statement or an explanation, never neither.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssumptionCheck {
    /// The assumption's code (`unique_key`, `not_null`, ...).
    pub code: String,
    /// The assumption's subject: a table, or `table.column`.
    pub subject: Option<String>,
    pub category: AssumptionCategory,
    /// The assumption's recorded text, verbatim: it identifies the assumption when several share
    /// a code and a subject.
    pub text: String,
    /// One read-only query. Run it yourself: KumoSQL never runs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    /// What the statement returns when the assumption holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect: Option<CheckExpectation>,
    /// Why there is no statement, or what the check does not cover.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    /// Whether every table read of the statement carries the snapshot pin.
    pub pinned: bool,
    /// Why a requested pin does not cover the statement, when it does not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_note: Option<String>,
}

/// A fact a caller knows by its parts, for an assumption whose text is only a description (a
/// contract fact): the check is built from the parts, not parsed from the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckTarget {
    Unique {
        table: String,
        columns: Vec<String>,
    },
    NotNull {
        table: String,
        column: String,
    },
    ForeignKey {
        table: String,
        columns: Vec<String>,
        parent: String,
        parent_columns: Vec<String>,
    },
}

impl CheckTarget {
    /// The subject an assumption of this fact has: the table, or `table.column`.
    pub fn subject(&self) -> String {
        match self {
            CheckTarget::Unique { table, .. } | CheckTarget::ForeignKey { table, .. } => {
                table.clone()
            }
            CheckTarget::NotNull { table, column } => format!("{table}.{column}"),
        }
    }
}

/// The parts of the fact behind one `contract_declaration` assumption, found by its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractFactCheck {
    /// The assumption's recorded text.
    pub text: String,
    pub target: CheckTarget,
}

/// The `data` codes this generator handles (a statement or a named explanation). The classifier of
/// [`crate::assumptions`] and the callers that declare data assumptions produce no others; a
/// code outside this list still gets an explanation, with the reason `no_generator`.
pub const DATA_CODES: &[&str] = &[
    "declared_columns",
    "declared_type",
    "exact_numeric_type",
    "exact_value_comparison",
    "not_null",
    "not_nan",
    "unique_key",
    "foreign_key",
    "star_columns",
    "declared_facts",
    "declared_fact",
    "no_nan",
    "using_column_types",
    "qualified_name_resolution",
    "contract_declaration",
    "join_one_unique",
    "pivot_non_null",
    "one_hot_exclusive",
];

/// The explanation text of a code with no generator.
pub const NO_GENERATOR: &str =
    "no generator: this data assumption has no check query in this version";

/// One check per `data` and `execution` assumption, in the order given, without repeats. Other
/// categories (`universal`, `user`) have no check. `schema` supplies declared column lists and
/// types; without it the declared-columns check is explained.
pub fn assumption_checks(
    assumptions: &[Assumption],
    schema: Option<&ProverSchema>,
    pin: Option<&SnapshotPin>,
    contract_facts: &[ContractFactCheck],
) -> Vec<AssumptionCheck> {
    let mut out: Vec<AssumptionCheck> = Vec::new();
    for a in assumptions {
        if !matches!(
            a.category,
            AssumptionCategory::Data | AssumptionCategory::Execution
        ) {
            continue;
        }
        let check = check_one(a, schema, pin, contract_facts);
        if !out.contains(&check) {
            out.push(check);
        }
    }
    out
}

/// The column type check of a `USING` premise: no rows when the named columns exist with one
/// type. `None` for any other text, and for a side that is not a column of a `dataset.table`.
pub fn using_type_check(premise: &str) -> Option<String> {
    if !crate::canonical::is_using_premise(premise) {
        return None;
    }
    let assumption = crate::assumptions::classify_text(premise);
    assumption_checks(&[assumption], None, None, &[])
        .into_iter()
        .find_map(|check| check.sql)
}

/// What a generator returns for one assumption.
enum Outcome {
    /// A statement over base tables (pinnable) or over `INFORMATION_SCHEMA` (not pinnable).
    Sql {
        sql: String,
        expect: CheckExpectation,
        information_schema: bool,
    },
    Explain(String),
}

fn check_one(
    a: &Assumption,
    schema: Option<&ProverSchema>,
    pin: Option<&SnapshotPin>,
    contract_facts: &[ContractFactCheck],
) -> AssumptionCheck {
    let mut check = AssumptionCheck {
        code: a.code.clone(),
        subject: a.subject.clone(),
        category: a.category,
        text: a.text.clone(),
        sql: None,
        expect: None,
        explanation: None,
        pinned: false,
        pin_note: None,
    };
    let outcome = match a.category {
        AssumptionCategory::Execution => Outcome::Explain(execution_explanation(&a.code)),
        _ => generate(a, schema, contract_facts),
    };
    match outcome {
        Outcome::Explain(why) => check.explanation = Some(why),
        Outcome::Sql {
            sql,
            expect,
            information_schema,
        } => {
            let finished = match pin {
                Some(_) if information_schema => {
                    check.pin_note = Some(
                        "INFORMATION_SCHEMA views describe the table now: time travel does not apply"
                            .to_string(),
                    );
                    Ok(sql)
                }
                Some(pin) => pin.pin_query(&sql).map(|pinned| {
                    check.pinned = pinned.pinned + pinned.already_pinned > 0;
                    pinned.sql
                }),
                None => Ok(sql),
            };
            match finished {
                Ok(sql) if kumosql_sql::validate_readonly_query(&sql).is_ok() => {
                    check.sql = Some(sql);
                    check.expect = Some(expect);
                }
                Ok(_) => {
                    check.pinned = false;
                    check.pin_note = None;
                    check.explanation =
                        Some("the generated statement is not a single read-only query".into());
                }
                Err(_) => {
                    check.pin_note = None;
                    check.explanation = Some(
                        "the snapshot pin cannot be applied: a table path starts with a name that \
                         is also a table alias of the statement"
                            .to_string(),
                    );
                }
            }
        }
    }
    check
}

fn execution_explanation(code: &str) -> String {
    let what = match code {
        "float_aggregation_order" => {
            "floating-point sums and averages may differ in the last digits with the order BigQuery adds the values"
        }
        "same_tie_breaking" => "both queries break ties the same way when BigQuery orders equal rows",
        "deterministic_routines" => {
            "functions and routines called by the queries return the same result for the same input"
        }
        "exact_arithmetic" => "the arithmetic is exact, with no rounding or overflow in between",
        "stable_query" => {
            "CURRENT_DATE, CURRENT_TIMESTAMP, SESSION_USER and similar calls return one value shared by both queries (evaluated at the same time, by the same user)"
        }
        "sqlx_literal_refs" => "each ref resolves the same way in both Dataform environments",
        _ => "how BigQuery executes the queries",
    };
    format!(
        "an execution assumption, not a property of the data: {what}. No query can check it; \
         review it or declare it with --admit execution"
    )
}

fn generate(
    a: &Assumption,
    schema: Option<&ProverSchema>,
    contract_facts: &[ContractFactCheck],
) -> Outcome {
    match a.code.as_str() {
        "contract_declaration" => match contract_facts.iter().find(|c| c.text == a.text) {
            Some(found) => from_target(&found.target),
            None => Outcome::Explain(
                "a declaration of a contract file for a fact of a shape this version has no \
                     query for; the contract's own assertion or check is the check"
                    .to_string(),
            ),
        },
        "not_null" => with_column(a, |t, c| Condition::not_null(t, c).check_sql),
        "not_nan" => with_column(a, |t, c| Condition::not_nan(t, c).check_sql),
        "unique_key" => unique_key(a),
        "foreign_key" => foreign_key(a),
        "declared_columns" => declared_columns(a, schema),
        "declared_type" => declared_type(a, schema, false),
        "exact_numeric_type" => declared_type(a, schema, true),
        "exact_value_comparison" => Outcome::Explain(
            "the column's type is not declared or not classified, so the proof assumes its values \
             compare by exact value (binary collation, no FLOAT64); declare its type in the \
             schema to verify or replace this assumption"
                .to_string(),
        ),
        "star_columns" => Outcome::Explain(
            "the claim is that both queries read one column list for the table, which is about \
             how the two reads relate, not about the table: no query over one table can state \
             it. Declare the columns (a schema entry) to turn it into a declared_columns check, \
             and run the reconciliation with the same snapshot pin for both sides"
                .to_string(),
        ),
        "declared_facts" => Outcome::Explain(
            "a note that the declared keys and NOT NULL columns hold in the data; each declared \
             fact the proof used has its own check"
                .to_string(),
        ),
        "declared_fact" => Outcome::Explain(
            "a declared fact of a shape this version has no query for (for example a key unique \
             only within a scope); check it by hand"
                .to_string(),
        ),
        "no_nan" => Outcome::Explain(
            "FLOAT64 values are assumed never to be NaN, for columns not named one by one; \
             declare each FLOAT64 column as not NaN to get a COUNT(*) check per column"
                .to_string(),
        ),
        "using_column_types" => using_column_types(a),
        "qualified_name_resolution" => Outcome::Explain(
            "an assumption about name and type resolution that BigQuery applies when it runs the \
             queries; check the column types with the declared_type checks of the joined columns"
                .to_string(),
        ),
        "join_one_unique" | "pivot_non_null" | "one_hot_exclusive" => Outcome::Explain(
            "an assumption of the parity analysis over values the queries compute; it has no \
             single-table query"
                .to_string(),
        ),
        _ => Outcome::Explain(NO_GENERATOR.to_string()),
    }
}

fn from_target(target: &CheckTarget) -> Outcome {
    match target {
        CheckTarget::Unique { table, columns } => {
            if !safe_table(table) || !columns.iter().all(|c| safe_ident(c)) {
                return refuse_name();
            }
            base_read(Condition::unique(table, columns).check_sql)
        }
        CheckTarget::NotNull { table, column } => {
            if !safe_table(table) || !safe_ident(column) {
                return refuse_name();
            }
            base_read(Condition::not_null(table, column).check_sql)
        }
        CheckTarget::ForeignKey {
            table,
            columns,
            parent,
            parent_columns,
        } => {
            if columns.len() != parent_columns.len()
                || !safe_table(table)
                || !safe_table(parent)
                || !columns.iter().chain(parent_columns).all(|c| safe_ident(c))
            {
                return refuse_name();
            }
            base_read(Condition::foreign_key(table, columns, parent, parent_columns).check_sql)
        }
    }
}

// An identifier that can sit between backticks or inside a string literal as it is: no backtick,
// quote, backslash or control character, and not empty.
fn safe_ident(s: &str) -> bool {
    !s.is_empty()
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c, '`' | '\'' | '"' | '\\'))
}

// A table key in the prover's dotted form, with every part safe.
fn safe_table(key: &str) -> bool {
    let parts: Vec<&str> = key.split('.').collect();
    (1..=3).contains(&parts.len()) && parts.iter().all(|p| safe_ident(p))
}

fn refuse_name() -> Outcome {
    Outcome::Explain(
        "a table or column name has a character this generator does not quote (a backtick, \
         quote, backslash, line break or other control character): no statement is generated"
            .to_string(),
    )
}

fn base_read(sql: String) -> Outcome {
    Outcome::Sql {
        sql,
        expect: CheckExpectation::ZeroViolations,
        information_schema: false,
    }
}

// `not_null` and `not_nan`: the subject is `table.column`.
fn with_column(a: &Assumption, build: impl Fn(&str, &str) -> String) -> Outcome {
    let Some((table, column)) = a.subject.as_deref().and_then(|s| s.rsplit_once('.')) else {
        return Outcome::Explain("the assumption names no table and column".to_string());
    };
    if !safe_table(table) || !safe_ident(column) {
        return refuse_name();
    }
    base_read(build(table, column))
}

fn split_columns(list: &str) -> Vec<String> {
    list.split(", ").map(str::to_string).collect()
}

// "(a, b) is unique in T (declared key)"
fn unique_key(a: &Assumption) -> Outcome {
    let parsed = a
        .text
        .strip_suffix(" (declared key)")
        .and_then(|t| t.strip_prefix('('))
        .and_then(|t| t.split_once(") is unique in "));
    let Some((columns, table)) = parsed else {
        return Outcome::Explain("the key assumption has an unexpected shape".to_string());
    };
    let columns = split_columns(columns);
    if !safe_table(table) || !columns.iter().all(|c| safe_ident(c)) {
        return refuse_name();
    }
    base_read(Condition::unique(table, &columns).check_sql)
}

// "child(a, b) references parent(x, y) (declared foreign key)"
fn foreign_key(a: &Assumption) -> Outcome {
    let parsed = a
        .text
        .strip_suffix(" (declared foreign key)")
        .and_then(|t| t.split_once(" references "))
        .and_then(|(child, parent)| {
            let (ct, cc) = child.strip_suffix(')')?.rsplit_once('(')?;
            let (pt, pc) = parent.strip_suffix(')')?.rsplit_once('(')?;
            Some((ct, split_columns(cc), pt, split_columns(pc)))
        });
    let Some((child, cols, parent, parent_cols)) = parsed else {
        return Outcome::Explain("the foreign-key assumption has an unexpected shape".to_string());
    };
    if cols.len() != parent_cols.len()
        || !safe_table(child)
        || !safe_table(parent)
        || !cols.iter().chain(&parent_cols).all(|c| safe_ident(c))
    {
        return refuse_name();
    }
    base_read(Condition::foreign_key(child, &cols, parent, &parent_cols).check_sql)
}

// The `INFORMATION_SCHEMA.COLUMNS` view of a table's dataset, and the table's own name. A table
// without a dataset has no view to read.
fn columns_view(table: &str) -> Result<(String, String), Outcome> {
    if !safe_table(table) {
        return Err(refuse_name());
    }
    let name = kumosql_sql::TableName::parse(table);
    let Some(dataset) = name.dataset.as_deref() else {
        return Err(Outcome::Explain(
            "the table is named without a dataset, so there is no INFORMATION_SCHEMA view to read; \
             qualify it as dataset.table or project.dataset.table"
                .to_string(),
        ));
    };
    let prefix = match name.project.as_deref() {
        Some(project) => format!("`{project}`.`{dataset}`"),
        None => format!("`{dataset}`"),
    };
    Ok((
        format!("{prefix}.INFORMATION_SCHEMA.COLUMNS"),
        name.name.clone(),
    ))
}

fn declared_columns(a: &Assumption, schema: Option<&ProverSchema>) -> Outcome {
    let Some(table) = a.subject.as_deref() else {
        return Outcome::Explain("the assumption names no table".to_string());
    };
    let Some(columns) = schema
        .and_then(|s| s.tables.get(table))
        .map(|t| &t.columns)
        .filter(|c| !c.is_empty())
    else {
        return Outcome::Explain(
            "the declared column list is not available to this generator; run it with the schema"
                .to_string(),
        );
    };
    if !columns.iter().all(|c| safe_ident(c)) {
        return refuse_name();
    }
    let (view, name) = match columns_view(table) {
        Ok(v) => v,
        Err(why) => return why,
    };
    let list = columns
        .iter()
        .map(|c| format!("'{}'", c.to_lowercase()))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "WITH declared AS (SELECT column_name FROM UNNEST([{list}]) AS column_name), \
         actual AS (SELECT LOWER(column_name) AS column_name FROM {view} WHERE table_name = '{name}') \
         SELECT 'missing' AS problem, column_name FROM declared \
         WHERE column_name NOT IN (SELECT column_name FROM actual) \
         UNION ALL SELECT 'undeclared' AS problem, column_name FROM actual \
         WHERE column_name NOT IN (SELECT column_name FROM declared) \
         ORDER BY problem, column_name"
    );
    Outcome::Sql {
        sql,
        expect: CheckExpectation::NoRows,
        information_schema: true,
    }
}

// "<premise>: k (dataset.left.k, dataset.right.k)": returns a row when the columns do not all
// exist with one type.
fn using_column_types(a: &Assumption) -> Outcome {
    let unread = || {
        Outcome::Explain(
            "a side of the USING join is not a column of a named table, so there is no \
             INFORMATION_SCHEMA view to read; compare the two sides' types by hand"
                .to_string(),
        )
    };
    let Some(sides) = a
        .subject
        .as_deref()
        .and_then(|s| s.split_once(" ("))
        .and_then(|(_, sides)| sides.strip_suffix(')'))
    else {
        return unread();
    };
    let mut reads = Vec::new();
    for side in sides.split(", ") {
        let Some((table, column)) = side.rsplit_once('.').filter(|_| !side.starts_with('[')) else {
            return unread();
        };
        if !safe_table(table) || !safe_ident(column) {
            return refuse_name();
        }
        let (view, name) = match columns_view(table) {
            Ok(v) => v,
            Err(why) => return why,
        };
        reads.push(format!(
            "SELECT data_type FROM {view} WHERE table_name = '{name}' \
             AND LOWER(column_name) = '{column}'"
        ));
    }
    let sql = format!(
        "WITH joined AS ({}) SELECT * FROM (SELECT COUNT(*) AS found, \
         COUNT(DISTINCT data_type) AS types, STRING_AGG(DISTINCT data_type, ', ') AS declared \
         FROM joined) AS counted WHERE found < {} OR types > 1",
        reads.join(" UNION ALL "),
        reads.len()
    );
    Outcome::Sql {
        sql,
        expect: CheckExpectation::NoRows,
        information_schema: true,
    }
}

// "T.c holds INT64 values (declared type)" and the exact-numeric text: the type is read from the
// text, or for the exact-numeric text from the declared schema.
fn declared_type(a: &Assumption, schema: Option<&ProverSchema>, exact: bool) -> Outcome {
    let Some((table, column)) = a.subject.as_deref().and_then(|s| s.rsplit_once('.')) else {
        return Outcome::Explain("the assumption names no table and column".to_string());
    };
    let declared = match exact {
        false => a
            .text
            .strip_suffix(" values (declared type)")
            .or_else(|| a.text.strip_suffix(crate::schema::USING_TYPE_SUFFIX))
            .map(|t| t.trim_end_matches(" values"))
            .and_then(|t| t.split_once(" holds "))
            .map(|(_, ty)| base_type(ty)),
        true => schema
            .and_then(|s| s.tables.get(table))
            .and_then(|t| t.types.get(column))
            .map(|ty| base_type(ty)),
    };
    let Some(ty) = declared else {
        return Outcome::Explain(
            "the declared type is not available to this generator; run it with the schema"
                .to_string(),
        );
    };
    if !safe_table(table) || !safe_ident(column) {
        return refuse_name();
    }
    if !ty
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '<' | '>' | ','))
    {
        return Outcome::Explain(
            "the declared type has characters this generator does not quote".into(),
        );
    }
    let (view, name) = match columns_view(table) {
        Ok(v) => v,
        Err(why) => return why,
    };
    let sql = format!(
        "SELECT column_name, data_type FROM {view} WHERE table_name = '{name}' \
         AND LOWER(column_name) = '{column}' \
         AND NOT (REPLACE(UPPER(data_type), ' ', '') = '{ty}' \
         OR STARTS_WITH(REPLACE(UPPER(data_type), ' ', ''), '{ty}('))",
        column = column.to_lowercase(),
    );
    Outcome::Sql {
        sql,
        expect: CheckExpectation::NoRows,
        information_schema: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{Discharge, Premise, PremiseKind};
    use crate::assumptions::classify_text as classify_unregistered;
    use crate::schema::TableSchema;

    // The classification a proof gives: the registry knows the texts of the declared schema,
    // which `classify_text` alone does not.
    fn classify_text(text: &str) -> Assumption {
        let declared = ["(declared)", "(declared type)", "(declared key)"]
            .iter()
            .any(|s| text.ends_with(s))
            || text.ends_with("(declared foreign key)")
            || text.contains("(declared scoped key");
        if declared {
            Assumption::of_premise(&Premise {
                kind: PremiseKind::DeclaredFact,
                text: text.to_string(),
                discharge: Discharge::External,
            })
        } else {
            classify_unregistered(text)
        }
    }

    fn schema() -> ProverSchema {
        let mut s = ProverSchema::new();
        s.add_table(
            "acme.shop.orders",
            TableSchema::new(["id", "customer_id", "amount"])
                .with_types([("id", "INT64"), ("amount", "NUMERIC")]),
        );
        s
    }

    fn one(text: &str, pin: Option<&SnapshotPin>) -> AssumptionCheck {
        let mut found = assumption_checks(&[classify_text(text)], Some(&schema()), pin, &[]);
        assert_eq!(found.len(), 1, "{text}");
        found.remove(0)
    }

    const TEXTS: &[(&str, &str)] = &[
        (
            "acme.shop.orders has exactly its declared columns (declared)",
            "declared_columns",
        ),
        (
            "acme.shop.orders.id holds INT64 values (declared type)",
            "declared_type",
        ),
        (
            "acme.shop.orders.amount holds exact NUMERIC values (declared type)",
            "exact_numeric_type",
        ),
        ("acme.shop.orders.id is NOT NULL (declared)", "not_null"),
        ("acme.shop.orders.amount is not NaN (declared)", "not_nan"),
        (
            "(id) is unique in acme.shop.orders (declared key)",
            "unique_key",
        ),
        (
            "acme.shop.orders(customer_id) references acme.shop.customers(id) (declared foreign key)",
            "foreign_key",
        ),
    ];

    #[test]
    fn every_statement_is_read_only_and_linked_to_its_assumption() {
        for (text, code) in TEXTS {
            for pin in [None, Some(SnapshotPin::parse("2026-01-05").unwrap())] {
                let c = one(text, pin.as_ref());
                assert_eq!(&c.code, code, "{text}");
                assert_eq!(c.text, *text);
                assert!(c.subject.is_some(), "{text}");
                assert_eq!(c.category, AssumptionCategory::Data);
                let sql = c.sql.as_deref().unwrap_or_else(|| panic!("{text}: {c:?}"));
                kumosql_sql::validate_readonly_query(sql).unwrap();
                assert!(c.expect.is_some() && c.explanation.is_none());
            }
        }
    }

    #[test]
    fn statements_say_what_they_count() {
        let sql = |t: &str| one(t, None).sql.unwrap();
        assert!(sql("acme.shop.orders.id is NOT NULL (declared)").contains("IS NULL"));
        assert!(sql("acme.shop.orders.amount is not NaN (declared)").contains("IS_NAN"));
        let unique = sql("(id) is unique in acme.shop.orders (declared key)");
        assert!(unique.contains("GROUP BY") && unique.contains("COUNT(*) > 1"));
        let fk = sql(TEXTS[6].0);
        assert!(fk.contains("NOT EXISTS") && fk.contains("IS NOT NULL"));
        let columns = sql(TEXTS[0].0);
        assert!(columns.contains("INFORMATION_SCHEMA.COLUMNS"));
        assert!(columns.contains("'missing'") && columns.contains("'undeclared'"));
        assert!(columns.contains("'customer_id'"));
        assert!(columns.contains("`acme`.`shop`.INFORMATION_SCHEMA.COLUMNS"));
        assert!(columns.contains("table_name = 'orders'"));
        let typed = sql(TEXTS[1].0);
        assert!(typed.contains("'INT64'") && typed.contains("column_name) = 'id'"));
        // exact numeric reads the declared type from the schema
        assert!(sql(TEXTS[2].0).contains("'NUMERIC'"));
    }

    #[test]
    fn the_pin_clause_is_on_every_base_table_read() {
        let pin = SnapshotPin::parse("2026-01-05 10:00:00 UTC").unwrap();
        let clause = pin.clause();
        for (text, code) in &TEXTS[3..] {
            let c = one(text, Some(&pin));
            let sql = c.sql.unwrap();
            assert!(c.pinned, "{code}");
            assert!(c.pin_note.is_none());
            let reads = if *code == "foreign_key" { 2 } else { 1 };
            assert_eq!(sql.matches(&clause).count(), reads, "{code}: {sql}");
        }
        for (text, _) in &TEXTS[..3] {
            let c = one(text, Some(&pin));
            let sql = c.sql.unwrap();
            assert!(!c.pinned && !sql.contains("SYSTEM_TIME"), "{sql}");
            assert!(c.pin_note.unwrap().contains("INFORMATION_SCHEMA"));
        }
        // without a pin nothing is pinned and there is no note
        let c = one(TEXTS[3].0, None);
        assert!(!c.pinned && c.pin_note.is_none());
        assert!(!c.sql.unwrap().contains("SYSTEM_TIME"));
        // `auto` and the parameter forms
        for text in ["auto", "@as_of"] {
            let pin = SnapshotPin::parse(text).unwrap();
            let c = one(TEXTS[3].0, Some(&pin));
            assert!(c.sql.unwrap().contains(&pin.clause()));
        }
    }

    #[test]
    fn execution_assumptions_are_explained() {
        for text in [
            crate::canonical::ROUTINE_ASSUMPTION,
            crate::canonical::FLOAT_AGGREGATION_ASSUMPTION,
            crate::smt::SAME_TIE_BREAKING_ASSUMPTION,
        ] {
            let c = one(text, None);
            assert_eq!(c.category, AssumptionCategory::Execution);
            assert!(c.sql.is_none() && c.expect.is_none());
            assert!(c.explanation.unwrap().contains("execution assumption"));
        }
    }

    #[test]
    fn other_categories_have_no_check() {
        let found = assumption_checks(
            &[classify_text(crate::canonical::ERRORS_ASSUMPTION)],
            None,
            None,
            &[],
        );
        assert!(found.is_empty());
        assert!(assumption_checks(&[classify_text("something else")], None, None, &[]).is_empty());
    }

    #[test]
    fn star_columns_is_explained_with_a_reason() {
        let c = one(&crate::star_columns::star_columns_text("shop.orders"), None);
        assert_eq!(c.code, "star_columns");
        assert_eq!(c.subject.as_deref(), Some("shop.orders"));
        assert!(c.sql.is_none());
        assert!(c.explanation.unwrap().contains("no query over one table"));
    }

    #[test]
    fn every_data_code_is_covered() {
        // a text for every data code the classifier or its callers produce
        let mut texts: Vec<String> = TEXTS.iter().map(|(t, _)| t.to_string()).collect();
        texts.extend([
            crate::schema::DECLARED_FACTS_NOTE.to_string(),
            crate::canonical::NAN_ASSUMPTION.to_string(),
            crate::canonical::USING_ASSUMPTION.to_string(),
            crate::canonical::QUALIFIED_ASSUMPTION.to_string(),
            crate::star_columns::star_columns_text("shop.orders"),
            format!("shop.orders.id {}", crate::schema::EXACT_VALUE_PREMISE),
            "(id) is unique in shop.orders among the rows where x > 0 (declared scoped key)"
                .to_string(),
        ]);
        let mut seen: Vec<String> = Vec::new();
        for text in &texts {
            let a = classify_text(text);
            assert_eq!(a.category, AssumptionCategory::Data, "{text}");
            let c = one(text, None);
            assert!(c.sql.is_some() ^ c.explanation.is_some(), "{text}");
            assert_ne!(
                c.explanation.as_deref(),
                Some(NO_GENERATOR),
                "{} has no generator",
                a.code
            );
            seen.push(a.code);
        }
        // callers declare these three codes directly
        for code in [
            "contract_declaration",
            "join_one_unique",
            "pivot_non_null",
            "one_hot_exclusive",
        ] {
            let a = Assumption::declared(AssumptionCategory::Data, code, None, "text");
            let found = assumption_checks(&[a], None, None, &[]);
            assert_ne!(
                found[0].explanation.as_deref(),
                Some(NO_GENERATOR),
                "{code}"
            );
            seen.push(code.to_string());
        }
        for code in DATA_CODES {
            assert!(seen.iter().any(|s| s == code), "{code} is not exercised");
        }
        for code in &seen {
            assert!(DATA_CODES.contains(&code.as_str()), "{code} is not listed");
        }
        // a code nobody listed is explained, not skipped
        let a = Assumption::declared(AssumptionCategory::Data, "future_code", None, "t");
        let found = assumption_checks(&[a], None, None, &[]);
        assert_eq!(found[0].explanation.as_deref(), Some(NO_GENERATOR));
    }

    #[test]
    fn a_contract_fact_is_checked_from_its_parts() {
        let note = "contract fact unique shop.customers (id) is assumed, not established";
        let a = Assumption::declared(AssumptionCategory::Data, "contract_declaration", None, note);
        let targets = |t: CheckTarget| {
            vec![ContractFactCheck {
                text: note.to_string(),
                target: t,
            }]
        };
        let one = |t: CheckTarget| {
            assumption_checks(std::slice::from_ref(&a), None, None, &targets(t)).remove(0)
        };
        let key = one(CheckTarget::Unique {
            table: "shop.customers".into(),
            columns: vec!["id".into()],
        });
        kumosql_sql::validate_readonly_query(key.sql.as_deref().unwrap()).unwrap();
        assert_eq!(key.code, "contract_declaration");
        let not_null = one(CheckTarget::NotNull {
            table: "shop.customers".into(),
            column: "id".into(),
        });
        assert!(not_null.sql.unwrap().contains("IS NULL"));
        let fk = one(CheckTarget::ForeignKey {
            table: "shop.orders".into(),
            columns: vec!["customer_id".into()],
            parent: "shop.customers".into(),
            parent_columns: vec!["id".into()],
        });
        kumosql_sql::validate_readonly_query(fk.sql.as_deref().unwrap()).unwrap();
        let unsafe_name = one(CheckTarget::NotNull {
            table: "shop.customers".into(),
            column: "i`d".into(),
        });
        assert!(unsafe_name.sql.is_none() && unsafe_name.explanation.is_some());
        // a fact with no parts is explained
        let none = assumption_checks(&[a], None, None, &[]).remove(0);
        assert!(none.sql.is_none() && none.explanation.is_some());
    }

    #[test]
    fn declared_columns_needs_the_schema_and_a_dataset() {
        let text = "acme.shop.orders has exactly its declared columns (declared)";
        let c = assumption_checks(&[classify_text(text)], None, None, &[]).remove(0);
        assert!(c.sql.is_none() && c.explanation.unwrap().contains("schema"));
        let mut s = ProverSchema::new();
        s.add_table("orders", TableSchema::new(["id"]));
        let c = assumption_checks(
            &[classify_text(
                "orders has exactly its declared columns (declared)",
            )],
            Some(&s),
            None,
            &[],
        )
        .remove(0);
        assert!(c.sql.is_none() && c.explanation.unwrap().contains("without a dataset"));
    }

    #[test]
    fn unsafe_identifiers_are_refused_not_escaped() {
        for bad in [
            "bad`name",
            "bad\nname",
            "bad'name",
            "bad\\name",
            "bad\"name",
            "bad\rname",
            "",
        ] {
            let text = format!("shop.orders.{bad} is NOT NULL (declared)");
            let c = one(&text, None);
            assert!(c.sql.is_none(), "{bad:?}");
            assert!(c.explanation.unwrap().contains("does not quote"));
            let text = format!("({bad}) is unique in shop.orders (declared key)");
            assert!(one(&text, None).sql.is_none(), "{bad:?}");
            let text = format!("(id) is unique in shop.{bad} (declared key)");
            assert!(one(&text, None).sql.is_none(), "{bad:?}");
            let text = format!("shop.o({bad}) references shop.c(id) (declared foreign key)");
            assert!(one(&text, None).sql.is_none(), "{bad:?}");
        }
        let mut s = ProverSchema::new();
        s.add_table("shop.orders", TableSchema::new(["id", "x`y"]));
        let c = assumption_checks(
            &[classify_text(
                "shop.orders has exactly its declared columns (declared)",
            )],
            Some(&s),
            None,
            &[],
        )
        .remove(0);
        assert!(c.sql.is_none() && c.explanation.is_some());
    }

    #[test]
    fn a_table_in_the_pins_alias_namespace_is_explained() {
        // `c` is the alias of the child read in the foreign-key check
        let pin = SnapshotPin::parse("2026-01-05").unwrap();
        let text = "c.t(id) references p.u(id) (declared foreign key)";
        let c = one(text, Some(&pin));
        assert!(c.sql.is_none() && !c.pinned);
        assert!(c.explanation.unwrap().contains("pin"));
    }

    #[test]
    fn the_output_is_deterministic_and_has_no_repeats() {
        let a: Vec<Assumption> = TEXTS.iter().map(|(t, _)| classify_text(t)).collect();
        let twice: Vec<Assumption> = a.iter().chain(&a).cloned().collect();
        let first = assumption_checks(&a, Some(&schema()), None, &[]);
        assert_eq!(first, assumption_checks(&twice, Some(&schema()), None, &[]));
        assert_eq!(first.len(), TEXTS.len());
    }
}
