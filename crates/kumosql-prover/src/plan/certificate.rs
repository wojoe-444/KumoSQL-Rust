//! Local, schema-assisted certificates for the unordered bags of two valid,
//! successfully evaluated queries. Not a production substitution verdict.
//! Replay uses the supplied SQL and catalog, never search, samples or declared keys.

use super::*;
use crate::{ProveOptions, ProverSchema};
use kumosql_sql::{parse_query, tokenize};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub mod group_distinct;

/// A claim, not proof authority. Fingerprints contain no SQL but may still be sensitive.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Certificate {
    format_version: u16,
    before_sha256: String,
    after_sha256: String,
    schema_sha256: String,
    compare_names: bool,
    ignore_row_order: bool,
    pub steps: Vec<Step>,
}

/// A step's ID is its zero-based position. The final step is the conclusion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub rule: Rule,
    pub version: u16,
    pub premises: Vec<Premise>,
}

/// Only the first five kinds can supply evidence in v1. External references
/// are distinguished for inspection and always refused, regardless of ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Premise {
    Before,
    After,
    Schema,
    Comparison,
    Derived(u32),
    Assumption(u32),
    Observation(u32),
    CandidateCondition(u32),
}

/// Column indices are zero-based in the respective input scan, not global plan IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Rule {
    Int64GreaterImplies { column: usize },
    RemoveWeakerConjunct,
    GroupedInt64Unique { right_column: usize },
    AtMostOneMatch { left_column: usize },
    RemoveUnusedLeftJoin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReplayError {
    #[error("outside supported certificate scope")]
    Unsupported,
    #[error("certificate or input binding does not match")]
    Invalid,
}

use ReplayError::{Invalid, Unsupported};

/// Record one supported rewrite, from the more complex query to the simpler one.
/// Supply exact lower-case table identities in `options.schema`. Search, oracle,
/// timeout and conditional-proof settings are not used.
pub fn record(
    before: &str,
    after: &str,
    options: &ProveOptions,
) -> std::result::Result<Certificate, ReplayError> {
    let (mut certificate, pair) = prepare(before, after, options)?;
    let (left, root) = Plan::lower(&pair.before, &pair.catalog).map_err(|_| Unsupported)?;
    let Op::Project(input) = left.nodes[root.0].op else {
        return Err(Unsupported);
    };
    let conclusion = match left.nodes[input.0].op {
        Op::Filter(..) => Rule::RemoveWeakerConjunct,
        Op::Join { .. } => Rule::RemoveUnusedLeftJoin,
        _ => return Err(Unsupported),
    };
    certificate.steps = pair.check(&left, root, &conclusion).ok_or(Unsupported)?;
    Ok(certificate)
}

/// Check the claimed rule only. Success means equal typed bags where both
/// queries succeed, not error equivalence or authorization to substitute.
pub fn replay(
    certificate: &Certificate,
    before: &str,
    after: &str,
    options: &ProveOptions,
) -> std::result::Result<(), ReplayError> {
    let (mut expected, pair) = prepare(before, after, options)?;
    let conclusion = &certificate.steps.last().ok_or(Invalid)?.rule;
    let (left, root) = Plan::lower(&pair.before, &pair.catalog).map_err(|_| Unsupported)?;
    expected.steps = pair.check(&left, root, conclusion).ok_or(Unsupported)?;
    if &expected != certificate {
        return Err(Invalid);
    }
    Ok(())
}

struct Pair {
    before: Query,
    after: Query,
    catalog: Catalog,
    compare_names: bool,
}

fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn prepare(
    before: &str,
    after: &str,
    options: &ProveOptions,
) -> std::result::Result<(Certificate, Pair), ReplayError> {
    if !options.ignore_row_order || options.extended_syntax || options.same_tie_breaking {
        return Err(Unsupported);
    }
    if before.len() > 8192 || after.len() > 8192 {
        return Err(Unsupported);
    }
    let (l, r) = crate::sqlx::Input::pair(before, after).map_err(|_| Unsupported)?;
    let schema = options.schema.as_ref().ok_or(Unsupported)?;
    let parse = |input: &crate::sqlx::Input| {
        let sql = input.concrete(|t| schema.tables.contains_key(t)).ok()?;
        let sql = sql.as_ref();
        if sql.len() > 8192
            || !sql.is_ascii()
            || sql.contains('\\')
            || tokenize(sql).ok()?.len() > 96
        {
            return None;
        }
        parse_query(sql).ok()
    };
    let mut pair = Pair {
        before: parse(&l).ok_or(Unsupported)?,
        after: parse(&r).ok_or(Unsupported)?,
        catalog: Catalog::default(),
        compare_names: options.compare_names,
    };
    let mut layouts = BTreeMap::new();
    for query in [&pair.before, &pair.after] {
        resolve(query, schema, &mut pair.catalog, &mut layouts).ok_or(Unsupported)?;
    }
    let certificate = Certificate {
        format_version: 1,
        before_sha256: digest(before),
        after_sha256: digest(after),
        schema_sha256: digest(serde_json::to_vec(&layouts).map_err(|_| Unsupported)?),
        compare_names: options.compare_names,
        ignore_row_order: options.ignore_row_order,
        steps: vec![],
    };
    Ok((certificate, pair))
}

/// Bind only referenced layouts, with exact lookup and ordered columns.
fn resolve<'a>(
    query: &Query,
    schema: &'a ProverSchema,
    catalog: &mut Catalog,
    layouts: &mut BTreeMap<String, Vec<(&'a str, &'a str)>>,
) -> Option<()> {
    let SetExpr::Select(select) = &query.body else {
        return None;
    };
    let [from] = select.from.as_slice() else {
        return None;
    };
    if query.with.is_some()
        || from.joins.len() > 1
        || !matches!(select.projection.as_slice(), [SelectItem::Expr { .. }])
    {
        return None;
    }
    for factor in
        std::iter::once(&from.relation).chain(from.joins.iter().map(|join| &join.relation))
    {
        match factor {
            TableFactor::Table { name, .. } => {
                let table = name.table_name();
                let key = table.dotted();
                if TableName::parse(&key) != table {
                    return None;
                }
                let entry = schema.tables.get(&key)?;
                if entry.columns.is_empty() || entry.columns.len() != entry.types.len() {
                    return None;
                }
                let mut columns = vec![];
                let mut layout = vec![];
                let mut seen = std::collections::BTreeSet::new();
                for column in &entry.columns {
                    if column.is_empty()
                        || !column.is_ascii()
                        || column != &column.to_ascii_lowercase()
                        || !seen.insert(column)
                    {
                        return None;
                    }
                    let ty = entry.types.get(column)?;
                    layout.push((column.as_str(), ty.as_str()));
                    columns.push((column.clone(), (ty == "INT64").then_some(Domain::Int64)));
                }
                layouts.insert(key, layout);
                catalog.tables.insert(
                    Source {
                        environment: String::new(),
                        table,
                    },
                    columns,
                );
            }
            TableFactor::Derived { subquery, .. } => resolve(subquery, schema, catalog, layouts)?,
            _ => return None,
        }
    }
    Some(())
}

fn step(rule: Rule, premises: Vec<Premise>) -> Step {
    Step {
        rule,
        version: 1,
        premises,
    }
}

