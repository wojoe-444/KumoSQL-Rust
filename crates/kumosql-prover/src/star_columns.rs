//! `SELECT *` over a table whose columns nobody declared, read as one opaque column list.
//!
//! The prover compares a `*` select item as written: it never expands it. Two queries that read
//! the same table through the same star therefore agree on that item without a column list,
//! provided the table has one column list that both reads see. This module names that provision
//! and checks the conditions it needs; it changes no proof step and never expands a star.
//!
//! [`check_star_columns`] looks at both queries of a pair and for every table that has no
//! declared columns and is read through a star on either side decides:
//!
//! * **assume** (see [`StarColumns::tables`]): both sides read the table through exactly the same
//!   star forms (`*`, `t.*`, with the same `EXCEPT` and `REPLACE` modifiers), and no construct
//!   makes the result depend on which columns exist. The proof then holds for every column list the
//!   table has, as long as it is one list for both sides, and the text from [`star_columns_text`]
//!   states exactly that. It classifies as the `data` assumption `star_columns` with the table as
//!   subject.
//! * **refuse** ([`StarColumns::refusal`]): the forms differ (`*` against `* EXCEPT (x)`, a star on
//!   one side only), or something depends on the column list itself: a `USING` or `NATURAL` join
//!   in the select that has the star, a `BY NAME` or `CORRESPONDING` set operation, `GROUP BY ALL`,
//!   `PIVOT`/`UNPIVOT`, `SELECT AS STRUCT`/`AS VALUE`, or pipe syntax. A caller turns a proof that
//!   needed such a star into `unknown`.
//!
//! A table with declared columns is not handled here: the prover's own `declared_columns`
//! premise covers it. Columns inferred from usage are never declared columns.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::{
    GroupBy, Join, JoinConstraint, Query, Select, SelectItem, SetExpr, TableFactor, TableWithJoins,
    WildcardOptions,
};
use kumosql_sql::printer::expr_to_sql;

use crate::equivalence::{EquivalenceResult, EquivalenceStatus};
use crate::schema::ProverSchema;
use crate::verdict_reason::{Resolution, ResolutionKind, UnknownReasonCode, VerdictReason};

/// The reason of a proof refused because a star over an undeclared table is not one shared list.
pub const STAR_REFUSED_REASON: &str =
    "a SELECT * over a table with no declared columns is not one shared column list";

/// The text every star assumption ends its table name with.
pub const STAR_COLUMNS_MARKER: &str = " has the same column list on both sides";

/// The recorded text of the star assumption for `table`.
pub fn star_columns_text(table: &str) -> String {
    format!(
        "{table}{STAR_COLUMNS_MARKER} (SELECT * reads it from the warehouse at run time; no columns are declared)"
    )
}

/// Whether `text` is a star assumption, and for which table.
pub fn star_columns_subject(text: &str) -> Option<String> {
    let (table, rest) = text.split_once(STAR_COLUMNS_MARKER)?;
    rest.starts_with(" (SELECT * reads it")
        .then(|| table.to_string())
}

/// Why a star over an undeclared table cannot be assumed to read one column list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarRefusal {
    /// The table key.
    pub table: String,
    /// A stable code: `star_form_differs`, `column_list_dependent`.
    pub code: &'static str,
    /// What differs or depends on the column list, without SQL text.
    pub detail: String,
}

/// What a pair's stars over undeclared tables need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StarColumns {
    /// Tables both sides read through the same stars: each is one assumption.
    pub tables: Vec<String>,
    /// The first reason a star cannot be treated as one shared list.
    pub refusal: Option<StarRefusal>,
}

impl StarColumns {
    /// The recorded assumption texts, in table order.
    pub fn texts(&self) -> Vec<String> {
        self.tables.iter().map(|t| star_columns_text(t)).collect()
    }
}

