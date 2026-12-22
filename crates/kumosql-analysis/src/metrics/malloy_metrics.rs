//! Lower parsed Malloy semantic measures into [`MetricDefinition`]s for metric consistency checks.
//!
//! Translates `measure:` declarations from [`MalloySources`] (or [`MalloyModel`]) into the same
//! normalized [`MetricDefinition`] shape that warehouse SQLX columns and BI calculated fields use,
//! so `metric_consistency_with_malloy` and `diff_metrics` can compare SQLX models and Tableau
//! fields directly against canonical Malloy semantic measures.
//!
//! Supported Malloy measure forms:
//! * Method-style aggregates: `amount.sum()`, `order_id.count()`, `customer_id.count_distinct()`,
//!   `amount.avg()`, `amount.min()`, `amount.max()`, `count()`, `count(order_id)`,
//!   `count(distinct customer_id)`. As in Malloy, a `count` of a column (`count(x)`, `x.count()`)
//!   counts its distinct values.
//! * SQL-style aggregate calls: `sum(amount)`, `count(*)`, `count(distinct customer_id)`,
//!   `avg(amount)`, `min(amount)`, `max(amount)`.
//! * Filtered measures: `<expr> { where: <predicate> }` (captured as `conditional` with
//!   [`PredicateOrigin::Aggregate`]).
//! * Ratio measures: `<num> / <den>` and sibling measure references (for example
//!   `refund_amount / revenue`, expanded with a cycle guard), plus leading/trailing numeric scale
//!   factors such as `* 100`.
//! * Source-level `where:` filters (captured in `row_scope` with [`PredicateOrigin::Where`]).
//!
//! Filters keep Malloy's `NULL` handling: `a != b` and `not p` keep the rows where the comparison
//! is `NULL`, so they lower to `a != b OR a IS NULL` and `COALESCE(NOT p, TRUE)`, not to the SQL
//! operator that drops them. A reference to a computed dimension is expanded in a filter and is
//! unresolved as an aggregate argument.
//!
//! Anything that cannot be lowered cleanly is still emitted with an [`Unresolved`] entry rather
//! than silently skipped or guessed.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::malloy::{MalloyField, MalloySource, MalloySources};
use kumosql_pipeline::malloy_model::{MalloyModel, MalloySourceRecord};
use kumosql_pipeline::table_profile::meaning_text;
use kumosql_pipeline::Pipeline;
use kumosql_sql::ast::{BinaryOperator, Expr, Literal, UnaryOperator};
use serde::{Deserialize, Serialize};

use super::consistency::{metric_consistency, MetricConsistencyOptions, MetricConsistencyReport};
use super::{
    metric_candidate_inputs, Aggregate, AggregateFunction, Measure, MetricCandidateInput,
    MetricDefinition, MetricGrain, MetricId, MetricRatio, NoMatchResult, NullHandling,
    PredicateOrigin, ScopedPredicate, SourceLocation, Unresolved, ZeroDenominator,
};

/// Default [`MetricId::External::asset`] label for Malloy semantic measures.
pub const MALLOY_ASSET: &str = "malloy";

/// Origin label marking a lowered metric as coming from the Malloy semantic layer.
pub const MALLOY_ORIGIN: &str = "malloy";

/// The grain marker set on lowered Malloy measures (evaluated at query time rather than fixed
/// to a physical table grain).
pub const MALLOY_MEASURE_GRAIN: &str = "malloy_measure_grain";

/// Maximum recursion depth when expanding sibling measure/dimension references.
const MAX_EXPAND_DEPTH: usize = 8;

/// One Malloy measure lowered into a [`MetricDefinition`] with its semantic origin metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyMetric {
    pub id: MetricId,
    pub name: String,
    /// Origin label ([`MALLOY_ORIGIN`]).
    pub origin: String,
    /// Name of the Malloy source declaring the measure.
    pub source_name: String,
    /// Warehouse table backing the source, resolved against a [`Pipeline`] when supplied.
    pub source_table: Option<String>,
    /// True when the source is considered canonical (exported, or when no `export { ... }` list
    /// restricts the file).
    pub canonical_source: bool,
    pub definition: MetricDefinition,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumers: Vec<String>,
}

impl MalloyMetric {
    /// Convert this lowered measure into a [`MetricCandidateInput`] for clustering and diffs.
    pub fn into_candidate_input(self) -> MetricCandidateInput {
        MetricCandidateInput {
            id: self.id,
            name: self.name,
            description: None,
            definition: self.definition,
            consumers: self.consumers,
        }
    }
}

