//! Inclusion facts: what the prover may assume about which rows of one table appear in another.
//!
//! An [`InclusionFact`] says "every row of the **child** table that is in the child's scope has a
//! matching row among the parent rows that are in the parent's scope". It is the prover-side
//! reading of `kumosql-facts`' `InclusionFact`, in plain SQL text so the prover stays independent
//! of the fact model:
//!
//! * **Scopes.** `child_filter` and `parent_filter` are boolean SQL expressions over the columns of
//!   their own table (unqualified). A row is in scope when the filter is `TRUE`. Filtering the
//!   child keeps the fact; filtering the parent may destroy it, so the two sides are separate.
//! * **Matching.** Under [`InclusionMatching::Sql`] a child tuple with a `NULL` is exempt (and
//!   matches nothing): the `MATCH SIMPLE` reading of a foreign key. Under
//!   [`InclusionMatching::NullSafe`] a `NULL` child value needs an identical `NULL` in the parent.
//!   A join written with `=` never matches a `NULL`, so for such a join both readings give a
//!   guarantee only for child rows whose key columns are non-`NULL`.
//! * **Multiplicity.** [`InclusionMultiplicity::Set`] says each child tuple occurs at least once in
//!   the parent. [`InclusionMultiplicity::Bag`] additionally bounds how often the child may repeat
//!   it. Neither says the parent tuple is **unique**: removing a join that could multiply rows
//!   needs a separate unique key on the parent.
//!
//! The canonicalizer reads these facts only for the rewrites it proves from them (see the module
//! documentation of `canonical`): `LEFT JOIN` to `INNER JOIN`, collapsing `EXISTS` / `IN`
//! sub-queries, and removing a bridge table that no output reads. Every use is listed in the
//! result's assumptions together with the exact premises it needs.
//!
//! A fact is *declared*: nothing here checks that it holds. [`InclusionFact::violation_sql`]
//! gives the query that returns no rows exactly when it does.

use kumosql_sql::ast::{Expr, Visitor};
use serde::{Deserialize, Serialize};

use crate::schema::{normalize_table_key, ProverSchema};

/// How `NULL` key values compare. See the [module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InclusionMatching {
    /// SQL `=`: a child tuple containing `NULL` is exempt.
    #[default]
    Sql,
    /// `IS NOT DISTINCT FROM`: `NULL` matches `NULL`.
    NullSafe,
}

/// Whether the child's multiplicity is bounded. See the [module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InclusionMultiplicity {
    /// Each child tuple occurs at least once in the parent.
    #[default]
    Set,
    /// Each tuple occurs in the child at most as often as in the parent (implies `Set`).
    Bag,
}