/// Read the stars of a pair a prover result rests on (the SQL both sides were proven from).
///
/// A proven pair whose stars over undeclared tables read one shared column list returns the
/// assumption texts to record ([`star_columns_text`]). A proven pair whose star cannot be read
/// that way becomes `unknown` with the code `missing_schema`: the proof treated the star as an
/// opaque list, which only holds when both sides read it in the same form and nothing depends on
/// which columns exist. A pair that is not proven, or is SQLX (masked templates), is left alone.
pub fn apply(
    left: &str,
    right: &str,
    result: &mut EquivalenceResult,
    schema: Option<&ProverSchema>,
) -> Vec<String> {
    if result.status != EquivalenceStatus::Proven
        || kumosql_sql::looks_like_sqlx(left)
        || kumosql_sql::looks_like_sqlx(right)
    {
        return Vec::new();
    }
    let (Ok(l), Ok(r)) = (
        kumosql_sql::parse_query(left),
        kumosql_sql::parse_query(right),
    ) else {
        return Vec::new();
    };
    let star = check_star_columns(&l, &r, schema);
    if let Some(refusal) = star.refusal {
        result.status = EquivalenceStatus::Unknown;
        result.reason = STAR_REFUSED_REASON.to_string();
        result.proof_method = None;
        result.assumptions.clear();
        result.unknown_reason = Some(VerdictReason::new(
            UnknownReasonCode::MissingSchema,
            format!("SELECT * over {}: {}", refusal.table, refusal.detail),
            Resolution {
                kind: ResolutionKind::SchemaColumn,
                detail: format!(
                    "declare the columns of {} (a schema or a snapshot) or list the columns the queries read",
                    refusal.table
                ),
                rule_family: None,
            },
        ));
        return Vec::new();
    }
    star.texts()
}

/// What one side reads: per undeclared table, the star forms; plus the first construct that makes
/// a star depend on the column list.
#[derive(Default)]
struct Side {
    forms: BTreeMap<String, BTreeSet<String>>,
    dependent: Option<(String, String)>,
}

/// Check the stars both queries of a pair read over tables `schema` declares no columns for.
pub fn check_star_columns(
    left: &Query,
    right: &Query,
    schema: Option<&ProverSchema>,
) -> StarColumns {
    let declared = |key: &str| {
        schema
            .and_then(|s| s.table(key))
            .is_some_and(|t| !t.columns.is_empty())
    };
    let l = read_side(left, &declared);
    let r = read_side(right, &declared);
    let tables: BTreeSet<&String> = l.forms.keys().chain(r.forms.keys()).collect();
    if tables.is_empty() {
        return StarColumns::default();
    }
    // Identical queries are one query: nothing is compared.
    if left == right {
        return StarColumns::default();
    }
    if let Some(dependent) = l.dependent.as_ref().or(r.dependent.as_ref()) {
        return StarColumns {
            tables: Vec::new(),
            refusal: Some(StarRefusal {
                table: dependent.0.clone(),
                code: "column_list_dependent",
                detail: dependent.1.clone(),
            }),
        };
    }
    for table in &tables {
        if l.forms.get(*table) != r.forms.get(*table) {
            return StarColumns {
                tables: Vec::new(),
                refusal: Some(StarRefusal {
                    table: (*table).clone(),
                    code: "star_form_differs",
                    detail: "the two queries do not read the table through the same star".into(),
                }),
            };
        }
    }
    StarColumns {
        tables: tables.into_iter().cloned().collect(),
        refusal: None,
    }
}

/// The tables (keys, as the query spells them) the query reads through a star, other than those
/// `schema` declares columns for.
pub fn star_tables(query: &Query, schema: Option<&ProverSchema>) -> BTreeSet<String> {
    let declared = |key: &str| {
        schema
            .and_then(|s| s.table(key))
            .is_some_and(|t| !t.columns.is_empty())
    };
    read_side(query, &declared).forms.into_keys().collect()
}