/// Lower every `measure:` in `sources` using [`MALLOY_ASSET`] as the external asset label.
pub fn lower_malloy_measures(sources: &MalloySources) -> Vec<MalloyMetric> {
    lower_malloy_measures_inner(sources, MALLOY_ASSET, None)
}

/// Lower every `measure:` in `sources` using a custom external asset label (such as a relative
/// file path).
pub fn lower_malloy_measures_with_asset(sources: &MalloySources, asset: &str) -> Vec<MalloyMetric> {
    lower_malloy_measures_inner(sources, asset, None)
}

/// Lower every `measure:` in `sources`, resolving source table names against `pipeline` so
/// `col:<project>.<dataset>.<table>.<column>` meanings match SQLX column definitions directly.
pub fn lower_malloy_measures_for_pipeline(
    sources: &MalloySources,
    pipeline: &Pipeline,
    asset: &str,
) -> Vec<MalloyMetric> {
    lower_malloy_measures_inner(sources, asset, Some(pipeline))
}

/// Lower every `measure:` across a multi-file [`MalloyModel`], optionally resolving source table
/// names against `pipeline`.
pub fn lower_malloy_model_measures(
    model: &MalloyModel,
    pipeline: Option<&Pipeline>,
    asset: &str,
) -> Vec<MalloyMetric> {
    let mut out = Vec::new();
    for record in &model.sources {
        let resolved_table = record
            .table
            .as_deref()
            .map(|t| resolve_table_name(t, pipeline));
        let sibling_measures: BTreeMap<String, String> = record
            .measures
            .iter()
            .map(|f| (f.name.to_ascii_lowercase(), f.expression.clone()))
            .collect();
        let sibling_dims: BTreeMap<String, String> = record
            .dimensions
            .iter()
            .map(|f| (f.name.to_ascii_lowercase(), f.expression.clone()))
            .collect();
        let source_asset = if record.file.is_empty() {
            asset.to_string()
        } else {
            record.file.clone()
        };
        for measure in &record.measures {
            out.push(lower_one_record_measure(
                record,
                measure,
                resolved_table.as_deref(),
                &source_asset,
                &sibling_measures,
                &sibling_dims,
            ));
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Run [`metric_consistency`] with parsed Malloy measures included alongside warehouse SQLX
/// columns (and any caller-supplied BI inputs in `options.inputs`).
///
/// Existing [`metric_consistency`] callers are unaffected.
pub fn metric_consistency_with_malloy(
    pipeline: &Pipeline,
    malloy: &MalloySources,
    options: &MetricConsistencyOptions<'_>,
) -> MetricConsistencyReport {
    let (mut inputs, not_metrics) = match &options.inputs {
        Some((inputs, skipped)) => (inputs.clone(), *skipped),
        None => metric_candidate_inputs(pipeline, &options.candidates),
    };
    let malloy_metrics = lower_malloy_measures_for_pipeline(malloy, pipeline, MALLOY_ASSET);
    inputs.extend(
        malloy_metrics
            .into_iter()
            .map(MalloyMetric::into_candidate_input),
    );
    let merged = MetricConsistencyOptions {
        candidates: options.candidates.clone(),
        inputs: Some((inputs, not_metrics)),
        acknowledgements: options.acknowledgements.clone(),
        as_of: options.as_of.clone(),
        max_age_days: options.max_age_days,
        top: options.top,
        min_score: options.min_score,
        prove: options.prove,
        max_proofs: options.max_proofs,
    };
    metric_consistency(pipeline, &merged)
}

fn lower_malloy_measures_inner(
    sources: &MalloySources,
    asset: &str,
    pipeline: Option<&Pipeline>,
) -> Vec<MalloyMetric> {
    let exported: BTreeSet<String> = sources
        .exports
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let has_exports = !exported.is_empty();

    let mut out = Vec::new();
    for source in &sources.sources {
        let canonical_source = if has_exports {
            exported.contains(&source.name.to_ascii_lowercase())
        } else {
            true
        };
        let resolved_table = source
            .table
            .as_deref()
            .map(|t| resolve_table_name(t, pipeline));
        let sibling_measures: BTreeMap<String, String> = source
            .fields
            .iter()
            .filter(|f| f.kind == "measure")
            .map(|f| (f.name.to_ascii_lowercase(), f.expression.clone()))
            .collect();
        let sibling_dims: BTreeMap<String, String> = source
            .fields
            .iter()
            .filter(|f| f.kind == "dimension")
            .map(|f| (f.name.to_ascii_lowercase(), f.expression.clone()))
            .collect();

        for field in &source.fields {
            if field.kind != "measure" {
                continue;
            }
            out.push(lower_one_field(
                source,
                field,
                resolved_table.as_deref(),
                asset,
                canonical_source,
                &sibling_measures,
                &sibling_dims,
            ));
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn lower_one_field(
    source: &MalloySource,
    field: &MalloyField,
    resolved_table: Option<&str>,
    asset: &str,
    canonical_source: bool,
    sibling_measures: &BTreeMap<String, String>,
    sibling_dims: &BTreeMap<String, String>,
) -> MalloyMetric {
    let joins: BTreeSet<String> = source
        .joins
        .iter()
        .map(|j| j.name.to_ascii_lowercase())
        .collect();
    let ctx = LowerCtx {
        source_name: &source.name,
        table: resolved_table,
        file: asset,
        line: u32::try_from(field.line).ok().filter(|&n| n > 0),
        filters: &source.filters,
        sibling_measures,
        sibling_dims,
        joins: &joins,
    };
    let mut visited = BTreeSet::new();
    visited.insert(field.name.to_ascii_lowercase());
    let definition = lower_measure_expr(&ctx, &field.name, &field.expression, &mut visited, 0);
    MalloyMetric {
        id: MetricId::External {
            asset: asset.to_string(),
            container: source.name.clone(),
            field: field.name.clone(),
        },
        name: field.name.clone(),
        origin: MALLOY_ORIGIN.to_string(),
        source_name: source.name.clone(),
        source_table: resolved_table.map(str::to_string),
        canonical_source,
        definition,
        consumers: Vec::new(),
    }
}

fn lower_one_record_measure(
    source: &MalloySourceRecord,
    measure: &kumosql_pipeline::malloy_model::MalloyFieldRecord,
    resolved_table: Option<&str>,
    asset: &str,
    sibling_measures: &BTreeMap<String, String>,
    sibling_dims: &BTreeMap<String, String>,
) -> MalloyMetric {
    let joins: BTreeSet<String> = source
        .joins
        .iter()
        .map(|j| j.alias.to_ascii_lowercase())
        .collect();
    let ctx = LowerCtx {
        source_name: &source.name,
        table: resolved_table,
        file: asset,
        line: u32::try_from(measure.line).ok().filter(|&n| n > 0),
        filters: &source.filters,
        sibling_measures,
        sibling_dims,
        joins: &joins,
    };
    let mut visited = BTreeSet::new();
    visited.insert(measure.name.to_ascii_lowercase());
    let definition = lower_measure_expr(&ctx, &measure.name, &measure.expression, &mut visited, 0);
    MalloyMetric {
        id: MetricId::External {
            asset: asset.to_string(),
            container: source.name.clone(),
            field: measure.name.clone(),
        },
        name: measure.name.clone(),
        origin: MALLOY_ORIGIN.to_string(),
        source_name: source.name.clone(),
        source_table: resolved_table.map(str::to_string),
        canonical_source: true,
        definition,
        consumers: Vec::new(),
    }
}

struct LowerCtx<'a> {
    source_name: &'a str,
    table: Option<&'a str>,
    file: &'a str,
    line: Option<u32>,
    filters: &'a [String],
    sibling_measures: &'a BTreeMap<String, String>,
    sibling_dims: &'a BTreeMap<String, String>,
    /// The names of the source's joins: `x.count()` over one counts rows, not values.
    joins: &'a BTreeSet<String>,
}

impl LowerCtx<'_> {
    fn location(&self) -> Option<SourceLocation> {
        self.line.map(|line| SourceLocation {
            file: self.file.to_string(),
            line,
        })
    }

    fn origin_label(&self) -> String {
        format!("{MALLOY_ORIGIN}:{}", self.source_name)
    }

    /// The dimension `col` renames, followed through further renames.
    fn renamed<'c>(&'c self, col: &'c str) -> &'c str {
        let mut current = col.trim().trim_matches('`');
        for _ in 0..MAX_EXPAND_DEPTH {
            match self.sibling_dims.get(&current.to_ascii_lowercase()) {
                Some(expr) if is_simple_ident(expr) => {
                    let next = expr.trim().trim_matches('`');
                    if next.eq_ignore_ascii_case(current) {
                        break;
                    }
                    current = next;
                }
                _ => break,
            }
        }
        current
    }

    /// The expression of the computed dimension `col` names, if it is one.
    fn computed_dimension(&self, col: &str) -> Option<&str> {
        self.sibling_dims
            .get(&self.renamed(col).to_ascii_lowercase())
            .map(String::as_str)
            .filter(|expr| !is_simple_ident(expr))
    }

    fn col_meaning(&self, col: &str) -> String {
        let resolved = self.renamed(col);
        if resolved.contains('.') {
            format!("col:{}", resolved.to_ascii_lowercase())
        } else if let Some(table) = self.table {
            format!(
                "col:{}.{}",
                table.to_ascii_lowercase(),
                resolved.to_ascii_lowercase()
            )
        } else {
            format!(
                "col:{}.{}",
                self.source_name.to_ascii_lowercase(),
                resolved.to_ascii_lowercase()
            )
        }
    }

    fn base_definition(&self, column: &str) -> MetricDefinition {
        let mut def = MetricDefinition::new(self.origin_label(), column);
        def.location = self.location();
        def.grain = MetricGrain::Unknown(MALLOY_MEASURE_GRAIN.to_string());
        def.row_scope = self
            .filters
            .iter()
            .map(|f| ScopedPredicate {
                predicate: self.normalize_predicate(f),
                origin: PredicateOrigin::Where,
                origin_model: self.origin_label(),
                location: self.location(),
            })
            .collect();
        def.row_scope.sort_by(|a, b| a.predicate.cmp(&b.predicate));
        def.row_scope.dedup();
        def
    }

    fn normalize_predicate(&self, raw: &str) -> String {
        let cleaned = raw.trim();
        let mut columns = Vec::new();
        let Some(expr) = kumosql_sql::parse_expr(cleaned)
            .ok()
            .and_then(|e| self.lower_filter(e, &mut columns, 0))
        else {
            return format!("opaque:{cleaned}");
        };
        // Columns stood in as plain names while printing, so that a table name the printer would
        // quote (`my-project.data.orders`) does not break its column meaning.
        let mut rendered = kumosql_sql::printer::expr_to_sql(&expr);
        for (index, meaning) in columns.iter().enumerate().rev() {
            rendered = rendered.replace(&format!("{COLUMN_STAND_IN}{index}"), meaning);
        }
        match kumosql_pipeline::table_profile::meaning_tree(&rendered) {
            Some((tree, tokens)) => meaning_text(&tree, &tokens),
            None => rendered,
        }
    }

    /// A Malloy condition as SQL over stand-ins for its columns, with Malloy's `NULL` handling;
    /// `None` when a part of it is not read.
    fn lower_filter(&self, expr: Expr, columns: &mut Vec<String>, depth: usize) -> Option<Expr> {
        if depth > MAX_FILTER_DEPTH {
            return None;
        }
        let sub = |e: Box<Expr>, columns: &mut Vec<String>| {
            self.lower_filter(*e, columns, depth + 1).map(Box::new)
        };
        Some(match expr {
            Expr::Identifier(ident) => match self.computed_dimension(&ident.value) {
                Some(body) => {
                    let parsed = kumosql_sql::parse_expr(body).ok()?;
                    Expr::Nested(Box::new(self.lower_filter(parsed, columns, depth + 1)?))
                }
                None => self.stand_in(&ident.value, columns),
            },
            Expr::CompoundIdentifier(parts) => {
                let written = parts
                    .iter()
                    .map(|p| p.value.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                self.stand_in(&written, columns)
            }
            Expr::Literal(l) => Expr::Literal(l),
            Expr::Nested(inner) => Expr::Nested(sub(inner, columns)?),
            Expr::BinaryOp { left, op, right } => {
                let left = sub(left, columns)?;
                let right = sub(right, columns)?;
                if op == BinaryOperator::NotEq {
                    // Malloy keeps the rows where a side is NULL.
                    let mut kept = Expr::BinaryOp {
                        left: left.clone(),
                        op,
                        right: right.clone(),
                    };
                    for side in [left, right] {
                        if !matches!(side.unnested(), Expr::Literal(_)) {
                            kept = Expr::binary(
                                kept,
                                BinaryOperator::Or,
                                Expr::IsNull {
                                    expr: side,
                                    negated: false,
                                },
                            );
                        }
                    }
                    Expr::Nested(Box::new(kept))
                } else {
                    Expr::BinaryOp { left, op, right }
                }
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                let inner = sub(expr, columns)?;
                match inner.unnested() {
                    Expr::IsNull { expr, negated } => Expr::IsNull {
                        expr: expr.clone(),
                        negated: !negated,
                    },
                    _ => Expr::function(
                        "COALESCE",
                        vec![
                            Expr::UnaryOp {
                                op: UnaryOperator::Not,
                                expr: inner,
                            },
                            Expr::Literal(Literal::Bool(true)),
                        ],
                    ),
                }
            }
            Expr::UnaryOp { op, expr } => Expr::UnaryOp {
                op,
                expr: sub(expr, columns)?,
            },
            Expr::IsNull { expr, negated } => Expr::IsNull {
                expr: sub(expr, columns)?,
                negated,
            },
            Expr::IsBool {
                expr,
                value,
                negated,
            } => Expr::IsBool {
                expr: sub(expr, columns)?,
                value,
                negated,
            },
            Expr::Cast {
                expr,
                data_type,
                safe,
                format,
                time_zone,
            } => Expr::Cast {
                expr: sub(expr, columns)?,
                data_type,
                safe,
                format,
                time_zone,
            },
            Expr::InList {
                expr,
                list,
                negated: false,
            } => Expr::InList {
                expr: sub(expr, columns)?,
                list: list
                    .into_iter()
                    .map(|e| self.lower_filter(e, columns, depth + 1))
                    .collect::<Option<_>>()?,
                negated: false,
            },
            Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } => Expr::Between {
                expr: sub(expr, columns)?,
                low: sub(low, columns)?,
                high: sub(high, columns)?,
                negated: false,
            },
            Expr::Like {
                expr,
                pattern,
                negated: false,
            } => Expr::Like {
                expr: sub(expr, columns)?,
                pattern: sub(pattern, columns)?,
                negated: false,
            },
            Expr::Function(mut f) => {
                for arg in &mut f.args {
                    if let kumosql_sql::ast::FunctionArg::Expr(inner) = arg {
                        let value = std::mem::replace(inner, Expr::Literal(Literal::Null));
                        *inner = self.lower_filter(value, columns, depth + 1)?;
                    }
                }
                Expr::Function(f)
            }
            _ => return None,
        })
    }

    fn stand_in(&self, written: &str, columns: &mut Vec<String>) -> Expr {
        let meaning = self.col_meaning(written);
        let index = match columns.iter().position(|c| *c == meaning) {
            Some(index) => index,
            None => {
                columns.push(meaning);
                columns.len() - 1
            }
        };
        Expr::Identifier(kumosql_sql::ast::Ident::new(format!(
            "{COLUMN_STAND_IN}{index}"
        )))
    }
}

/// The name a column stands in as while a filter is printed.
const COLUMN_STAND_IN: &str = "kumo_column_";
/// Deepest filter expression lowered.
const MAX_FILTER_DEPTH: usize = 64;

fn lower_measure_expr(
    ctx: &LowerCtx<'_>,
    name: &str,
    raw: &str,
    visited: &mut BTreeSet<String>,
    depth: usize,
) -> MetricDefinition {
    let mut def = ctx.base_definition(name);
    if depth > MAX_EXPAND_DEPTH {
        def.unresolved.push(Unresolved {
            part: "measure".into(),
            reason: "measure_recursion_limit".into(),
        });
        return def;
    }

    let trimmed = strip_outer_parens(raw.trim());
    if trimmed.is_empty() {
        def.unresolved.push(Unresolved {
            part: "measure".into(),
            reason: "empty_measure_expression".into(),
        });
        return def;
    }

    // Check for trailing `{ where: ... }` filter block.
    let (body, filter_pred) = split_trailing_where_block(trimmed);
    if let Some(pred) = filter_pred {
        let normalized = ctx.normalize_predicate(&pred);
        if normalized.starts_with("opaque:") {
            def.unresolved.push(Unresolved {
                part: "conditional".into(),
                reason: "unparsed_malloy_measure_filter".into(),
            });
        }
        def.conditional = Some(ScopedPredicate {
            predicate: normalized,
            origin: PredicateOrigin::Aggregate,
            origin_model: ctx.origin_label(),
            location: ctx.location(),
        });
    }

    // Pull off leading/trailing numeric multipliers (e.g. `* 100` or `100 *`).
    let (core, multiplier) = peel_scale_multiplier(body.trim());
    if let Some(mult) = multiplier {
        def.scale.multiplier = mult;
    }
    let core = strip_outer_parens(core.trim());

    // Ratio: `num / den` at depth 0, or `SAFE_DIVIDE(num, den)`.
    if let Some((num_raw, den_raw, zero_den)) = split_ratio(core) {
        let num = lower_measure_expr(ctx, &format!("{name}_num"), &num_raw, visited, depth + 1);
        let den = lower_measure_expr(ctx, &format!("{name}_den"), &den_raw, visited, depth + 1);
        def.ratio = Some(Box::new(MetricRatio {
            numerator: num,
            denominator: den,
            zero_denominator: zero_den,
        }));
        // a filtered ratio filters both sides
        if let Some(condition) = def.conditional.take() {
            add_condition(&mut def, &condition);
        }
        return def;
    }

    // Method-style Malloy aggregate: `col.sum()`, `col.count_distinct()`, etc.
    if let Some((func, mut distinct, mut expr_arg)) = parse_method_aggregate(core) {
        if func == AggregateFunction::Count && !distinct {
            let target = expr_arg.clone().unwrap_or_default().to_ascii_lowercase();
            if target == "source" || target == ctx.source_name.to_ascii_lowercase() {
                expr_arg = None;
            } else if ctx.joins.contains(&target) {
                def.unresolved.push(Unresolved {
                    part: "measure".into(),
                    reason: "joined_row_count".into(),
                });
            } else {
                // `field.count()` counts the field's distinct values
                distinct = true;
            }
        }
        apply_aggregate(&mut def, ctx, func, distinct, expr_arg);
        return def;
    }

    // SQL-style aggregate call: `sum(col)`, `count(*)`, `count(distinct col)`, etc.
    if let Some((func, distinct, expr_arg)) = parse_call_aggregate(core) {
        apply_aggregate(&mut def, ctx, func, distinct, expr_arg);
        return def;
    }

    // Sibling measure reference (e.g. `revenue` used inside `margin_rate`).
    let lower = core.to_ascii_lowercase();
    if is_simple_ident(core) && !visited.contains(&lower) {
        if let Some(target_expr) = ctx.sibling_measures.get(&lower) {
            visited.insert(lower.clone());
            let mut expanded = lower_measure_expr(ctx, name, target_expr, visited, depth + 1);
            visited.remove(&lower);
            // The outer filter adds to the measure's own; so does the outer factor.
            if let Some(outer) = &def.conditional {
                add_condition(&mut expanded, outer);
            }
            if def.scale.multiplier != "1" {
                if expanded.scale.multiplier == "1" {
                    expanded.scale.multiplier = def.scale.multiplier;
                } else {
                    expanded.unresolved.push(Unresolved {
                        part: "scale".into(),
                        reason: "nested_scale_factors".into(),
                    });
                }
            }
            expanded.unresolved.append(&mut def.unresolved);
            return expanded;
        }
    }

    // Fallback: record opaque measure with unresolved reason.
    def.measure = Some(Measure {
        expression: format!("opaque:{core}"),
        sources: Vec::new(),
        location: ctx.location(),
    });
    def.unresolved.push(Unresolved {
        part: "measure".into(),
        reason: "unsupported_malloy_measure_expression".into(),
    });
    def
}

/// `condition` as well as what already filters the aggregate, or each side of the ratio.
fn add_condition(def: &mut MetricDefinition, condition: &ScopedPredicate) {
    if let Some(ratio) = &mut def.ratio {
        add_condition(&mut ratio.numerator, condition);
        add_condition(&mut ratio.denominator, condition);
        return;
    }
    let mut combined = condition.clone();
    if let Some(own) = &def.conditional {
        let (a, b) = (&own.predicate, &condition.predicate);
        combined.predicate = if a.starts_with("opaque:") || b.starts_with("opaque:") {
            format!("opaque:{a} and {b}")
        } else {
            format!("({a}) AND ({b})")
        };
    }
    def.conditional = Some(combined);
}

fn apply_aggregate(
    def: &mut MetricDefinition,
    ctx: &LowerCtx<'_>,
    func: AggregateFunction,
    distinct: bool,
    arg: Option<String>,
) {
    let is_count = matches!(func, AggregateFunction::Count);
    let (expr, sources) = match arg.as_deref().map(str::trim) {
        None | Some("") | Some("*") => ("*".to_string(), Vec::new()),
        Some(col) if is_simple_ident_or_dotted(col) => {
            if ctx.computed_dimension(col).is_some() {
                def.unresolved.push(Unresolved {
                    part: "measure".into(),
                    reason: "computed_dimension_argument".into(),
                });
            }
            let meaning = ctx.col_meaning(col);
            (meaning.clone(), vec![meaning])
        }
        Some(other) => {
            def.unresolved.push(Unresolved {
                part: "measure".into(),
                reason: "complex_malloy_measure_argument".into(),
            });
            (format!("opaque:{other}"), Vec::new())
        }
    };
    def.aggregate = Some(Aggregate {
        function: func,
        distinct,
    });
    def.measure = Some(Measure {
        expression: expr,
        sources,
        location: ctx.location(),
    });
    def.null_handling = NullHandling {
        no_match_result: if is_count {
            NoMatchResult::Zero
        } else {
            NoMatchResult::Null
        },
        ..NullHandling::default()
    };
}

fn parse_method_aggregate(text: &str) -> Option<(AggregateFunction, bool, Option<String>)> {
    let open = text.rfind('(')?;
    if !text.ends_with(')') {
        return None;
    }
    let inner = text[open + 1..text.len() - 1].trim();
    if !inner.is_empty() {
        return None;
    }
    let before = text[..open].trim();
    let (target, method) = before.rsplit_once('.')?;
    let target = target.trim();
    if target.is_empty() || !is_simple_ident_or_dotted(target) {
        return None;
    }
    let (func, distinct) = map_method_name(method.trim())?;
    Some((func, distinct, Some(target.to_string())))
}

fn parse_call_aggregate(text: &str) -> Option<(AggregateFunction, bool, Option<String>)> {
    let open = text.find('(')?;
    if !text.ends_with(')') {
        return None;
    }
    // Make sure the opening paren matches the final closing paren.
    let mut depth = 0usize;
    for (i, ch) in text.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && i != text.len() - 1 {
                    return None;
                }
            }
            _ => {}
        }
    }
    let fname = text[..open].trim().to_ascii_lowercase();
    let raw_arg = text[open + 1..text.len() - 1].trim();
    match fname.as_str() {
        "count" => {
            if raw_arg.is_empty() || raw_arg == "*" {
                Some((AggregateFunction::Count, false, None))
            } else if let Some(rest) = strip_leading_keyword(raw_arg, "distinct") {
                Some((AggregateFunction::Count, true, Some(rest.to_string())))
            } else {
                // `count(x)` counts distinct values in Malloy, like `count(distinct x)`
                Some((AggregateFunction::Count, true, Some(raw_arg.to_string())))
            }
        }
        "count_distinct" | "countd" => {
            Some((AggregateFunction::Count, true, Some(raw_arg.to_string())))
        }
        "sum" => {
            if let Some(rest) = strip_leading_keyword(raw_arg, "distinct") {
                Some((AggregateFunction::Sum, true, Some(rest.to_string())))
            } else {
                Some((AggregateFunction::Sum, false, Some(raw_arg.to_string())))
            }
        }
        "avg" | "average" => {
            if let Some(rest) = strip_leading_keyword(raw_arg, "distinct") {
                Some((AggregateFunction::Avg, true, Some(rest.to_string())))
            } else {
                Some((AggregateFunction::Avg, false, Some(raw_arg.to_string())))
            }
        }
        "min" => Some((AggregateFunction::Min, false, Some(raw_arg.to_string()))),
        "max" => Some((AggregateFunction::Max, false, Some(raw_arg.to_string()))),
        "approx_count_distinct" => Some((
            AggregateFunction::ApproxCountDistinct,
            false,
            Some(raw_arg.to_string()),
        )),
        _ => None,
    }
}

fn map_method_name(name: &str) -> Option<(AggregateFunction, bool)> {
    match name.to_ascii_lowercase().as_str() {
        "sum" => Some((AggregateFunction::Sum, false)),
        "count" => Some((AggregateFunction::Count, false)),
        "count_distinct" => Some((AggregateFunction::Count, true)),
        "avg" | "average" => Some((AggregateFunction::Avg, false)),
        "min" => Some((AggregateFunction::Min, false)),
        "max" => Some((AggregateFunction::Max, false)),
        _ => None,
    }
}

fn split_trailing_where_block(text: &str) -> (&str, Option<String>) {
    let trimmed = text.trim();
    if !trimmed.ends_with('}') {
        return (trimmed, None);
    }
    let mut depth = 0usize;
    let mut open = None;
    for (i, ch) in trimmed.char_indices().rev() {
        match ch {
            '}' => depth += 1,
            '{' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    open = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(open) = open else {
        return (trimmed, None);
    };
    let inside = trimmed[open + 1..trimmed.len() - 1].trim();
    let lower = inside.to_ascii_lowercase();
    if let Some(idx) = lower.find("where:") {
        let pred = inside[idx + "where:".len()..].trim().to_string();
        return (trimmed[..open].trim(), (!pred.is_empty()).then_some(pred));
    }
    (trimmed, None)
}

fn peel_scale_multiplier(text: &str) -> (&str, Option<String>) {
    if let Some((lhs, rhs)) = split_top_level_op(text, '*') {
        let l = lhs.trim();
        let r = rhs.trim();
        if is_number_literal(r) {
            return (l, Some(r.to_string()));
        }
        if is_number_literal(l) {
            return (r, Some(l.to_string()));
        }
    }
    (text, None)
}

fn split_ratio(text: &str) -> Option<(String, String, ZeroDenominator)> {
    // Handle `SAFE_DIVIDE(a, b)`.
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("safe_divide(") && text.ends_with(')') {
        let inner = &text["safe_divide(".len()..text.len() - 1];
        if let Some((a, b)) = split_top_level_op(inner, ',') {
            return Some((
                a.trim().to_string(),
                b.trim().to_string(),
                ZeroDenominator::Null,
            ));
        }
    }
    // Plain `num / den`.
    let (num, den) = split_top_level_op(text, '/')?;
    let den_trimmed = den.trim();
    let (den_clean, zero_den) = if let Some(inner) = strip_nullif_zero(den_trimmed) {
        (inner, ZeroDenominator::Null)
    } else {
        (den_trimmed.to_string(), ZeroDenominator::Null)
    };
    Some((num.trim().to_string(), den_clean, zero_den))
}

fn strip_nullif_zero(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("nullif(") && text.ends_with(')') {
        let inner = &text["nullif(".len()..text.len() - 1];
        let (a, b) = split_top_level_op(inner, ',')?;
        if b.trim() == "0" || b.trim() == "0.0" {
            return Some(a.trim().to_string());
        }
    }
    None
}

fn split_top_level_op(text: &str, op: char) -> Option<(&str, &str)> {
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut in_quote: Option<char> = None;
    let mut escape = false;
    let mut last = None;
    for (i, ch) in text.char_indices() {
        if let Some(q) = in_quote {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => in_quote = Some(ch),
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '{' => brace += 1,
            '}' => brace = brace.saturating_sub(1),
            c if c == op && paren == 0 && brace == 0 => last = Some(i),
            _ => {}
        }
    }
    let idx = last?;
    Some((&text[..idx], &text[idx + op.len_utf8()..]))
}

fn strip_outer_parens(text: &str) -> &str {
    let mut cur = text.trim();
    while cur.starts_with('(') && cur.ends_with(')') {
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (i, ch) in cur.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && i != cur.len() - 1 {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all {
            cur = cur[1..cur.len() - 1].trim();
        } else {
            break;
        }
    }
    cur
}

fn strip_leading_keyword<'a>(text: &'a str, kw: &str) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with(kw) {
        let rest = &text[kw.len()..];
        if rest.starts_with(char::is_whitespace) {
            return Some(rest.trim());
        }
    }
    None
}

fn is_simple_ident(text: &str) -> bool {
    let t = text.trim().trim_matches('`');
    !t.is_empty()
        && t.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_simple_ident_or_dotted(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && t.split('.').all(is_simple_ident)
}

fn is_number_literal(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    t.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0)
}

pub(crate) fn resolve_table_name(raw: &str, pipeline: Option<&Pipeline>) -> String {
    let cleaned = raw.replace('`', "").trim().to_ascii_lowercase();
    let Some(pipeline) = pipeline else {
        return cleaned;
    };
    if let Some(key) = pipeline.resolve(&cleaned) {
        return key.to_ascii_lowercase();
    }
    let suffix = format!(".{cleaned}");
    let mut matches = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .filter(|k| k.eq_ignore_ascii_case(&cleaned) || k.to_ascii_lowercase().ends_with(&suffix));
    match (matches.next(), matches.next()) {
        (Some(found), None) => found.to_ascii_lowercase(),
        _ => cleaned,
    }
}