/// Every in-scope child row has a matching in-scope parent row. See the [module](self).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InclusionFact {
    /// The child table, as a lower-case dotted key.
    pub child: String,
    /// The child key columns, matched positionally with `parent_columns`.
    pub child_columns: Vec<String>,
    /// The child rows the fact is about: a boolean SQL expression over the child's columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_filter: Option<String>,
    /// The parent table, as a lower-case dotted key.
    pub parent: String,
    /// The parent key columns.
    pub parent_columns: Vec<String>,
    /// The parent rows the fact is about: a boolean SQL expression over the parent's columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_filter: Option<String>,
    /// How `NULL` keys compare.
    #[serde(default)]
    pub matching: InclusionMatching,
    /// Set inclusion or bag containment.
    #[serde(default)]
    pub multiplicity: InclusionMultiplicity,
    /// Where the fact came from (an evidence label), for explanations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl InclusionFact {
    /// `child(child_columns)` is included in `parent(parent_columns)`, both sides unfiltered,
    /// under SQL matching and set semantics.
    pub fn new<C: AsRef<str>, P: AsRef<str>>(
        child: &str,
        child_columns: impl IntoIterator<Item = C>,
        parent: &str,
        parent_columns: impl IntoIterator<Item = P>,
    ) -> Self {
        InclusionFact {
            child: normalize_table_key(child),
            child_columns: child_columns
                .into_iter()
                .map(|c| c.as_ref().to_lowercase())
                .collect(),
            child_filter: None,
            parent: normalize_table_key(parent),
            parent_columns: parent_columns
                .into_iter()
                .map(|c| c.as_ref().to_lowercase())
                .collect(),
            parent_filter: None,
            matching: InclusionMatching::Sql,
            multiplicity: InclusionMultiplicity::Set,
            label: None,
        }
    }

    /// Limit the fact to the child rows for which `filter` is `TRUE`.
    pub fn with_child_filter(mut self, filter: impl Into<String>) -> Self {
        self.child_filter = Some(filter.into());
        self
    }

    /// Limit the fact to inclusion into the parent rows for which `filter` is `TRUE`.
    pub fn with_parent_filter(mut self, filter: impl Into<String>) -> Self {
        self.parent_filter = Some(filter.into());
        self
    }

    pub fn with_matching(mut self, matching: InclusionMatching) -> Self {
        self.matching = matching;
        self
    }

    pub fn with_multiplicity(mut self, multiplicity: InclusionMultiplicity) -> Self {
        self.multiplicity = multiplicity;
        self
    }

    /// Name the evidence the fact rests on; it appears in the assumptions.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// The `(child column, parent column)` pairs.
    pub fn pairs(&self) -> Vec<(String, String)> {
        self.child_columns
            .iter()
            .cloned()
            .zip(self.parent_columns.iter().cloned())
            .collect()
    }

    /// Checks the fact is well formed: matching arities, no repeated column, and filters the
    /// prover can use soundly (one boolean expression over unqualified columns, with no
    /// sub-query, aggregate, window or non-deterministic call).
    pub fn validate(&self) -> Result<(), String> {
        if self.child_columns.is_empty() || self.child_columns.len() != self.parent_columns.len() {
            return Err(format!(
                "an inclusion needs the same non-zero number of child and parent columns (got {} and {})",
                self.child_columns.len(),
                self.parent_columns.len()
            ));
        }
        for (side, columns) in [
            ("child", &self.child_columns),
            ("parent", &self.parent_columns),
        ] {
            let mut seen = std::collections::HashSet::new();
            if !columns.iter().all(|c| seen.insert(c.as_str())) {
                return Err(format!("a {side} column repeats in the inclusion"));
            }
        }
        for (side, filter) in [
            ("child", &self.child_filter),
            ("parent", &self.parent_filter),
        ] {
            if let Some(text) = filter {
                parse_filter(text).map_err(|e| format!("the {side} filter: {e}"))?;
            }
        }
        Ok(())
    }

    /// The fact in words, as the proofs that rest on it quote it.
    pub fn describe(&self) -> String {
        let side = |table: &str, filter: &Option<String>, columns: &[String]| {
            let scope = filter
                .as_ref()
                .map(|f| format!(" where {f}"))
                .unwrap_or_default();
            format!("{table}{scope} ({})", columns.join(", "))
        };
        let mut text = format!(
            "{} is included in {} ({} inclusion, {} matching)",
            side(&self.child, &self.child_filter, &self.child_columns),
            side(&self.parent, &self.parent_filter, &self.parent_columns),
            match self.multiplicity {
                InclusionMultiplicity::Set => "set",
                InclusionMultiplicity::Bag => "bag",
            },
            match self.matching {
                InclusionMatching::Sql => "SQL",
                InclusionMatching::NullSafe => "NULL-safe",
            }
        );
        if let Some(label) = &self.label {
            text.push_str(&format!(" [{label}]"));
        }
        text
    }

    /// A query that returns the child key tuples that violate the fact, no rows exactly when the
    /// fact holds. The multiplicity bound of a bag inclusion is not checked: only the set part
    /// is (a weaker check than the fact says, never a stronger one).
    pub fn violation_sql(&self) -> String {
        self.violation_sql_for(&self.child, &self.parent)
    }

    /// [`violation_sql`](Self::violation_sql) with other table spellings (as the tables are named
    /// in a particular database).
    pub fn violation_sql_for(&self, child: &str, parent: &str) -> String {
        let quote = crate::util::quote_ident;
        let select_list: Vec<String> = self
            .child_columns
            .iter()
            .map(|c| format!("c.{}", quote(c)))
            .collect();
        let mut conditions: Vec<String> = Vec::new();
        if let Some(f) = &self.child_filter {
            conditions.push(format!("({f})"));
        }
        let null_safe = self.matching == InclusionMatching::NullSafe;
        if !null_safe {
            for c in &self.child_columns {
                conditions.push(format!("c.{} IS NOT NULL", quote(c)));
            }
        }
        let on: Vec<String> = self
            .child_columns
            .iter()
            .zip(&self.parent_columns)
            .map(|(c, p)| {
                if null_safe {
                    format!("c.{} IS NOT DISTINCT FROM p.{}", quote(c), quote(p))
                } else {
                    format!("c.{} = p.{}", quote(c), quote(p))
                }
            })
            .collect();
        let parent_rows = match &self.parent_filter {
            Some(f) => format!(
                "(SELECT * FROM {} WHERE ({f}))",
                crate::util::quote_path(parent)
            ),
            None => crate::util::quote_path(parent),
        };
        conditions.push(format!(
            "NOT EXISTS (SELECT 1 FROM {parent_rows} AS p WHERE {})",
            on.join(" AND ")
        ));
        format!(
            "SELECT {} FROM {} AS c WHERE {}",
            select_list.join(", "),
            crate::util::quote_path(child),
            conditions.join(" AND ")
        )
    }
}