fn read_side(query: &Query, declared: &dyn Fn(&str) -> bool) -> Side {
    let mut side = Side::default();
    let real: BTreeSet<String> = query
        .referenced_tables()
        .iter()
        .map(|t| t.key())
        .filter(|k| !declared(k))
        .collect();
    if real.is_empty() {
        return side;
    }
    let note_dependent = |side: &mut Side, table: &str, why: &str| {
        if side.dependent.is_none() {
            side.dependent = Some((table.to_string(), why.to_string()));
        }
    };
    let mut any_star_table: Option<String> = None;
    query.walk_selects(|select: &Select| {
        let has_star = select.projection.iter().any(|i| {
            matches!(
                i,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard { .. }
            )
        });
        if !has_star {
            return;
        }
        let factors = factors_of(&select.from);
        let tables_in_select: Vec<(Option<String>, String)> = factors
            .iter()
            .filter_map(|f| match f {
                TableFactor::Table { name, alias, .. } => {
                    let key = name.table_name().key();
                    real.contains(&key).then(|| {
                        let label = alias
                            .as_ref()
                            .map(|a| a.value.to_lowercase())
                            .or_else(|| name.0.last().map(|i| i.value.to_lowercase()));
                        (label, key)
                    })
                }
                _ => None,
            })
            .collect();
        let mut starred: BTreeSet<String> = BTreeSet::new();
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(opts) => {
                    for (_, key) in &tables_in_select {
                        side.forms
                            .entry(key.clone())
                            .or_default()
                            .insert(form("*", opts));
                        starred.insert(key.clone());
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let q = expr_to_sql(qualifier).trim_matches('`').to_lowercase();
                    for (label, key) in &tables_in_select {
                        if label.as_deref() == Some(q.as_str()) {
                            side.forms
                                .entry(key.clone())
                                .or_default()
                                .insert(form("t.*", options));
                            starred.insert(key.clone());
                        }
                    }
                }
                SelectItem::Expr { .. } => {}
            }
        }
        let Some(table) = starred.iter().next().cloned() else {
            return;
        };
        any_star_table.get_or_insert_with(|| table.clone());
        if select.select_as.is_some() {
            note_dependent(
                &mut side,
                &table,
                "SELECT AS STRUCT or AS VALUE over a star",
            );
        }
        if matches!(select.group_by, Some(GroupBy::All)) {
            note_dependent(&mut side, &table, "GROUP BY ALL with a star");
        }
        for twj in &select.from {
            for join in &twj.joins {
                if join.natural || matches!(join.constraint, JoinConstraint::Using(_)) {
                    note_dependent(
                        &mut side,
                        &table,
                        "a USING or NATURAL join in the select that has the star",
                    );
                }
            }
        }
        if factors
            .iter()
            .any(|f| matches!(f, TableFactor::Pivot { .. } | TableFactor::Unpivot { .. }))
        {
            note_dependent(
                &mut side,
                &table,
                "PIVOT or UNPIVOT in the select that has the star",
            );
        }
    });
    if let Some(table) = any_star_table {
        if query_has_by_name_set_op(query) {
            note_dependent(
                &mut side,
                &table,
                "a BY NAME or CORRESPONDING set operation",
            );
        }
        if query_uses_pipes(query) {
            note_dependent(&mut side, &table, "pipe syntax");
        }
    }
    side
}

fn form(base: &str, options: &WildcardOptions) -> String {
    let mut except: Vec<String> = options
        .except
        .iter()
        .map(|i| i.value.to_lowercase())
        .collect();
    except.sort();
    let mut replace: Vec<String> = options
        .replace
        .iter()
        .map(|r| {
            format!(
                "{} AS {}",
                expr_to_sql(&r.expr),
                r.alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_default()
            )
        })
        .collect();
    replace.sort();
    format!(
        "{base} except [{}] replace [{}]",
        except.join(","),
        replace.join(",")
    )
}

fn factors_of(from: &[TableWithJoins]) -> Vec<&TableFactor> {
    fn push<'f>(twj: &'f TableWithJoins, out: &mut Vec<&'f TableFactor>) {
        out.push(&twj.relation);
        if let TableFactor::NestedJoin { table, .. } = &twj.relation {
            push(table, out);
        }
        for Join { relation, .. } in &twj.joins {
            out.push(relation);
            if let TableFactor::NestedJoin { table, .. } = relation {
                push(table, out);
            }
        }
    }
    let mut out = Vec::new();
    for twj in from {
        push(twj, &mut out);
    }
    out
}

fn query_has_by_name_set_op(query: &Query) -> bool {
    fn body(b: &SetExpr) -> bool {
        match b {
            SetExpr::SetOperation {
                mode,
                corresponding,
                left,
                right,
                ..
            } => mode.is_some() || corresponding.is_some() || body(left) || body(right),
            SetExpr::Query(q) => query_has_by_name_set_op(q),
            _ => false,
        }
    }
    query
        .with
        .as_ref()
        .is_some_and(|w| w.ctes.iter().any(|c| query_has_by_name_set_op(&c.query)))
        || body(&query.body)
}

