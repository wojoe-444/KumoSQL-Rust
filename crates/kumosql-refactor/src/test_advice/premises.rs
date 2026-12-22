//! Typed premise keys: what one data check establishes, normalized so that the same premise met
//! by several producers merges into one recommendation.
//!
//! Producers that only expose [`Unlocker`] strings are read back by **round trip**: a split of
//! the assumption text is accepted only when the prover's own constructor
//! ([`Condition::unique`], [`Condition::not_null`], ...) rebuilds exactly that text and, when one
//! is given, exactly that check SQL. Anything else stays [`PremiseKey::Opaque`], keyed by its
//! text and SQL, and still merges with an identical premise from another producer.

use kumosql_contracts::fd::{FdContract, FdKind, NullSemantics, FD_CONTRACT_SCHEMA};
use kumosql_contracts::premise_assertion;
use kumosql_contracts::ContractAssertion;
use kumosql_prover::smt::{Condition, ConditionKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::RecommendationKind;

/// One premise, normalized: tables resolved and lower case, columns lower case, unique-key
/// columns sorted, foreign-key column pairs sorted by the child column.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PremiseKey {
    /// `columns` is unique in `table`.
    Unique { table: String, columns: Vec<String> },
    /// `column` of `table` is never `NULL`.
    NotNull { table: String, column: String },
    /// `column` of `table` never holds a FLOAT64 `NaN`.
    NotNan { table: String, column: String },
    /// Every row of `table` with `columns` set finds `parent` with `parent_columns`.
    ForeignKey {
        table: String,
        columns: Vec<String>,
        parent: String,
        parent_columns: Vec<String>,
    },
    /// `determinant` functionally determines `dependents` in `table`.
    Fd {
        table: String,
        determinant: Vec<String>,
        dependents: Vec<String>,
        /// Rows with a `NULL` determinant column are exempt (SQL `=` matching).
        #[serde(skip_serializing)]
        sql_matching: bool,
    },
    /// A premise KumoSQL cannot type, with the check the producer gave.
    Opaque {
        assumption: String,
        #[serde(skip_serializing)]
        check_sql: String,
    },
}

fn clean(name: &str) -> String {
    name.replace('`', "").trim().to_lowercase()
}

