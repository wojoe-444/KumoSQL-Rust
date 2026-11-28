//! The grain a project, its docs or its Malloy models state for a table.
//!
//! A warehouse table (a Dataform declaration, or a table no file mentions) has no query to read a
//! grain from. Something else may still say which columns identify a row. Each source is a
//! *claim* that keeps where it came from, in this order of trust (the first that exists for a
//! table wins; with several keys at one level the shortest stands):
//!
//! 0. **assume**: a grain the caller assumes (`--assume-grain`);
//! 1. **config**: a declaration's `assertions: { uniqueKey: [...] }` or a `uniqueKey` list in
//!    `declare({...})` (`Pipeline::source_unique_keys`);
//! 2. **assertion**: an assertion that is exactly Dataform's duplicate-key check,
//!    `SELECT k FROM t GROUP BY k HAVING COUNT(*) > 1`;
//! 3. **malloy**: `primary_key` of a Malloy source built on `table('dataset.table')`;
//! 4. **docs**: a `Primary key: a, b` line or a primary-key column in Markdown docs.
//!
//! Every claim is something somebody wrote, not something checked against data: answers show it
//! as declared, with its origin.

use std::collections::BTreeMap;

use kumosql_pipeline::docs_keys::DocKey;
use kumosql_pipeline::malloy::MalloyKey;
use kumosql_pipeline::{ModelKind, Pipeline};
use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};

use crate::table_profile::{DeclaredGrain, DeclaredGrains};

/// The kind of a claim, most trusted first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Assume,
    Config,
    Assertion,
    Malloy,
    Docs,
}

impl ClaimKind {
    pub fn rank(self) -> u8 {
        match self {
            ClaimKind::Assume => 0,
            ClaimKind::Config => 1,
            ClaimKind::Assertion => 2,
            ClaimKind::Malloy => 3,
            ClaimKind::Docs => 4,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ClaimKind::Assume => "assume",
            ClaimKind::Config => "config",
            ClaimKind::Assertion => "assertion",
            ClaimKind::Malloy => "malloy",
            ClaimKind::Docs => "docs",
        }
    }
}

/// One statement of a table's grain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrainClaim {
    /// The project's table key when the table is in the project, else the name as written.
    pub table: String,
    pub keys: Vec<String>,
    /// What states it, in words: `declared uniqueKey in the declaration of orders`.
    pub origin: String,
    pub kind: ClaimKind,
    pub in_project: bool,
}

impl GrainClaim {
    pub fn rank(&self) -> u8 {
        self.kind.rank()
    }
}

fn shortest(candidates: &[Vec<String>]) -> Vec<String> {
    candidates
        .iter()
        .min_by_key(|k| {
            let distinct: std::collections::BTreeSet<String> =
                k.iter().map(|c| c.to_lowercase()).collect();
            (
                distinct.len(),
                k.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>(),
            )
        })
        .cloned()
        .unwrap_or_default()
}

/// `(table key, columns)` when `query` is exactly a duplicate-key check, else `None`.
///
/// The shape is `SELECT ... FROM one_table GROUP BY c1, c2 HAVING COUNT(*) > 1` (`COUNT(1)`,
/// `COUNT(c)` and `>= 2` read the same). Any WHERE, join, QUALIFY, LIMIT or DISTINCT makes the
/// claim about a subset of the rows, so it is not read.
pub fn assertion_key(pipeline: &Pipeline, query: &Query) -> Option<(String, Vec<String>)> {
    if query.with.is_some() || query.limit.is_some() || !query.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    if select.where_clause.is_some()
        || select.qualify.is_some()
        || select.distinct
        || !select.window.is_empty()
        || select.from.len() != 1
        || !select.from[0].joins.is_empty()
    {
        return None;
    }
    let TableFactor::Table { name, .. } = &select.from[0].relation else {
        return None;
    };
    let Some(GroupBy::Items(items)) = &select.group_by else {
        return None;
    };
    let having = select.having.as_ref()?;
    let mut columns = Vec::new();
    for item in items {
        let GroupByItem::Expr(e) = item else {
            return None;
        };
        let parts = crate::sqlutil::column_parts(e.unnested())?;
        if matches!(e.unnested(), Expr::FieldAccess { .. }) {
            return None;
        }
        columns.push(parts.last()?.clone());
    }
    let Expr::BinaryOp { left, op, right } = having.unnested() else {
        return None;
    };
    let threshold = match op {
        BinaryOperator::Gt => "1",
        BinaryOperator::GtEq => "2",
        _ => return None,
    };
    let Expr::Function(count) = left.unnested() else {
        return None;
    };
    if count.upper_name() != "COUNT" || count.distinct || count.over.is_some() {
        return None;
    }
    if !matches!(right.unnested(), Expr::Literal(Literal::Int(t)) if t == threshold) {
        return None;
    }
    if columns.is_empty() {
        return None;
    }
    let key = pipeline.resolve(&name.parts().join("."))?;
    let mut unique: Vec<String> = Vec::new();
    for c in columns {
        if !unique.contains(&c) {
            unique.push(c);
        }
    }
    Some((key, unique))
}