/// Parse a scope filter and check the prover can use it.
pub(crate) fn parse_filter(text: &str) -> Result<Expr, String> {
    let expr = kumosql_sql::parse_expr(text).map_err(|e| format!("does not parse: {e}"))?;
    struct Check {
        problem: Option<&'static str>,
    }
    impl Visitor for Check {
        fn visit_expr(&mut self, e: &Expr) {
            let problem = match e {
                Expr::CompoundIdentifier(_) => Some("columns must be unqualified"),
                Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::ArraySubquery(_)
                | Expr::InSubquery { .. } => Some("sub-queries are not supported"),
                Expr::Parameter(_) => Some("parameters are not supported"),
                Expr::Function(_) => None,
                _ => None,
            };
            if self.problem.is_none() {
                self.problem = problem;
            }
        }
    }
    let mut check = Check { problem: None };
    kumosql_sql::ast::walk_expr(&expr, &mut check);
    if let Some(p) = check.problem {
        return Err(p.to_string());
    }
    if crate::util::contains_aggregate(&expr) || crate::util::contains_window(&expr) {
        return Err("aggregates and windows are not supported".to_string());
    }
    let nondeterminism = crate::volatile::scan_expr(&expr);
    if !nondeterminism.per_row.is_empty()
        || !nondeterminism.stable.is_empty()
        || !nondeterminism.routines.is_empty()
        || !nondeterminism.blocking().is_empty()
    {
        return Err("only deterministic built-in functions are supported".to_string());
    }
    Ok(expr)
}

/// An inclusion the canonicalizer may use between two tables, with the premise text.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub fact: InclusionFact,
    /// The assumption the use of this fact adds to a proof.
    pub premise: String,
}

/// The facts of `schema` that include `child_key` into `parent_key` (both resolved keys):
/// declared inclusions and foreign keys. A foreign key is the unfiltered, set, SQL-matching
/// inclusion into the whole parent.
pub(crate) fn candidates(
    schema: &ProverSchema,
    child_key: &str,
    parent_key: &str,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for fact in &schema.inclusions {
        if schema.resolve_key(&fact.child).as_deref() == Some(child_key)
            && schema.resolve_key(&fact.parent).as_deref() == Some(parent_key)
            && fact.validate().is_ok()
        {
            out.push(Candidate {
                premise: format!("{} (declared)", fact.describe()),
                fact: fact.clone(),
            });
        }
    }
    if let Some(table) = schema.tables.get(child_key) {
        for fk in &table.foreign_keys {
            if schema.resolve_key(&fk.parent).as_deref() != Some(parent_key) {
                continue;
            }
            let fact = InclusionFact::new(child_key, &fk.columns, parent_key, &fk.parent_columns);
            if fact.validate().is_ok() {
                out.push(Candidate {
                    premise: format!(
                        "{child_key}({}) references {parent_key}({}) (declared foreign key)",
                        fk.columns.join(", "),
                        fk.parent_columns.join(", ")
                    ),
                    fact,
                });
            }
        }
    }
    out
}

