//! Where the columns of the tables a rewrite search reads but does not rewrite come from.
//!
//! The minimizer needs the column names of every table it only reads: a source, or an upstream
//! action it leaves as written. They come from, in this order of precedence:
//!
//! 1. **declared**: the caller's schema (`--schema`), or a schema the project's own files declare;
//! 2. **compiled**: the columns the project analysis works out for an action the compiled graph
//!    resolved (`--compiled`), or for a table such an action's script defines;
//! 3. **inferred**: the columns the analysis works out from the SQL of an upstream action, or
//!    from a `CREATE TABLE` the loaded SQL holds, when no graph resolved it.
//!
//! Only column **names** move from the last two. A compiled or inferred list never becomes a
//! unique key or a NOT NULL column: such a spec carries an `origin` marker, and
//! `table_minimizer` ignores any `key` or `not_null` a marked spec holds. A table with no list
//! from any of these is `unknown`: the search treats its columns as unknown, as it always did.
//!
//! The origins are counted per table the search reads and does not rewrite and reported as
//! `column_sources: {declared, compiled, inferred, unknown}`. Nothing here reads a file or
//! writes one; the lists come from the loaded [`Pipeline`].

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{Pipeline, SchemaOrigin};
use serde::Serialize;
use serde_json::{json, Map, Value};

/// The key of a source spec that says where its columns came from (see [`ColumnOrigin`]).
pub const ORIGIN_KEY: &str = "origin";

/// Where a table's column list came from (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColumnOrigin {
    Declared,
    Compiled,
    Inferred,
}

impl ColumnOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnOrigin::Declared => "declared",
            ColumnOrigin::Compiled => "compiled",
            ColumnOrigin::Inferred => "inferred",
        }
    }

    /// The origin a source spec names, when it names one. A spec without a marker is declared.
    pub fn of_spec(spec: &Value) -> ColumnOrigin {
        match spec.get(ORIGIN_KEY).and_then(Value::as_str) {
            Some("compiled") => ColumnOrigin::Compiled,
            Some("inferred") => ColumnOrigin::Inferred,
            _ => ColumnOrigin::Declared,
        }
    }

    /// Whether a spec of this origin may state unique keys and NOT NULL columns the prover can
    /// assume. Only a declaration may.
    pub fn states_facts(self) -> bool {
        self == ColumnOrigin::Declared
    }
}

/// How many tables the search read without rewriting had their columns from each origin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ColumnSources {
    pub declared: usize,
    pub compiled: usize,
    pub inferred: usize,
    pub unknown: usize,
}

impl ColumnSources {
    /// Count one table with this origin (`None`: no column list).
    pub fn note(&mut self, origin: Option<ColumnOrigin>) {
        match origin {
            Some(ColumnOrigin::Declared) => self.declared += 1,
            Some(ColumnOrigin::Compiled) => self.compiled += 1,
            Some(ColumnOrigin::Inferred) => self.inferred += 1,
            None => self.unknown += 1,
        }
    }

    pub fn total(&self) -> usize {
        self.declared + self.compiled + self.inferred + self.unknown
    }

    pub fn to_json(&self) -> Value {
        json!({
            "declared": self.declared, "compiled": self.compiled,
            "inferred": self.inferred, "unknown": self.unknown,
        })
    }
}

/// A source spec for column names that are not a declaration: it states no key and no NOT NULL
/// column, and says where the names came from.
pub fn names_spec(columns: &[String], origin: ColumnOrigin) -> Value {
    debug_assert!(!origin.states_facts());
    json!({"columns": columns, ORIGIN_KEY: origin.as_str()})
}

/// A complete column list the project analysis knows for a table, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownColumns {
    pub columns: Vec<String>,
    pub origin: ColumnOrigin,
}

/// Every table whose full column list the project analysis knows beyond the declared schema, by
/// the table's key folded to lower case.
///
/// A model counts when its outputs are all named (no `*` is left unexpanded). A table no model
/// writes counts when the analysis expanded a `*` over it from a script's `CREATE TABLE`. An
/// action the compiled graph resolved gives `compiled` columns; the rest `inferred`. Declared
/// schemas and a warehouse snapshot are the caller's own facts and are left out: they win anyway.
pub fn known_columns(pipeline: &Pipeline) -> BTreeMap<String, KnownColumns> {
    let mut out: BTreeMap<String, KnownColumns> = BTreeMap::new();
    for key in pipeline.models.keys() {
        let columns = pipeline.output_columns(key);
        if columns.is_empty() || columns.iter().any(|c| c == "*") {
            continue;
        }
        let origin = if pipeline.compiled_keys.contains(key) {
            ColumnOrigin::Compiled
        } else {
            ColumnOrigin::Inferred
        };
        out.insert(key.to_lowercase(), KnownColumns { columns, origin });
    }
    for (reader, expansions) in pipeline.schema_expansions() {
        for expansion in expansions {
            let lower = expansion.table.to_lowercase();
            if expansion.columns.is_empty()
                || pipeline.models.keys().any(|k| k.to_lowercase() == lower)
                || out.contains_key(&lower)
            {
                continue;
            }
            let origin = match expansion.origin {
                // already a declaration: the caller's schema or the project's own files
                SchemaOrigin::Declared | SchemaOrigin::Snapshot | SchemaOrigin::Model => continue,
                SchemaOrigin::Script => {
                    if pipeline.compiled_keys.contains(reader) {
                        ColumnOrigin::Compiled
                    } else {
                        ColumnOrigin::Inferred
                    }
                }
            };
            out.insert(
                lower,
                KnownColumns {
                    columns: expansion.columns.clone(),
                    origin,
                },
            );
        }
    }
    out
}

