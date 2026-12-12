//! Experimental unordered bag equality for valid, successful single-key INT64 queries.
//! Both scans must read the same fixed relation. Layouts cannot establish this
//! for volatile views. Replay does not authorize production substitution.
//! Fingerprints bind the supplied inputs and may themselves be sensitive.

use super::super::{Catalog, Grouping, Op, Origin, Plan, Source};
use super::{digest, prepare, ProveOptions, ReplayError};
use kumosql_sql::ast::{Expr, Query};
use serde::{Deserialize, Serialize};
use ReplayError::{Invalid, Unsupported};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
enum Direction {
    GroupByToDistinct,
    DistinctToGroupBy,
}

impl TryFrom<String> for Direction {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "GroupByToDistinct" => Ok(Self::GroupByToDistinct),
            "DistinctToGroupBy" => Ok(Self::DistinctToGroupBy),
            _ => Err("invalid grouping certificate direction"),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Certificate {
    format_version: u16,
    binding_version: u16,
    rule_version: u16,
    before_sha256: String,
    after_sha256: String,
    schema_sha256: String,
    compare_names: bool,
    ignore_row_order: bool,
    source_sha256: String,
    direction: Direction,
    group_column: usize,
    before_column: usize,
    after_column: usize,
    before_name_sha256: String,
    after_name_sha256: String,
}

struct Side {
    source: Source,
    group: Option<usize>,
    column: usize,
    name: String,
}

fn side(query: &Query, catalog: &Catalog) -> Option<Side> {
    let (plan, root) = Plan::lower(query, catalog).ok()?;
    if plan
        .bindings
        .iter()
        .any(|binding| binding.alias.as_ref().is_none_or(String::is_empty))
    {
        return None;
    }
    let node = &plan.nodes[root.0];
    let [output] = node.slots.as_slice() else {
        return None;
    };
    let projected = plan.projected(*output)?;
    let (scan, group) = match &node.op {
        Op::Group(scan, Grouping::Keys(keys)) => {
            let [key] = keys.as_slice() else {
                return None;
            };
            let slot = plan.direct(*key)?;
            if slot != projected {
                return None;
            }
            match &plan.expressions[key.0].origin {
                Origin::Syntax(Expr::Identifier(id))
                    if id.matches(plan.slots[slot.0].name.as_deref()?) => {}
                Origin::Syntax(Expr::CompoundIdentifier(parts)) if parts.len() == 2 => {}
                _ => return None,
            }
            (*scan, Some(plan.scan_index(*scan, slot)?))
        }
        Op::Distinct(input) => {
            let Op::Project(scan) = plan.nodes[input.0].op else {
                return None;
            };
            (scan, None)
        }
        _ => return None,
    };
    let base = &plan.nodes[scan.0];
    let Op::Scan(_, source) = &base.op else {
        return None;
    };
    if base.open || !source.environment.is_empty() {
        return None;
    }
    let column = plan.scan_index(scan, projected)?;
    let name = plan.slots[output.0].name.clone()?;
    if name.is_empty() {
        return None;
    }
    Some(Side {
        source: source.clone(),
        group,
        column,
        name,
    })
}

/// Record either direction using the referenced layouts in the supplied schema.
pub fn record(
    before: &str,
    after: &str,
    options: &ProveOptions,
) -> Result<Certificate, ReplayError> {
    let (binding, pair) = prepare(before, after, options)?;
    let left = side(&pair.before, &pair.catalog).ok_or(Unsupported)?;
    let right = side(&pair.after, &pair.catalog).ok_or(Unsupported)?;
    let (direction, group_column) = match (left.group, right.group) {
        (Some(column), None) => (Direction::GroupByToDistinct, column),
        (None, Some(column)) => (Direction::DistinctToGroupBy, column),
        _ => return Err(Unsupported),
    };
    if left.source != right.source
        || left.column != right.column
        || group_column != left.column
        || (pair.compare_names && left.name != right.name)
    {
        return Err(Unsupported);
    }
    Ok(Certificate {
        format_version: 1,
        binding_version: binding.format_version,
        rule_version: 1,
        before_sha256: binding.before_sha256,
        after_sha256: binding.after_sha256,
        schema_sha256: binding.schema_sha256,
        compare_names: binding.compare_names,
        ignore_row_order: binding.ignore_row_order,
        source_sha256: digest(left.source.table.dotted()),
        direction,
        group_column,
        before_column: left.column,
        after_column: right.column,
        before_name_sha256: digest(left.name),
        after_name_sha256: digest(right.name),
    })
}

/// Reconstruct the typed claim without consulting the production verdict.
pub fn replay(
    certificate: &Certificate,
    before: &str,
    after: &str,
    options: &ProveOptions,
) -> Result<(), ReplayError> {
    if record(before, after, options)? != *certificate {
        return Err(Invalid);
    }
    Ok(())
}