/// Every claim the project, the Malloy sources and the docs make, unordered. `resolve` turns a
/// table text into a project key.
pub fn collect(
    pipeline: &Pipeline,
    resolve: &dyn Fn(&str) -> Option<String>,
    docs: &[DocKey],
    malloy: &[MalloyKey],
) -> Vec<GrainClaim> {
    let mut claims = Vec::new();
    for (key, keys) in &pipeline.source_unique_keys {
        let usable: Vec<Vec<String>> = keys.iter().filter(|k| !k.is_empty()).cloned().collect();
        if !usable.is_empty() && pipeline.sources.contains_key(key) {
            claims.push(GrainClaim {
                table: key.clone(),
                keys: shortest(&usable),
                origin: format!(
                    "declared uniqueKey in the declaration of {}",
                    key.rsplit('.').next().unwrap_or(key)
                ),
                kind: ClaimKind::Config,
                in_project: true,
            });
        }
    }
    for (model_key, model) in &pipeline.models {
        if model.kind != ModelKind::Assertion || model.disabled {
            continue;
        }
        let Some(query) = pipeline.model_query(model_key) else {
            continue;
        };
        if let Some((table, keys)) = assertion_key(pipeline, query) {
            let label = model.path.clone().unwrap_or_else(|| {
                model_key
                    .rsplit('.')
                    .next()
                    .unwrap_or(model_key)
                    .to_string()
            });
            claims.push(GrainClaim {
                table,
                keys,
                origin: format!("duplicate-key assertion {label}"),
                kind: ClaimKind::Assertion,
                in_project: true,
            });
        }
    }
    for item in malloy {
        let key = resolve(&item.table);
        claims.push(GrainClaim {
            in_project: key.is_some(),
            table: key.unwrap_or_else(|| item.table.clone()),
            keys: vec![item.column.clone()],
            origin: format!(
                "Malloy primary_key in {} (source {})",
                item.file, item.source
            ),
            kind: ClaimKind::Malloy,
        });
    }
    for item in docs {
        let Some((table, in_project)) = doc_table(&item.table_text, resolve) else {
            continue;
        };
        claims.push(GrainClaim {
            table,
            keys: item.columns.clone(),
            origin: format!(
                "primary key in docs file {} (section {})",
                item.file, item.section
            ),
            kind: ClaimKind::Docs,
            in_project,
        });
    }
    claims
}

/// A claim the caller makes (`--assume-grain table=a,b`).
pub fn assumed(pipeline: &Pipeline, table: &str, keys: Vec<String>) -> GrainClaim {
    let key = pipeline.resolve(table);
    GrainClaim {
        in_project: key.is_some(),
        table: key.unwrap_or_else(|| table.to_string()),
        keys,
        origin: "assumed by the caller (--assume-grain)".into(),
        kind: ClaimKind::Assume,
    }
}

fn trim_punct(s: &str) -> &str {
    s.trim_matches(|c: char| "()[],.".contains(c))
}

/// `(table, in project)` for the table a docs section names, or `None` when it names none or
/// several.
fn doc_table(text: &str, resolve: &dyn Fn(&str) -> Option<String>) -> Option<(String, bool)> {
    let cleaned = text.replace(['`', ':'], " ");
    let mut words: Vec<&str> = Vec::new();
    for w in cleaned.split_whitespace() {
        if !trim_punct(w).is_empty() && !words.contains(&w) {
            words.push(w);
        }
    }
    let mut found: Vec<String> = Vec::new();
    let candidates = std::iter::once(text.trim()).chain(words.iter().copied());
    for word in candidates {
        if let Some(key) = resolve(trim_punct(word)) {
            if !found.contains(&key) {
                found.push(key);
            }
        }
    }
    if found.len() == 1 {
        return Some((found.remove(0), true));
    }
    if found.is_empty() && words.len() == 1 && words[0].contains('.') {
        return Some((trim_punct(words[0]).to_string(), false));
    }
    None
}

/// One claim per table: the most trusted kind, and among its keys the shortest. Keyed by project
/// key, or the lower-cased name for a table outside the project.
pub fn best(claims: &[GrainClaim]) -> BTreeMap<String, GrainClaim> {
    let mut by_table: BTreeMap<String, Vec<&GrainClaim>> = BTreeMap::new();
    for claim in claims {
        let key = if claim.in_project {
            claim.table.clone()
        } else {
            claim.table.to_lowercase()
        };
        by_table.entry(key).or_default().push(claim);
    }
    let mut chosen = BTreeMap::new();
    for (table, group) in by_table {
        let top = group.iter().map(|c| c.rank()).min().unwrap_or(0);
        let level: Vec<&GrainClaim> = group.into_iter().filter(|c| c.rank() == top).collect();
        let keys = shortest(&level.iter().map(|c| c.keys.clone()).collect::<Vec<_>>());
        if let Some(claim) = level.into_iter().find(|c| c.keys == keys) {
            chosen.insert(table, claim.clone());
        }
    }
    chosen
}

/// The chosen claims as grain declarations for [`crate::table_profile::profile_pipeline`], each
/// with its origin.
pub fn declared_grains(claims: &[GrainClaim]) -> DeclaredGrains {
    best(claims)
        .into_iter()
        .map(|(table, claim)| {
            (
                table,
                DeclaredGrain::new(
                    claim.keys,
                    format!("{} ({})", claim.origin, claim.kind.as_str()),
                ),
            )
        })
        .collect()
}