fn lower_all(columns: &[String]) -> Vec<String> {
    columns.iter().map(|c| clean(c)).collect()
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl PremiseKey {
    /// The key of a typed prover condition, its tables resolved with `resolve`.
    pub fn from_condition(condition: &Condition, resolve: &dyn Fn(&str) -> String) -> PremiseKey {
        let table = resolve(&clean(&condition.table));
        match condition.kind {
            ConditionKind::Unique => {
                let mut columns = lower_all(&condition.columns);
                columns.sort();
                columns.dedup();
                PremiseKey::Unique { table, columns }
            }
            ConditionKind::NotNull => PremiseKey::NotNull {
                table,
                column: clean(condition.columns.first().map(String::as_str).unwrap_or("")),
            },
            ConditionKind::NotNan => PremiseKey::NotNan {
                table,
                column: clean(condition.columns.first().map(String::as_str).unwrap_or("")),
            },
            ConditionKind::ForeignKey => {
                let mut pairs: Vec<(String, String)> = lower_all(&condition.columns)
                    .into_iter()
                    .zip(lower_all(&condition.parent_columns))
                    .collect();
                pairs.sort();
                let (columns, parent_columns) = pairs.into_iter().unzip();
                PremiseKey::ForeignKey {
                    table,
                    columns,
                    parent: resolve(&clean(condition.parent.as_deref().unwrap_or(""))),
                    parent_columns,
                }
            }
        }
    }

    /// An untyped premise: its text (any `(declared ...)` suffix dropped, whitespace collapsed)
    /// and its check SQL.
    pub fn opaque(text: &str, check_sql: &str) -> PremiseKey {
        let mut text = collapse(text);
        if let Some(i) = text.rfind(" (declared") {
            if text.ends_with(')') {
                text.truncate(i);
            }
        }
        PremiseKey::Opaque {
            assumption: text,
            check_sql: collapse(check_sql),
        }
    }

    /// The recommendation kind that checks this premise.
    pub fn kind(&self) -> RecommendationKind {
        match self {
            PremiseKey::Unique { .. } => RecommendationKind::UniquenessCheck,
            PremiseKey::NotNull { .. } | PremiseKey::NotNan { .. } => {
                RecommendationKind::NotNullCheck
            }
            PremiseKey::Fd { .. } => RecommendationKind::FdCheck,
            PremiseKey::ForeignKey { .. } | PremiseKey::Opaque { .. } => {
                RecommendationKind::ScopeCheck
            }
        }
    }

    /// A stable text of the key (its dedup identity).
    pub fn canonical(&self) -> String {
        match self {
            PremiseKey::Fd { sql_matching, .. } => format!(
                "{}|{}",
                serde_json::to_string(self).unwrap_or_default(),
                sql_matching
            ),
            PremiseKey::Opaque { check_sql, .. } => format!(
                "{}|{}",
                serde_json::to_string(self).unwrap_or_default(),
                check_sql
            ),
            _ => serde_json::to_string(self).unwrap_or_default(),
        }
    }

    /// The premise in words (identifiers only).
    pub fn title(&self) -> String {
        match self {
            PremiseKey::Unique { table, columns } => {
                format!("({}) is unique in {table}", columns.join(", "))
            }
            PremiseKey::NotNull { table, column } => format!("{table}.{column} is NOT NULL"),
            PremiseKey::NotNan { table, column } => format!("{table}.{column} is not NaN"),
            PremiseKey::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => format!(
                "{table}({}) references {parent}({})",
                columns.join(", "),
                parent_columns.join(", ")
            ),
            PremiseKey::Fd {
                table,
                determinant,
                dependents,
                ..
            } => format!(
                "({}) -> ({}) in {table}",
                determinant.join(", "),
                dependents.join(", ")
            ),
            PremiseKey::Opaque { assumption, .. } => assumption.clone(),
        }
    }

    /// The tables a check of this premise reads.
    pub fn tables(&self) -> usize {
        match self {
            PremiseKey::ForeignKey { .. } => 2,
            _ => 1,
        }
    }

    /// The read-only check: a query counting (or, for a functional dependency, listing) the rows
    /// that break the premise. `None` for an opaque premise the producer gave no SQL for.
    pub fn check_sql(&self) -> Option<String> {
        let sql = match self {
            PremiseKey::Unique { table, columns } => Condition::unique(table, columns).check_sql,
            PremiseKey::NotNull { table, column } => Condition::not_null(table, column).check_sql,
            PremiseKey::NotNan { table, column } => Condition::not_nan(table, column).check_sql,
            PremiseKey::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => Condition::foreign_key(table, columns, parent, parent_columns).check_sql,
            PremiseKey::Fd { .. } => self.fd_contract("t-check")?.violation_sql().ok()?,
            PremiseKey::Opaque { check_sql, .. } => check_sql.clone(),
        };
        (!sql.trim().is_empty()).then_some(sql)
    }

    /// The `entity` FD contract this premise states.
    fn fd_contract(&self, id: &str) -> Option<FdContract> {
        let PremiseKey::Fd {
            table,
            determinant,
            dependents,
            sql_matching,
        } = self
        else {
            return None;
        };
        let contract = FdContract {
            schema: FD_CONTRACT_SCHEMA.to_string(),
            id: id.to_string(),
            table: table.clone(),
            kind: FdKind::Entity,
            determinant: determinant.clone(),
            dependents: dependents.clone(),
            description: Some(format!(
                "Suggested by kumosql suggest-tests: a proof rests on this dependency. Run check_sql before saving. ({}) -> ({}) in {table}",
                determinant.join(", "),
                dependents.join(", ")
            )),
            null_semantics: if *sql_matching {
                NullSemantics::IgnoreNulls
            } else {
                NullSemantics::DistinctNulls
            },
            ..FdContract::default()
        };
        contract.validate().ok()?;
        Some(contract)
    }

    /// The contract or assertion to save once the check passes: `{format, schema, document,
    /// assertion}`. `None` for an opaque premise or names that are not plain identifiers.
    pub fn draft_contract(&self, id: &str) -> Option<Value> {
        let assertion = |a: Result<ContractAssertion, _>| a.ok().map(|a| assertion_json(&a));
        let (format, schema, document, assertion) = match self {
            PremiseKey::Unique { table, columns } => (
                "dataform_assertion",
                Value::Null,
                Value::Null,
                assertion(premise_assertion::unique_assertion(table, columns, id))?,
            ),
            PremiseKey::NotNull { table, column } => (
                "dataform_assertion",
                Value::Null,
                Value::Null,
                assertion(premise_assertion::not_null_assertion(table, column, id))?,
            ),
            PremiseKey::NotNan { table, column } => (
                "dataform_assertion",
                Value::Null,
                Value::Null,
                assertion(premise_assertion::not_nan_assertion(table, column, id))?,
            ),
            PremiseKey::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => (
                "dataform_assertion",
                Value::Null,
                Value::Null,
                assertion(premise_assertion::foreign_key_assertion(
                    table,
                    columns,
                    parent,
                    parent_columns,
                    id,
                ))?,
            ),
            PremiseKey::Fd { .. } => {
                let contract = self.fd_contract(&format!("suggested-{id}"))?;
                let document: Value = serde_json::from_str(&contract.to_json().ok()?).ok()?;
                (
                    "fd_contract",
                    json!(FD_CONTRACT_SCHEMA),
                    document,
                    assertion_json(&contract.dataform_assertion(None).ok()?),
                )
            }
            PremiseKey::Opaque { .. } => return None,
        };
        Some(
            json!({"format": format, "schema": schema, "document": document, "assertion": assertion}),
        )
    }

    /// Whether checking `self` also settles `other`: a unique key makes every superset of its
    /// columns unique in the same table.
    pub fn implies(&self, other: &PremiseKey) -> bool {
        match (self, other) {
            (
                PremiseKey::Unique { table, columns },
                PremiseKey::Unique {
                    table: t2,
                    columns: c2,
                },
            ) => table == t2 && columns.len() < c2.len() && columns.iter().all(|c| c2.contains(c)),
            _ => false,
        }
    }
}

/// A [`ContractAssertion`] as JSON.
pub fn assertion_json(a: &ContractAssertion) -> Value {
    json!({
        "contract_id": a.contract_id, "name": a.name, "file_name": a.file_name,
        "description": a.description, "sql": a.sql, "source": a.source,
    })
}

fn split_columns(text: &str) -> Vec<String> {
    text.split(", ").map(str::to_string).collect()
}

/// Every condition the prover could have written as `text`, checked by rebuilding it.
fn candidates(text: &str) -> Vec<Condition> {
    let mut out = Vec::new();
    let dots = |rest: &str| -> Vec<usize> { rest.match_indices('.').map(|(i, _)| i).collect() };
    if let Some(rest) = text.strip_suffix(" is NOT NULL") {
        for i in dots(rest) {
            out.push(Condition::not_null(&rest[..i], &rest[i + 1..]));
        }
    }
    if let Some(rest) = text.strip_suffix(" is not NaN") {
        for i in dots(rest) {
            out.push(Condition::not_nan(&rest[..i], &rest[i + 1..]));
        }
    }
    if let Some(rest) = text.strip_prefix('(') {
        for (i, _) in rest.match_indices(") is unique in ") {
            let columns = split_columns(&rest[..i]);
            let table = &rest[i + ") is unique in ".len()..];
            out.push(Condition::unique(table, &columns));
        }
    }
    if text.ends_with(')') {
        for (i, _) in text.match_indices(") references ") {
            let (left, right) = (&text[..i], &text[i + ") references ".len()..text.len() - 1]);
            if let (Some((table, cols)), Some((parent, pcols))) =
                (left.split_once('('), right.split_once('('))
            {
                out.push(Condition::foreign_key(
                    table,
                    &split_columns(cols),
                    parent,
                    &split_columns(pcols),
                ));
            }
        }
    }
    out.retain(|c| {
        c.text == text && !c.table.is_empty() && c.columns.iter().all(|c| !c.is_empty())
    });
    out
}

/// The typed condition behind an assumption, by round trip: the unique split whose rebuilt text
/// is `text` and, when `check_sql` is not empty, whose rebuilt check is `check_sql` (a text-only
/// match takes the split with the shortest column name, since columns hold no dots).
pub fn parse_condition(text: &str, check_sql: &str) -> Option<Condition> {
    let mut found = candidates(text.trim());
    if !check_sql.trim().is_empty() {
        let wanted = collapse(check_sql);
        found.retain(|c| collapse(&c.check_sql) == wanted);
        return (found.len() == 1).then(|| found.remove(0));
    }
    found.sort_by_key(|c| c.columns.iter().map(String::len).sum::<usize>());
    found.into_iter().next()
}

/// The condition behind a declared-fact premise (`... (declared key)`, `... is NOT NULL
/// (declared)`, `... (declared foreign key)`).
pub fn parse_declared(text: &str) -> Option<Condition> {
    let text = text.trim();
    let bare = text
        .strip_suffix(" (declared key)")
        .or_else(|| text.strip_suffix(" (declared)"))
        .or_else(|| text.strip_suffix(" (declared foreign key)"))?;
    parse_condition(bare, "")
}

/// The functional dependency behind a declared-FD premise
/// (`(a, b) -> (c) in t (declared functional dependency)`), when it has no scope.
pub fn parse_declared_fd(text: &str, resolve: &dyn Fn(&str) -> String) -> Option<PremiseKey> {
    let rest = text
        .trim()
        .strip_suffix(" (declared functional dependency)")?;
    let (rest, sql_matching) = match rest.strip_suffix(", determinant matched with SQL equality") {
        Some(r) => (r, true),
        None => (rest, false),
    };
    if rest.ends_with(" within the declared scope") {
        return None;
    }
    let rest = rest.strip_prefix('(')?;
    let (determinant, rest) = rest.split_once(") -> (")?;
    let (dependents, table) = rest.split_once(") in ")?;
    let determinant: Vec<String> = if determinant.is_empty() {
        Vec::new()
    } else {
        lower_all(&split_columns(determinant))
    };
    let dependents = lower_all(&split_columns(dependents));
    if determinant.is_empty() || dependents.is_empty() || table.is_empty() {
        return None;
    }
    Some(PremiseKey::Fd {
        table: resolve(&clean(table)),
        determinant,
        dependents,
        sql_matching,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(s: &str) -> String {
        s.to_string()
    }

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn every_condition_kind_round_trips_to_its_typed_key() {
        let conditions = [
            Condition::unique("p.raw.orders", &cols(&["region", "id"])),
            Condition::not_null("p.raw.orders", "id"),
            Condition::not_nan("p.raw.orders", "amount"),
            Condition::foreign_key("p.raw.orders", &cols(&["k"]), "p.raw.dim", &cols(&["id"])),
        ];
        for condition in conditions {
            let parsed = parse_condition(&condition.text, &condition.check_sql)
                .unwrap_or_else(|| panic!("{}", condition.text));
            assert_eq!(
                PremiseKey::from_condition(&parsed, &same),
                PremiseKey::from_condition(&condition, &same)
            );
        }
    }

    #[test]
    fn dotted_tables_and_multi_column_keys_parse() {
        let c = Condition::unique("proj-1.data_set.t", &cols(&["a", "b", "c"]));
        let parsed = parse_condition(&c.text, &c.check_sql).unwrap();
        assert_eq!(parsed.table, "proj-1.data_set.t");
        assert_eq!(parsed.columns, cols(&["a", "b", "c"]));
        let n = Condition::not_null("p.d.t", "col");
        let parsed = parse_condition(&n.text, "").unwrap();
        assert_eq!(
            (parsed.table.as_str(), parsed.columns[0].as_str()),
            ("p.d.t", "col")
        );
    }

    #[test]
    fn a_wrong_check_keeps_the_premise_opaque() {
        let c = Condition::unique("p.raw.orders", &cols(&["id"]));
        assert!(parse_condition(&c.text, "SELECT 1").is_none());
        assert!(parse_condition("rows arrive in order", "").is_none());
    }

    #[test]
    fn declared_premises_parse_without_their_suffix() {
        let c = parse_declared("(id) is unique in p.raw.orders (declared key)").unwrap();
        assert_eq!(c.kind, ConditionKind::Unique);
        let c = parse_declared("p.raw.orders.id is NOT NULL (declared)").unwrap();
        assert_eq!(c.kind, ConditionKind::NotNull);
        assert!(parse_declared("(id) is unique in p.raw.orders").is_none());
        let fd = parse_declared_fd(
            "(id) -> (name, tier) in p.raw.customers (declared functional dependency)",
            &same,
        )
        .unwrap();
        assert_eq!(fd.kind(), RecommendationKind::FdCheck);
        assert_eq!(fd.title(), "(id) -> (name, tier) in p.raw.customers");
        assert!(parse_declared_fd(
            "(id) -> (name) in t within the declared scope (declared functional dependency)",
            &same
        )
        .is_none());
    }

    #[test]
    fn unique_keys_ignore_column_order_and_foreign_keys_keep_pairs() {
        let a = PremiseKey::from_condition(&Condition::unique("T", &cols(&["b", "a"])), &same);
        let b = PremiseKey::from_condition(&Condition::unique("t", &cols(&["a", "b"])), &same);
        assert_eq!(a, b);
        let f1 = PremiseKey::from_condition(
            &Condition::foreign_key("c", &cols(&["y", "x"]), "p", &cols(&["py", "px"])),
            &same,
        );
        let PremiseKey::ForeignKey {
            columns,
            parent_columns,
            ..
        } = f1
        else {
            panic!()
        };
        assert_eq!(columns, cols(&["x", "y"]));
        assert_eq!(parent_columns, cols(&["px", "py"]));
    }

    #[test]
    fn a_unique_key_implies_its_supersets() {
        let id = PremiseKey::Unique {
            table: "t".into(),
            columns: cols(&["id"]),
        };
        let id_day = PremiseKey::Unique {
            table: "t".into(),
            columns: cols(&["day", "id"]),
        };
        assert!(id.implies(&id_day));
        assert!(!id_day.implies(&id));
        assert!(!id.implies(&id));
    }

    #[test]
    fn checks_and_drafts_are_read_only() {
        let keys = [
            PremiseKey::Unique {
                table: "p.raw.orders".into(),
                columns: cols(&["id"]),
            },
            PremiseKey::NotNull {
                table: "p.raw.orders".into(),
                column: "id".into(),
            },
            PremiseKey::Fd {
                table: "p.raw.customers".into(),
                determinant: cols(&["id"]),
                dependents: cols(&["name"]),
                sql_matching: false,
            },
        ];
        for key in keys {
            let sql = key.check_sql().unwrap();
            assert!(
                kumosql_sql::validate_generated_readonly_query(&sql).is_ok(),
                "{sql}"
            );
            let draft = key.draft_contract("t-0123456789abcdef").unwrap();
            let assertion_sql = draft["assertion"]["sql"].as_str().unwrap();
            assert!(kumosql_sql::validate_generated_readonly_query(assertion_sql).is_ok());
        }
        let fd = PremiseKey::Fd {
            table: "p.raw.customers".into(),
            determinant: cols(&["id"]),
            dependents: cols(&["name"]),
            sql_matching: true,
        };
        let draft = fd.draft_contract("t-0").unwrap();
        assert_eq!(draft["schema"], "kumosql/fd-contract/v1");
        let text = serde_json::to_string(&draft["document"]).unwrap();
        let parsed = FdContract::from_json(&text).unwrap();
        assert_eq!(parsed.null_semantics, NullSemantics::IgnoreNulls);
        assert!(PremiseKey::opaque("x", "").draft_contract("t").is_none());
    }
}