impl Pair {
    /// Reconstruct the unique, ordered proof for the requested theorem. Exact
    /// equality rejects even extra, cyclic or disconnected purported supports.
    fn check(&self, left: &Plan, root: NodeId, conclusion: &Rule) -> Option<Vec<Step>> {
        use Premise::*;
        use Rule::*;
        let (right, target) = Plan::lower(&self.after, &self.catalog).ok()?;
        let (Op::Project(input), Op::Project(output)) =
            (&left.nodes[root.0].op, &right.nodes[target.0].op)
        else {
            return None;
        };
        let (scan, retained, steps) = match (
            conclusion,
            &left.nodes[input.0].op,
            &right.nodes[output.0].op,
        ) {
            (RemoveWeakerConjunct, Op::Filter(scan, predicate), Op::Filter(retained, filter)) => {
                let Scalar::Binary(strong, BinaryOperator::And, weak, Coercion::Identity) =
                    left.expressions[predicate.0].kind
                else {
                    return None;
                };
                let (column, high) = left.threshold(*scan, strong)?;
                let (other, low) = left.threshold(*scan, weak)?;
                if column != other
                    || high <= low
                    || right.threshold(*retained, *filter)? != (column, high)
                {
                    return None;
                }
                (
                    *scan,
                    *retained,
                    vec![
                        step(Int64GreaterImplies { column }, vec![Before, Schema]),
                        step(
                            RemoveWeakerConjunct,
                            vec![Before, After, Schema, Comparison, Derived(0)],
                        ),
                    ],
                )
            }
            (
                RemoveUnusedLeftJoin,
                Op::Join {
                    left: scan,
                    right: rhs,
                    kind: JoinKind::Left,
                    on,
                },
                Op::Scan(..),
            ) => {
                let Op::Read { definition, .. } = left.nodes[rhs.0].op else {
                    return None;
                };
                let Op::Group(base, Grouping::Keys(keys)) = &left.nodes[definition.0].op else {
                    return None;
                };
                let [group] = keys.as_slice() else {
                    return None;
                };
                let right_column = left.scan_index(*base, left.direct(*group)?)?;
                if !matches!(
                    left.expressions[on.0].kind,
                    Scalar::Binary(_, BinaryOperator::Eq, _, Coercion::Identity)
                ) {
                    return None;
                }
                let bounds = left.grouped_join_bound(*input)?;
                let [bound] = bounds.as_slice() else {
                    return None;
                };
                let left_column = left.scan_index(*scan, bound.probe)?;
                (
                    *scan,
                    *output,
                    vec![
                        step(GroupedInt64Unique { right_column }, vec![Before, Schema]),
                        step(
                            AtMostOneMatch { left_column },
                            vec![Before, Schema, Derived(0)],
                        ),
                        step(
                            RemoveUnusedLeftJoin,
                            vec![Before, After, Schema, Comparison, Derived(1)],
                        ),
                    ],
                )
            }
            _ => return None,
        };
        let (Op::Scan(_, source), Op::Scan(_, dest)) =
            (&left.nodes[scan.0].op, &right.nodes[retained.0].op)
        else {
            return None;
        };
        let [before] = left.nodes[root.0].slots.as_slice() else {
            return None;
        };
        let [after] = right.nodes[target.0].slots.as_slice() else {
            return None;
        };
        if source != dest
            || left.scan_index(scan, left.projected(*before)?)?
                != right.scan_index(retained, right.projected(*after)?)?
            || (self.compare_names && left.slots[before.0].name != right.slots[after.0].name)
        {
            return None;
        }
        Some(steps)
    }
}

impl Plan<'_> {
    fn scan_index(&self, scan: NodeId, column: SlotId) -> Option<usize> {
        let node = &self.nodes[scan.0];
        if !matches!(node.op, Op::Scan(..))
            || !matches!(self.slots[column.0].ty, Type::Known(Domain::Int64))
        {
            return None;
        }
        node.slots.iter().position(|slot| *slot == column)
    }

    fn threshold(&self, scan: NodeId, predicate: ExprId) -> Option<(usize, i64)> {
        let Scalar::Binary(column, BinaryOperator::Gt, value, Coercion::Identity) =
            self.expressions[predicate.0].kind
        else {
            return None;
        };
        let Origin::Syntax(Expr::Literal(Literal::Int(text))) = self.expressions[value.0].origin
        else {
            return None;
        };
        Some((
            self.scan_index(scan, self.direct(column)?)?,
            text.parse().ok()?,
        ))
    }
}