/// The key of `specs` that names the same table as `key` once case is ignored.
fn same_table(specs: &Map<String, Value>, key: &str) -> Option<String> {
    kumosql_core::names::find(specs.keys().map(String::as_str), key).map(str::to_string)
}

/// Whether a spec lists columns of its own.
fn lists_columns(spec: &Value) -> bool {
    match spec {
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => match map.get("columns") {
            Some(Value::Array(items)) => !items.is_empty(),
            Some(Value::Object(columns)) => !columns.is_empty(),
            Some(_) => false,
            None => !map.is_empty() && !map.contains_key("key") && !map.contains_key("not_null"),
        },
        _ => false,
    }
}

/// Complete the column lists of `sources` for the tables `reads` the search reads without
/// rewriting, from `known`, and count where each table's columns came from.
///
/// A table that already has a spec with columns is `declared` and left as it is. One without is
/// given the compiled or inferred names `known` holds, as a marked spec (see [`names_spec`]).
/// The rest are `unknown`. `reads` are table keys as the pipeline spells them; the order of
/// `reads` does not change the result.
pub fn complete_sources(
    sources: &mut Map<String, Value>,
    reads: &BTreeSet<String>,
    known: &BTreeMap<String, KnownColumns>,
) -> ColumnSources {
    let mut counts = ColumnSources::default();
    for table in reads {
        if let Some(existing) = same_table(sources, table) {
            if lists_columns(&sources[&existing]) {
                counts.note(Some(ColumnOrigin::of_spec(&sources[&existing])));
                continue;
            }
        }
        match known.get(&table.to_lowercase()) {
            Some(found) if same_table(sources, table).is_none() => {
                sources.insert(table.clone(), names_spec(&found.columns, found.origin));
                counts.note(Some(found.origin));
            }
            _ => counts.note(None),
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(entries: &[(&str, &[&str], ColumnOrigin)]) -> BTreeMap<String, KnownColumns> {
        entries
            .iter()
            .map(|(k, c, o)| {
                (
                    k.to_lowercase(),
                    KnownColumns {
                        columns: c.iter().map(|c| c.to_string()).collect(),
                        origin: *o,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_declared_list_wins_and_the_rest_come_in_order_of_origin() {
        let mut sources: Map<String, Value> =
            serde_json::from_value(json!({"raw.a": {"columns": {"id": "INT64"}, "key": ["id"]}}))
                .unwrap();
        let reads: BTreeSet<String> = ["raw.a", "raw.b", "RAW.C", "raw.d"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let known = known(&[
            ("raw.a", &["other"], ColumnOrigin::Compiled),
            ("raw.b", &["x", "y"], ColumnOrigin::Compiled),
            ("raw.c", &["z"], ColumnOrigin::Inferred),
        ]);
        let counts = complete_sources(&mut sources, &reads, &known);
        assert_eq!(
            counts,
            ColumnSources {
                declared: 1,
                compiled: 1,
                inferred: 1,
                unknown: 1
            }
        );
        // the declaration is untouched, including its key
        assert_eq!(sources["raw.a"]["key"], json!(["id"]));
        assert_eq!(sources["raw.b"]["origin"], "compiled");
        assert_eq!(sources["RAW.C"]["origin"], "inferred");
        assert!(!sources.contains_key("raw.d"));
    }

    #[test]
    fn names_never_state_a_key_or_a_not_null_column() {
        let spec = names_spec(&["id".into()], ColumnOrigin::Inferred);
        assert!(spec.get("key").is_none() && spec.get("not_null").is_none());
        assert!(!ColumnOrigin::of_spec(&spec).states_facts());
        assert!(ColumnOrigin::of_spec(&json!({"columns": ["id"]})).states_facts());
    }

    #[test]
    fn a_spec_with_facts_but_no_columns_is_left_alone() {
        let mut sources: Map<String, Value> =
            serde_json::from_value(json!({"raw.a": {"key": ["id"]}})).unwrap();
        let reads: BTreeSet<String> = ["raw.a".to_string()].into();
        let known = known(&[("raw.a", &["id"], ColumnOrigin::Inferred)]);
        let counts = complete_sources(&mut sources, &reads, &known);
        assert_eq!(counts.unknown, 1);
        assert_eq!(sources["raw.a"], json!({"key": ["id"]}));
    }
}