fn query_uses_pipes(query: &Query) -> bool {
    !query.pipes.is_empty()
        || query
            .with
            .as_ref()
            .is_some_and(|w| w.ctes.iter().any(|c| query_uses_pipes(&c.query)))
        || matches!(query.body, SetExpr::From(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::TableSchema;

    fn check(left: &str, right: &str) -> StarColumns {
        let l = kumosql_sql::parse_query(left).unwrap();
        let r = kumosql_sql::parse_query(right).unwrap();
        check_star_columns(&l, &r, None)
    }

    #[test]
    fn the_same_star_over_the_same_table_is_one_shared_list() {
        let got = check(
            "SELECT * FROM raw.events WHERE a = 1 AND b = 2",
            "SELECT * FROM raw.events WHERE b = 2 AND a = 1",
        );
        assert_eq!(got.tables, vec!["raw.events".to_string()]);
        assert!(got.refusal.is_none());
        assert_eq!(
            star_columns_subject(&got.texts()[0]).as_deref(),
            Some("raw.events")
        );
    }

    #[test]
    fn a_star_through_a_cte_and_a_derived_table_is_still_the_same_list() {
        let got = check(
            "WITH c AS (SELECT * FROM t) SELECT * FROM c WHERE a = 1",
            "SELECT * FROM (SELECT * FROM t) WHERE a = 1",
        );
        assert_eq!(got.tables, vec!["t".to_string()]);
    }

    #[test]
    fn identical_queries_assume_nothing() {
        assert_eq!(
            check("SELECT * FROM t", "SELECT * FROM t"),
            StarColumns::default()
        );
    }

    #[test]
    fn a_declared_table_is_left_to_the_declared_columns_premise() {
        let l = kumosql_sql::parse_query("SELECT * FROM t WHERE a = 1").unwrap();
        let r = kumosql_sql::parse_query("SELECT * FROM t WHERE 1 = 1 AND a = 1").unwrap();
        let schema = ProverSchema::new().with_table("t", TableSchema::new(["a", "b"]));
        assert_eq!(
            check_star_columns(&l, &r, Some(&schema)),
            StarColumns::default()
        );
        // a table with only declared facts has no declared column list
        let facts = ProverSchema::new().with_not_null("t", ["a"]);
        assert_eq!(check_star_columns(&l, &r, Some(&facts)).tables, vec!["t"]);
    }

    #[test]
    fn different_star_forms_are_refused() {
        for (left, right) in [
            ("SELECT * FROM t", "SELECT * EXCEPT (x) FROM t"),
            ("SELECT * EXCEPT (x) FROM t", "SELECT * EXCEPT (y) FROM t"),
            ("SELECT * FROM t", "SELECT * REPLACE (1 AS x) FROM t"),
            ("SELECT * FROM t", "SELECT t.* FROM t"),
            ("SELECT * FROM t", "SELECT a FROM t"),
        ] {
            let got = check(left, right);
            assert_eq!(
                got.refusal.as_ref().map(|r| r.code),
                Some("star_form_differs"),
                "{left} / {right}"
            );
            assert!(got.tables.is_empty());
        }
    }

    #[test]
    fn a_star_that_depends_on_the_column_list_is_refused() {
        for sql in [
            "SELECT * FROM t JOIN u USING (k)",
            "SELECT * FROM t NATURAL JOIN u",
            "SELECT * FROM t GROUP BY ALL",
            "SELECT AS STRUCT * FROM t",
            "SELECT * FROM t UNION ALL BY NAME SELECT * FROM u",
        ] {
            let other = format!("{sql} ");
            let l = kumosql_sql::parse_query(sql).unwrap();
            let r = kumosql_sql::parse_query(&format!("SELECT 1 AS one FROM ({other})")).unwrap();
            let got = check_star_columns(&l, &r, None);
            assert_eq!(
                got.refusal.as_ref().map(|r| r.code),
                Some("column_list_dependent"),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_pair_without_stars_has_nothing_to_say() {
        assert_eq!(
            check("SELECT a FROM t", "SELECT a FROM t WHERE TRUE"),
            StarColumns::default()
        );
    }
}
