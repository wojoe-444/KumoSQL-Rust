//! Which table columns of a project already compute a repeated expression.
//!
//! The expression index matches text with table qualifiers removed, so `UPPER(name)` over two
//! tables is one repetition. A column is named only when it reads the same columns as another
//! model's occurrence; a column whose inputs cannot be told apart is not named.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::{ColumnRef, Model, ModelKind, Pipeline, Transform};
use kumosql_sql::ast::{Expr, Query, Select, SelectItem, TableFactor};

use crate::expression_search::{computation_hash, roots, scope_note, sources_of};
use crate::sqlutil::{
    columns_of, has_aggregate, has_subquery, has_window, select_sites, walk, SelectSite,
};
use crate::untangle::{ExistingColumn, FindingSite};

/// The most pass-through steps followed from a column to where it comes from.
const MAX_HOPS: usize = 64;

fn model_sources(tree: &Query) -> BTreeSet<String> {
    select_sites(tree)
        .iter()
        .flat_map(|site| sources_of(site.select))
        .collect()
}

/// The column a column is a plain copy of, followed to the first one that is computed.
fn origin(pipeline: &Pipeline, mut column: ColumnRef) -> ColumnRef {
    for _ in 0..MAX_HOPS {
        let Some(record) = pipeline.explain_lineage().get(&column) else {
            break;
        };
        if !matches!(record.transform, Transform::Passthrough | Transform::Rename)
            || record.sources.len() != 1
        {
            break;
        }
        let Some(source) = record.sources.iter().next() else {
            break;
        };
        column = source.clone();
    }
    column.column = column.column.to_lowercase();
    column
}

/// The tables of one select's `FROM`, by the name its columns use: the table each one is, or
/// `None` for a CTE, a subquery or an `UNNEST`.
fn factors(
    pipeline: &Pipeline,
    site: &SelectSite<'_>,
    select: &Select,
) -> Vec<(String, Option<String>)> {
    select
        .from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)))
        .map(|factor| {
            let alias = factor.alias().map(|a| a.value.to_lowercase());
            let TableFactor::Table { name, .. } = factor else {
                return (alias.unwrap_or_default(), None);
            };
            let parts = name.parts();
            let last = parts.last().map(|p| p.to_lowercase()).unwrap_or_default();
            let cte = parts.len() == 1 && site.visible_ctes.contains(&last);
            let full = parts.join(".");
            let table = (!cte).then(|| pipeline.resolve(&full).unwrap_or(full));
            (alias.unwrap_or(last), table)
        })
        .collect()
}

/// The columns `expr` reads, each as the column it comes from; `None` when one is unclear.
fn inputs(pipeline: &Pipeline, site: &SelectSite<'_>, expr: &Expr) -> Option<BTreeSet<ColumnRef>> {
    if has_subquery(expr) {
        return None;
    }
    let factors = factors(pipeline, site, site.select);
    let only = match factors.as_slice() {
        [(_, table)] => table.as_ref(),
        _ => None,
    };
    let mut out = BTreeSet::new();
    for reference in columns_of(expr) {
        let parts: Vec<String> = match reference {
            Expr::Identifier(i) => vec![i.value.clone()],
            Expr::CompoundIdentifier(parts) => parts.iter().map(|p| p.value.clone()).collect(),
            _ => return None,
        };
        let qualified = (parts.len() > 1)
            .then(|| {
                factors
                    .iter()
                    .find(|(alias, _)| alias.eq_ignore_ascii_case(&parts[0]))
            })
            .flatten();
        let (table, rest) = match qualified {
            Some((_, table)) => (table.as_ref()?, &parts[1..]),
            None => (only?, &parts[..]),
        };
        let mut column = ColumnRef::new(table.clone(), rest.first()?.clone());
        column.path = rest[1..].iter().map(|p| p.to_lowercase()).collect();
        out.insert(origin(pipeline, column));
    }
    Some(out)
}

fn holds_table(model: &Model) -> bool {
    !matches!(model.kind, ModelKind::Assertion | ModelKind::Operations)
}

/// For each `(hash, sites)` of a repeated expression, the columns of the project that compute the
/// whole expression from the same columns as a site in another model.
pub(crate) fn existing_columns<'a>(
    pipeline: &Pipeline,
    findings: impl Iterator<Item = (&'a str, &'a [FindingSite])>,
) -> BTreeMap<String, Vec<ExistingColumn>> {
    let wanted: BTreeMap<&str, &[FindingSite]> = findings.collect();
    if wanted.is_empty() {
        return BTreeMap::new();
    }
    let parsed = pipeline.parsed_queries();

    // columns that are a whole row-level computation of one of the wanted expressions
    let mut candidates: BTreeMap<String, Vec<(ExistingColumn, BTreeSet<ColumnRef>)>> =
        BTreeMap::new();
    for (key, model) in &pipeline.models {
        let Some(tree) = parsed.get(key).filter(|_| holds_table(model)) else {
            continue;
        };
        let sources = model_sources(tree);
        for site in select_sites(tree).iter().filter(|s| s.location == "query") {
            for item in &site.select.projection {
                let SelectItem::Expr { expr, .. } = item else {
                    continue;
                };
                let Some(column) = item.output_name().filter(|n| !n.is_empty()) else {
                    continue;
                };
                // an aggregate or window value depends on the grain, not only on the columns
                let plain = matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
                if plain || has_aggregate(expr) || has_window(expr) {
                    continue;
                }
                let hash = computation_hash(expr, &sources, &model.masked_expressions);
                if !wanted.contains_key(hash.as_str()) {
                    continue;
                }
                let Some(read) = inputs(pipeline, site, expr) else {
                    continue;
                };
                let existing = ExistingColumn {
                    model: key.clone(),
                    column: column.to_string(),
                };
                candidates.entry(hash).or_default().push((existing, read));
            }
        }
    }

    let mut out = BTreeMap::new();
    for (hash, columns) in candidates {
        let Some(sites) = wanted.get(hash.as_str()) else {
            continue;
        };
        // what each occurring model reads for this expression
        let mut read_by: BTreeMap<&str, BTreeSet<BTreeSet<ColumnRef>>> = BTreeMap::new();
        for site_of_finding in *sites {
            let key = site_of_finding.model.as_str();
            let (Some(model), Some(tree)) = (pipeline.models.get(key), parsed.get(key)) else {
                continue;
            };
            let sources = model_sources(tree);
            for site in select_sites(tree) {
                let note = scope_note(&site);
                for (place, root) in roots(site.select) {
                    if format!("{place}{note}") != site_of_finding.place {
                        continue;
                    }
                    walk(root, &mut |node| {
                        if matches!(node, Expr::Nested(_))
                            || computation_hash(node, &sources, &model.masked_expressions) != hash
                        {
                            return;
                        }
                        if let Some(read) = inputs(pipeline, &site, node) {
                            read_by.entry(key).or_default().insert(read);
                        }
                    });
                }
            }
        }
        let mut named: Vec<ExistingColumn> = columns
            .into_iter()
            .filter(|(column, read)| {
                !read.is_empty()
                    && read_by
                        .iter()
                        .any(|(model, reads)| *model != column.model && reads.contains(read))
            })
            .map(|(column, _)| column)
            .collect();
        named.sort();
        if !named.is_empty() {
            out.insert(hash, named);
        }
    }
    out
}