/// The declared inclusions whose child is the table `name` resolves to in `schema`.
pub(crate) fn for_child(schema: &ProverSchema, name: &str) -> Vec<InclusionFact> {
    let Some(key) = schema.resolve_key(name) else {
        return Vec::new();
    };
    schema
        .inclusions
        .iter()
        .filter(|f| schema.resolve_key(&f.child).as_deref() == Some(key.as_str()))
        .filter(|f| f.validate().is_ok())
        .cloned()
        .collect()
}

/// Whether `db` satisfies `fact`, with the tables named `child` and `parent` in the database.
/// `None` when the evaluator cannot run the check.
pub fn holds_in(
    fact: &InclusionFact,
    child: &str,
    parent: &str,
    db: &crate::eval::Database,
) -> Option<bool> {
    crate::eval::evaluate_sql(&fact.violation_sql_for(child, parent), db)
        .ok()
        .map(|r| r.rows.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_scopes_matching_and_multiplicity() {
        let fact = InclusionFact::new("orders", ["cust_id"], "sales.customers", ["id"])
            .with_child_filter("status = 'open'")
            .with_parent_filter("active")
            .with_multiplicity(InclusionMultiplicity::Bag)
            .with_matching(InclusionMatching::NullSafe);
        assert_eq!(
            fact.describe(),
            "orders where status = 'open' (cust_id) is included in sales.customers where active (id) (bag inclusion, NULL-safe matching)"
        );
        assert!(fact.validate().is_ok());
    }

    #[test]
    fn rejects_filters_the_prover_cannot_use_soundly() {
        let base = InclusionFact::new("c", ["a"], "p", ["a"]);
        for bad in [
            "p.active",
            "x IN (SELECT 1)",
            "RAND() < 0.5",
            "COUNT(*) > 1",
            "a >",
        ] {
            assert!(
                base.clone().with_parent_filter(bad).validate().is_err(),
                "{bad}"
            );
        }
        assert!(base
            .clone()
            .with_parent_filter("active AND region IN ('eu', 'us')")
            .validate()
            .is_ok());
        assert!(InclusionFact::new("c", ["a", "b"], "p", ["a"])
            .validate()
            .is_err());
        assert!(InclusionFact::new("c", ["a", "a"], "p", ["a", "b"])
            .validate()
            .is_err());
    }

    #[test]
    fn violation_sql_means_the_fact() {
        use crate::eval::{Database, Table};
        use crate::value::Value;
        let fact = InclusionFact::new("child", ["k"], "parent", ["k"])
            .with_parent_filter("active = TRUE")
            .with_child_filter("kind = 'a'");
        let mut db = Database::new();
        let child = |rows: Vec<Vec<Value>>| Table {
            columns: vec!["k".into(), "kind".into()],
            rows,
        };
        let parent = |rows: Vec<Vec<Value>>| Table {
            columns: vec!["k".into(), "active".into()],
            rows,
        };
        let int = Value::Int;
        let s = |t: &str| Value::Str(t.into());
        // a matching active parent row
        db.insert("child", child(vec![vec![int(1), s("a")]]));
        db.insert("parent", parent(vec![vec![int(1), Value::Bool(true)]]));
        assert_eq!(holds_in(&fact, "child", "parent", &db), Some(true));
        // the only parent row is inactive: the scoped fact fails
        db.insert("parent", parent(vec![vec![int(1), Value::Bool(false)]]));
        assert_eq!(holds_in(&fact, "child", "parent", &db), Some(false));
        // a child row outside its scope is exempt
        db.insert("child", child(vec![vec![int(1), s("b")]]));
        assert_eq!(holds_in(&fact, "child", "parent", &db), Some(true));
        // a NULL key is exempt under SQL matching, not under NULL-safe matching
        db.insert("child", child(vec![vec![Value::Null, s("a")]]));
        db.insert("parent", parent(vec![vec![int(1), Value::Bool(true)]]));
        assert_eq!(holds_in(&fact, "child", "parent", &db), Some(true));
        let null_safe = fact.clone().with_matching(InclusionMatching::NullSafe);
        assert_eq!(holds_in(&null_safe, "child", "parent", &db), Some(false));
    }
}
