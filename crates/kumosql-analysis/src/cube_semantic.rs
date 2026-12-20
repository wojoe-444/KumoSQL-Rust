//! Read a Malloy semantic model and an output spec as cube-plan input.
//!
//! [`parse_output_spec`] reads a `kumosql/output-spec/v1` YAML or JSON document: the outputs a
//! report needs, each naming a Malloy source (the base), its group-by paths, row filters and
//! measures. [`translate_output_spec`] reads the sources, joins, dimensions and measures of a
//! [`MalloyModel`] (from `kumosql_pipeline::malloy_model`) and turns each output into
//! [`CubeSpec`]s for [`crate::cube_plan`], plus a [`SemanticReport`]: the share of measures that
//! could be planned, and for every one that could not, a typed [`ReasonCode`].
//!
//! # What a measure maps to
//!
//! Every measure is parsed into aggregate *atoms* (`amount.sum()`, `count()`,
//! `items.qty.sum()`, `count(customer_id)`, with an optional `{ where: ... }` filter) combined by
//! `+ - * /`, numbers, other measures of the source and `pick` expressions. Each atom becomes one
//! cube measure on its **base fact**; the arithmetic is done after aggregation, at the output's
//! grain, from the rolled-up components. That makes every formula sound at every grain:
//!
//! * a **ratio** (`revenue / orders`) is planned as a numerator and a denominator, each rolled up
//!   on its own (`SUM / SUM`), never as an average of ratios; averaging a ratio measure
//!   (`rate.avg()`) is refused (`average_of_ratio`);
//! * a **`pick`** whose conditions read only group-by columns is a function of the group, so it
//!   is applied after aggregation; a condition on anything else is refused;
//! * measures **across joined sources** (`items.qty.sum()` through a `join_many`) become a family
//!   with the joined source as fact, joined back to the base on the base's key; the base's own
//!   rows (the *spine*, when the base is a dimension such as one row per entity and day) form the
//!   row set and the families are merged onto it with a left join (`left_from_base`).
//!
//! # Join plans and fan-out checks
//!
//! A group-by or filter path (`customers.regions.name`) walks joins of the base source. Every hop
//! must be `join_one` (many-to-one), read from a condition of equalities (`on a = b and ...`, or
//! `with column`, which pairs the column with the joined source's `primary_key`). A `join_many`
//! or `join_cross` hop would repeat fact rows, so it is refused (`join_fans_out`, `cross_join`);
//! an unreadable condition or a joined source that is filtered, built from SQL or not found is
//! refused with its own code. The evidence of each hop is reported: `declared_key` (the join
//! columns are the joined source's `primary_key` or a `key` of the spec), `with_primary_key` or
//! `join_one_declaration` (the model says the join matches at most one row; Malloy trusts the
//! declaration too). A chain of hops is planned as one *virtual dimension* named `a>b`, keyed by
//! the first hop's key, with its steps listed in the join plan.
//!
//! Nothing here reads a warehouse. Reasons and details name sources, aliases, columns and
//! measures, never filter values.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use kumosql_pipeline::malloy_model::{MalloyJoinRecord, MalloyModel, MalloySourceRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cube_plan::{
    Agg, CubeSpec, Filter, FilterOp, JoinKey, JoinKind, JoinSpec, Measure, TableDecl,
};

/// The `spec` value of every v1 output spec.
pub const OUTPUT_SPEC: &str = "kumosql/output-spec/v1";
/// The largest output spec, in UTF-8 bytes.
pub const MAX_OUTPUT_SPEC_BYTES: usize = 1024 * 1024;
/// The most outputs in one spec.
pub const MAX_SPEC_OUTPUTS: usize = 128;
/// The deepest nesting of measures defined by other measures.
const MAX_DEPTH: usize = 8;

// ================================================================================ spec

/// A `kumosql/output-spec/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSpec {
    /// Always [`OUTPUT_SPEC`].
    pub spec: String,
    /// Optional statistics and keys per Malloy source; a `key` overrides the source's
    /// `primary_key`.
    #[serde(default)]
    pub tables: Vec<SpecTable>,
    pub outputs: Vec<SpecOutput>,
}

/// Statistics and keys of one Malloy source's table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecTable {
    /// The Malloy source's name.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<f64>,
    /// Columns that are unique together; replaces the source's `primary_key`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub distinct: BTreeMap<String, f64>,
}

/// One output: a single family (`source`, `group_by`, `where`, `measures`) or several `families`
/// merged with `merge`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecOutput {
    pub id: String,
    /// The Malloy source every path and measure starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Paths from the source: a dimension or column, or `join.join.column`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    /// Row filters on paths from the source (`column` is a path).
    #[serde(default, rename = "where", skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measures: Vec<SpecMeasure>,
    /// Row families that share one grain, merged by `merge`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub families: Vec<SpecFamily>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergeKind>,
    /// Names of the shared grain columns; each family's `group_by` lists their paths in the same
    /// order. Required for `full_outer`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
}

/// One family of a merged output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecFamily {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    #[serde(default, rename = "where", skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    pub measures: Vec<SpecMeasure>,
}

/// How the families of an output combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeKind {
    /// One row per key of any family; each family's measures side by side (`NULL` where a family
    /// has no row).
    FullOuter,
    /// The rows of every family one after the other, a column naming the family.
    Stack,
}

/// A measure: the name of one of the source's measures (or `join.measure` of a joined source), or
/// a new one defined by an expression in Malloy's measure syntax.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpecMeasure {
    Name(String),
    Defined(DefinedMeasure),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefinedMeasure {
    pub name: String,
    pub expression: String,
}

/// An unusable spec or model input. The message names fields by position, never by value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticError(pub String);

impl fmt::Display for SemanticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SemanticError {}

fn bad(message: impl Into<String>) -> SemanticError {
    SemanticError(message.into())
}

/// Parse a JSON or YAML output spec. A syntax or shape error reports its line and column only.
pub fn parse_output_spec(text: &str) -> Result<OutputSpec, SemanticError> {
    if text.len() > MAX_OUTPUT_SPEC_BYTES {
        return Err(bad(format!(
            "the output spec exceeds the {MAX_OUTPUT_SPEC_BYTES}-byte limit"
        )));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let spec: OutputSpec = if text.trim_start().starts_with('{') {
        serde_json::from_str(text).map_err(|e| {
            bad(format!(
                "not a {OUTPUT_SPEC} document (line {}, column {})",
                e.line(),
                e.column()
            ))
        })?
    } else {
        serde_yaml::from_str(text).map_err(|e| {
            let at = e
                .location()
                .map(|l| format!(" (line {}, column {})", l.line(), l.column()))
                .unwrap_or_default();
            bad(format!("not a {OUTPUT_SPEC} document{at}"))
        })?
    };
    validate_spec(&spec)?;
    Ok(spec)
}

fn validate_spec(spec: &OutputSpec) -> Result<(), SemanticError> {
    if spec.spec != OUTPUT_SPEC {
        return Err(bad(format!("spec: expected {OUTPUT_SPEC}")));
    }
    if spec.outputs.is_empty() {
        return Err(bad("outputs: at least one output is required"));
    }
    if spec.outputs.len() > MAX_SPEC_OUTPUTS {
        return Err(bad(format!(
            "outputs: at most {MAX_SPEC_OUTPUTS} outputs are accepted"
        )));
    }
    let mut ids = BTreeSet::new();
    for (i, o) in spec.outputs.iter().enumerate() {
        let at = format!("outputs[{i}]");
        if o.id.is_empty() || !ids.insert(o.id.as_str()) {
            return Err(bad(format!("{at}.id: empty or repeated")));
        }
        if o.families.is_empty() {
            if o.source.as_deref().unwrap_or("").is_empty() {
                return Err(bad(format!("{at}.source: required without families")));
            }
            if o.measures.is_empty() {
                return Err(bad(format!(
                    "{at}.measures: at least one measure is required"
                )));
            }
            if o.merge.is_some() || !o.keys.is_empty() {
                return Err(bad(format!("{at}.merge: needs families")));
            }
        } else {
            if o.source.is_some()
                || !o.group_by.is_empty()
                || !o.filters.is_empty()
                || !o.measures.is_empty()
            {
                return Err(bad(format!(
                    "{at}: families replace source, group_by, where and measures"
                )));
            }
            if o.merge.is_none() {
                return Err(bad(format!("{at}.merge: required with families")));
            }
            if o.merge == Some(MergeKind::Stack) && !o.keys.is_empty() {
                return Err(bad(format!("{at}.keys: only a full_outer merge has keys")));
            }
            let mut names = BTreeSet::new();
            for (f, fam) in o.families.iter().enumerate() {
                let here = format!("{at}.families[{f}]");
                if fam.name.is_empty() || !names.insert(fam.name.as_str()) {
                    return Err(bad(format!("{here}.name: empty or repeated")));
                }
                if fam.source.is_empty() {
                    return Err(bad(format!("{here}.source: empty")));
                }
                if fam.measures.is_empty() {
                    return Err(bad(format!(
                        "{here}.measures: at least one measure is required"
                    )));
                }
            }
        }
    }
    for (i, t) in spec.tables.iter().enumerate() {
        if t.source.is_empty() {
            return Err(bad(format!("tables[{i}].source: empty")));
        }
        if t.rows.is_some_and(|r| !r.is_finite() || r < 0.0) {
            return Err(bad(format!(
                "tables[{i}].rows: expected a finite number >= 0"
            )));
        }
        if t.distinct.values().any(|d| !d.is_finite() || *d < 1.0) {
            return Err(bad(format!(
                "tables[{i}].distinct: expected finite numbers >= 1"
            )));
        }
    }
    Ok(())
}

// ================================================================================ report

/// Why a measure could not be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// The source is not in the model.
    UnknownSource,
    /// Several sources of the model have the name.
    AmbiguousSource,
    /// The source (or a joined one) reads no single table: it is built from SQL.
    SourceNotATable,
    /// The measure is not a measure of the source.
    UnknownMeasure,
    /// The measure's expression (or a filter) could not be read.
    ExpressionUnreadable,
    /// A function other than `sum`, `avg`, `min`, `max` and `count`.
    UnsupportedFunction,
    /// A construct the planner does not read (strings, filters on a measure reference, ...).
    UnsupportedExpression,
    /// A column outside an aggregate.
    BareColumnInMeasure,
    /// An aggregate of an expression, or of a column a dimension computes.
    ComputedArgument,
    /// A group-by or filter path reaches a dimension that is an expression.
    ComputedDimension,
    /// A group-by or filter path ends in a join, a measure or a view.
    NotADimension,
    /// A path names a join the source does not have.
    UnknownJoin,
    /// A `join_many` between the fact and a grouped or filtered attribute would repeat fact rows.
    JoinFansOut,
    /// A `join_cross` repeats fact rows.
    CrossJoin,
    /// The kind of a join could not be read.
    JoinKindUnknown,
    /// The `on` or `with` condition is not a conjunction of column equalities.
    JoinConditionUnreadable,
    /// A join column is computed by a dimension.
    JoinKeyComputed,
    /// `with column` on a joined source that states no `primary_key`.
    JoinKeyUnknown,
    /// The joined source or table could not be found.
    JoinTargetUnknown,
    /// A many-to-one joined source carries `where:` filters, which a join to a dimension cannot
    /// express.
    JoinedSourceFiltered,
    /// An aggregate of a field of a `join_one` source (Malloy's symmetric-aggregate rules apply).
    AggregateAcrossOneJoin,
    /// An aggregate path with more than one join.
    NestedAggregatePath,
    /// The join columns of a `join_many` are not a declared key of the base source, so the
    /// joined facts cannot be joined back to it.
    ReverseKeyUnknown,
    /// A filter other than comparisons of paths with literals joined by `and`.
    FilterNotRepresentable,
    /// An aggregate (such as `avg`) of a ratio measure.
    AverageOfRatio,
    /// An aggregate of another measure.
    AggregateOfMeasure,
    /// A measure defined through itself.
    CyclicMeasure,
    /// A `pick` condition reading something other than group-by columns.
    PickConditionNotOnGrain,
    /// Two tables would take the same name in one cube.
    LabelCollision,
    /// The families of a merge do not have as many group-by paths as `keys`.
    MergeKeysMismatch,
    /// A measure name repeats within the output.
    DuplicateMeasureName,
}

impl ReasonCode {
    /// Every code, in declaration order.
    pub const ALL: [ReasonCode; 31] = [
        ReasonCode::UnknownSource,
        ReasonCode::AmbiguousSource,
        ReasonCode::SourceNotATable,
        ReasonCode::UnknownMeasure,
        ReasonCode::ExpressionUnreadable,
        ReasonCode::UnsupportedFunction,
        ReasonCode::UnsupportedExpression,
        ReasonCode::BareColumnInMeasure,
        ReasonCode::ComputedArgument,
        ReasonCode::ComputedDimension,
        ReasonCode::NotADimension,
        ReasonCode::UnknownJoin,
        ReasonCode::JoinFansOut,
        ReasonCode::CrossJoin,
        ReasonCode::JoinKindUnknown,
        ReasonCode::JoinConditionUnreadable,
        ReasonCode::JoinKeyComputed,
        ReasonCode::JoinKeyUnknown,
        ReasonCode::JoinTargetUnknown,
        ReasonCode::JoinedSourceFiltered,
        ReasonCode::AggregateAcrossOneJoin,
        ReasonCode::NestedAggregatePath,
        ReasonCode::ReverseKeyUnknown,
        ReasonCode::FilterNotRepresentable,
        ReasonCode::AverageOfRatio,
        ReasonCode::AggregateOfMeasure,
        ReasonCode::CyclicMeasure,
        ReasonCode::PickConditionNotOnGrain,
        ReasonCode::LabelCollision,
        ReasonCode::MergeKeysMismatch,
        ReasonCode::DuplicateMeasureName,
    ];

    fn at(self, detail: impl Into<String>) -> Reason {
        Reason {
            code: self,
            detail: detail.into(),
        }
    }
}

/// A typed reason and what it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub code: ReasonCode,
    /// Sources, aliases, columns and measures, never a value.
    pub detail: String,
}

/// How a measure rolls up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Additivity {
    /// `SUM`, `COUNT`, and sums, differences and constant multiples of them.
    Additive,
    /// `MIN`, `MAX`.
    MinMax,
    /// `AVG`, kept as a sum and a count.
    Decomposable,
    /// `COUNT DISTINCT`: rolls up only to the grain it counts at.
    Distinct,
    /// A quotient of two rolled-up components.
    Ratio,
    /// A `pick` over rolled-up components.
    Conditional,
    /// Any other arithmetic of rolled-up components.
    Derived,
}

/// The coverage of a spec: how much could be planned, and why the rest could not.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SemanticReport {
    /// Always [`OUTPUT_SPEC`].
    pub spec: String,
    pub measures_total: usize,
    pub measures_covered: usize,
    /// `measures_covered / measures_total`, rounded to four decimals.
    pub share_covered: f64,
    /// Every measure of the spec, in spec order.
    pub measures: Vec<MeasureCoverage>,
    /// The joins of every cube planned from the spec.
    pub join_plans: Vec<JoinPlan>,
    /// How the cubes of one output combine.
    pub merges: Vec<MergePlan>,
}

/// One measure of the spec.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MeasureCoverage {
    /// The spec output's id.
    pub output: String,
    /// The family name, for an output with `families`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    pub name: String,
    pub covered: bool,
    /// Present exactly when the measure is not covered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    /// The tables the measure is aggregated on, in order of first use.
    pub base_fact: Vec<String>,
    /// The group-by columns as `TABLE.COLUMN` of the cube.
    pub grain: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additivity: Option<Additivity>,
    /// The arithmetic over the components, applied after aggregation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    pub components: Vec<Component>,
    /// For a ratio: the components of the numerator.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub numerator: Vec<String>,
    /// For a ratio: the components of the denominator.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub denominator: Vec<String>,
}

/// One aggregate computed by a cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Component {
    /// The measure's name in the cube.
    pub name: String,
    /// The id of the cube-plan output holding it.
    pub cube: String,
    pub agg: Agg,
    /// `TABLE.COLUMN`; absent for `COUNT(*)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
}

/// The joins of one planned cube.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinPlan {
    /// The cube-plan output id.
    pub cube: String,
    pub fact: String,
    pub joins: Vec<DimPlan>,
}

/// One dimension joined to a cube's fact.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DimPlan {
    /// The dimension's name in the cube (`a>b` for a chain).
    pub dim: String,
    /// The aliases from the base source, as written in the spec.
    pub path: String,
    /// The columns of the dimension that identify one row, when declared.
    pub key: Vec<String>,
    /// The joins in order, each checked.
    pub steps: Vec<JoinStep>,
    /// The dimension as SQL tables and join conditions.
    pub definition: String,
}

/// One checked join.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JoinStep {
    pub from: String,
    pub alias: String,
    pub to: String,
    /// Always `many_to_one`: a join that could fan out is refused, not planned.
    pub cardinality: &'static str,
    pub on: Vec<StepColumns>,
    /// Always false for a planned join.
    pub fan_out: bool,
    /// `declared_key`, `with_primary_key`, `join_one_declaration` or `base_key_declared`.
    pub evidence: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepColumns {
    pub from_column: String,
    pub to_column: String,
}

/// How the cubes of one output (or family) combine into its result.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MergePlan {
    pub output: String,
    /// `left_from_base`, `full_outer` or `stack`.
    pub kind: &'static str,
    /// The shared grain: columns, or the spec's `keys`.
    pub keys: Vec<String>,
    pub cubes: Vec<MergeCube>,
    pub note: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MergeCube {
    pub name: String,
    pub cube: String,
}

/// The cube-plan input a spec translates to, and its coverage.
#[derive(Debug, Clone, PartialEq)]
pub struct Translation {
    pub outputs: Vec<CubeSpec>,
    pub tables: Vec<TableDecl>,
    pub report: SemanticReport,
}

// ================================================================================ lexer

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Id(String),
    Num(String),
    Str(String),
    P(char),
}

impl Tok {
    fn is_id(&self, word: &str) -> bool {
        matches!(self, Tok::Id(w) if w.eq_ignore_ascii_case(word))
    }
}

fn lex(text: &str) -> Result<Vec<Tok>, ()> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Tok::Id(chars[start..i].iter().collect()));
        } else if c == '`' {
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i] != '`' {
                i += 1;
            }
            if i >= chars.len() {
                return Err(());
            }
            out.push(Tok::Id(chars[start..i].iter().collect()));
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            out.push(Tok::Num(chars[start..i].iter().collect()));
        } else if c == '\'' || c == '"' {
            let quote = c;
            i += 1;
            let mut s = String::new();
            loop {
                match chars.get(i) {
                    None => return Err(()),
                    Some('\\') if i + 1 < chars.len() => {
                        s.push(chars[i + 1]);
                        i += 2;
                    }
                    Some(&q) if q == quote => {
                        i += 1;
                        break;
                    }
                    Some(&ch) => {
                        s.push(ch);
                        i += 1;
                    }
                }
            }
            out.push(Tok::Str(s));
        } else {
            out.push(Tok::P(c));
            i += 1;
        }
    }
    Ok(out)
}

/// `a.b.c` as parts, when the tokens are exactly a dotted path of names.
fn dotted(toks: &[Tok]) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut expect_name = true;
    for t in toks {
        match (t, expect_name) {
            (Tok::Id(n), true) => {
                parts.push(n.clone());
                expect_name = false;
            }
            (Tok::P('.'), false) => expect_name = true,
            _ => return None,
        }
    }
    (!expect_name && !parts.is_empty()).then_some(parts)
}

fn is_name(s: &str) -> bool {
    s.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ================================================================================ expression

#[derive(Debug, Clone)]
enum Node {
    Atom(usize),
    Num(String),
    Neg(Box<Node>),
    Bin(char, Box<Node>, Box<Node>),
    Pick {
        arms: Vec<(Node, Vec<Tok>)>,
        other: Option<Box<Node>>,
    },
}

/// One aggregate of an expression.
#[derive(Debug, Clone)]
struct AtomDef {
    /// `Some(alias)`: aggregated on the target of the base's `join_many` `alias`.
    route: Option<String>,
    /// The source the aggregate's fact is.
    fact: usize,
    agg: Agg,
    /// A column of `fact`; absent for `COUNT(*)`.
    column: Option<String>,
    /// The tokens of the `{ where: ... }` filter, if any.
    filter: Vec<Tok>,
}

struct Parser<'a> {
    eng: &'a Engine<'a>,
    toks: Vec<Tok>,
    pos: usize,
    atoms: Vec<AtomDef>,
    stack: Vec<(usize, String)>,
}

type R<T> = Result<T, Reason>;

fn unreadable(what: &str) -> Reason {
    ReasonCode::ExpressionUnreadable.at(what)
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::P(c)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn keyword_ahead(&self) -> bool {
        self.peek()
            .is_some_and(|t| t.is_id("when") || t.is_id("else") || t.is_id("pick"))
    }

    /// Parse the whole of `text` as one expression of source `ctx`.
    fn text(&mut self, text: &str, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        if depth > MAX_DEPTH {
            return Err(ReasonCode::CyclicMeasure.at("measures nest too deeply"));
        }
        let toks = lex(text).map_err(|()| unreadable("an unterminated string or name"))?;
        let saved = (std::mem::take(&mut self.toks), self.pos);
        self.toks = toks;
        self.pos = 0;
        let node = self.expr(ctx, route, depth);
        let done = self.pos >= self.toks.len();
        self.toks = saved.0;
        self.pos = saved.1;
        let node = node?;
        if !done {
            return Err(unreadable("text after the expression"));
        }
        Ok(node)
    }

    fn expr(&mut self, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        if self.peek().is_some_and(|t| t.is_id("pick")) {
            return self.pick(ctx, route, depth);
        }
        self.add(ctx, route, depth)
    }

    fn pick(&mut self, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        let mut arms = Vec::new();
        while self.peek().is_some_and(|t| t.is_id("pick")) {
            self.pos += 1;
            let value = self.add(ctx, route, depth)?;
            if !self.peek().is_some_and(|t| t.is_id("when")) {
                return Err(unreadable("pick without when"));
            }
            self.pos += 1;
            let start = self.pos;
            let mut level = 0usize;
            while let Some(t) = self.peek() {
                match t {
                    Tok::P('(') => level += 1,
                    Tok::P(')') => level = level.saturating_sub(1),
                    t if level == 0 && (t.is_id("pick") || t.is_id("else")) => break,
                    _ => {}
                }
                self.pos += 1;
            }
            let cond = self.toks[start..self.pos].to_vec();
            if cond.is_empty() {
                return Err(unreadable("pick with an empty condition"));
            }
            arms.push((value, cond));
        }
        let other = if self.peek().is_some_and(|t| t.is_id("else")) {
            self.pos += 1;
            Some(Box::new(self.add(ctx, route, depth)?))
        } else {
            None
        };
        Ok(Node::Pick { arms, other })
    }

    fn add(&mut self, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        let mut left = self.mul(ctx, route, depth)?;
        loop {
            let op = match self.peek() {
                Some(Tok::P('+')) => '+',
                Some(Tok::P('-')) => '-',
                _ => return Ok(left),
            };
            self.pos += 1;
            let right = self.mul(ctx, route, depth)?;
            left = Node::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn mul(&mut self, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        let mut left = self.unary(ctx, route, depth)?;
        loop {
            let op = match self.peek() {
                Some(Tok::P('*')) => '*',
                Some(Tok::P('/')) => '/',
                _ => return Ok(left),
            };
            self.pos += 1;
            let right = self.unary(ctx, route, depth)?;
            left = Node::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        if self.eat('-') {
            return Ok(Node::Neg(Box::new(self.unary(ctx, route, depth)?)));
        }
        self.primary(ctx, route, depth)
    }

    fn primary(&mut self, ctx: usize, route: &Option<String>, depth: usize) -> R<Node> {
        match self.peek().cloned() {
            None => Err(unreadable("the expression ends early")),
            Some(Tok::Num(n)) => {
                self.pos += 1;
                Ok(Node::Num(n))
            }
            Some(Tok::Str(_)) => Err(ReasonCode::UnsupportedExpression.at("a string in a measure")),
            Some(Tok::P('(')) => {
                self.pos += 1;
                let inner = self.expr(ctx, route, depth)?;
                if !self.eat(')') {
                    return Err(unreadable("an unclosed parenthesis"));
                }
                Ok(inner)
            }
            Some(Tok::Id(_)) if self.keyword_ahead() => Err(unreadable("a misplaced keyword")),
            Some(Tok::Id(first)) => {
                self.pos += 1;
                let mut path = vec![first];
                while self.peek() == Some(&Tok::P('.')) {
                    match self.toks.get(self.pos + 1) {
                        Some(Tok::Id(n)) => {
                            path.push(n.clone());
                            self.pos += 2;
                        }
                        _ => return Err(unreadable("a path ends in a dot")),
                    }
                }
                if self.peek() == Some(&Tok::P('(')) {
                    self.call(ctx, route, path, depth)
                } else {
                    self.reference(ctx, route, &path, depth)
                }
            }
            Some(Tok::P(c)) => Err(ReasonCode::UnsupportedExpression.at(format!(
                "the character {c} is not part of a supported measure"
            ))),
        }
    }

    /// The arguments of a call, split at top-level commas; the cursor is on `(`.
    fn args(&mut self) -> R<Vec<Vec<Tok>>> {
        self.pos += 1;
        let mut args: Vec<Vec<Tok>> = vec![Vec::new()];
        let mut level = 0usize;
        loop {
            let Some(t) = self.peek().cloned() else {
                return Err(unreadable("an unclosed call"));
            };
            self.pos += 1;
            match t {
                Tok::P('(') => {
                    level += 1;
                    args.last_mut().expect("one").push(t);
                }
                Tok::P(')') if level == 0 => break,
                Tok::P(')') => {
                    level -= 1;
                    args.last_mut().expect("one").push(t);
                }
                Tok::P(',') if level == 0 => args.push(Vec::new()),
                t => args.last_mut().expect("one").push(t),
            }
        }
        if args.len() == 1 && args[0].is_empty() {
            args.clear();
        }
        Ok(args)
    }

    fn call(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        mut path: Vec<String>,
        _depth: usize,
    ) -> R<Node> {
        let name = path.pop().expect("a name").to_lowercase();
        let recv = path;
        let args = self.args()?;
        let agg = match name.as_str() {
            "sum" => Agg::Sum,
            "avg" => Agg::Avg,
            "min" => Agg::Min,
            "max" => Agg::Max,
            "count" => Agg::Count,
            _ => return Err(ReasonCode::UnsupportedFunction.at(format!("function {name}"))),
        };
        // the aggregated path: a receiver (`x.sum()`) or the argument (`sum(x)`)
        let mut arg: Option<Vec<String>> = None;
        if !recv.is_empty() {
            if !args.is_empty() {
                return Err(unreadable("a call on a path with arguments"));
            }
            arg = Some(recv);
        } else if let Some(first) = args.first() {
            if args.len() > 1 {
                return Err(ReasonCode::UnsupportedExpression.at("an aggregate of several values"));
            }
            let toks: &[Tok] = if first.first().is_some_and(|t| t.is_id("distinct")) {
                &first[1..]
            } else {
                first
            };
            match dotted(toks) {
                Some(p) => arg = Some(p),
                None => {
                    return Err(ReasonCode::ComputedArgument
                        .at(format!("the argument of {name} is an expression")))
                }
            }
        }
        let mut out = AtomDef {
            route: route.clone(),
            fact: ctx,
            agg,
            column: None,
            filter: Vec::new(),
        };
        match arg {
            None => {
                if agg != Agg::Count {
                    return Err(unreadable("an aggregate without a column"));
                }
            }
            Some(parts) => {
                let (head, rest) = parts.split_first().expect("a part");
                // `alias.count()`: the rows of a joined source
                if rest.is_empty() && agg == Agg::Count {
                    if let Some(join) = self.eng.join_of(ctx, head) {
                        let _ = join;
                        self.cross(ctx, route, head, &mut out)?;
                        return self.finish_atom(ctx, out);
                    }
                }
                if let Some(measure) = self.eng.measure_of(ctx, head) {
                    if rest.is_empty() {
                        return Err(self.eng.of_measure(ctx, &measure, &name));
                    }
                }
                let column = if rest.is_empty() {
                    self.eng.dim_column(ctx, head, true)?
                } else {
                    self.cross(ctx, route, head, &mut out)?;
                    if rest.len() > 1 {
                        return Err(ReasonCode::NestedAggregatePath
                            .at(format!("{} reaches through several joins", parts.join("."))));
                    }
                    if let Some(measure) = self.eng.measure_of(out.fact, &rest[0]) {
                        return Err(self.eng.of_measure(out.fact, &measure, &name));
                    }
                    self.eng.dim_column(out.fact, &rest[0], true)?
                };
                // `count(x)` counts distinct values of x
                if agg == Agg::Count {
                    out.agg = Agg::CountDistinct;
                }
                out.column = Some(column);
            }
        }
        self.finish_atom(ctx, out)
    }

    /// Move the atom onto the target of the base's `join_many` `alias`.
    fn cross(&self, ctx: usize, route: &Option<String>, alias: &str, out: &mut AtomDef) -> R<()> {
        if route.is_some() {
            return Err(ReasonCode::NestedAggregatePath
                .at(format!("{alias} is reached through another join_many")));
        }
        let hop = self.eng.hop(ctx, alias)?;
        match hop.kind.as_str() {
            "many" => {}
            "one" => {
                return Err(ReasonCode::AggregateAcrossOneJoin.at(format!(
                    "{alias} is a join_one: an aggregate of its fields follows Malloy symmetric-aggregate rules, which are not planned"
                )))
            }
            "cross" => return Err(ReasonCode::CrossJoin.at(format!("{alias} is a join_cross"))),
            _ => {
                return Err(
                    ReasonCode::JoinKindUnknown.at(format!("the kind of join {alias} is unknown"))
                )
            }
        }
        let Some(target) = hop.target else {
            return Err(ReasonCode::JoinTargetUnknown
                .at(format!("{alias} joins a table, not a source of the model")));
        };
        out.route = Some(alias.to_string());
        out.fact = target;
        Ok(())
    }

    fn finish_atom(&mut self, _ctx: usize, mut atom: AtomDef) -> R<Node> {
        // an optional `{ where: condition }` or `{ ? condition }`
        if self.peek() == Some(&Tok::P('{')) {
            self.pos += 1;
            let start = self.pos;
            while self.peek().is_some() && self.peek() != Some(&Tok::P('}')) {
                self.pos += 1;
            }
            if !self.eat('}') {
                return Err(unreadable("an unclosed filter block"));
            }
            let mut inner = self.toks[start..self.pos - 1].to_vec();
            if inner.first().is_some_and(|t| t.is_id("where")) && inner.get(1) == Some(&Tok::P(':'))
            {
                inner.drain(..2);
            } else if inner.first() == Some(&Tok::P('?')) {
                inner.remove(0);
            } else {
                return Err(ReasonCode::UnsupportedExpression
                    .at("a block other than a where: filter after an aggregate"));
            }
            atom.filter = inner;
        }
        self.atoms.push(atom);
        Ok(Node::Atom(self.atoms.len() - 1))
    }

    /// A name that is not a call: another measure of the source, or `alias.measure` of a joined
    /// source.
    fn reference(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        path: &[String],
        depth: usize,
    ) -> R<Node> {
        if self.peek() == Some(&Tok::P('{')) {
            return Err(
                ReasonCode::UnsupportedExpression.at("a filter block on a reference to a measure")
            );
        }
        let (head, rest) = path.split_first().expect("a part");
        if rest.is_empty() {
            let Some(measure) = self.eng.measure_of(ctx, head) else {
                return Err(if self.eng.join_of(ctx, head).is_some() {
                    ReasonCode::UnsupportedExpression.at(format!("{head} is a join, not a measure"))
                } else if self.eng.is_dimension(ctx, head) {
                    ReasonCode::BareColumnInMeasure
                        .at(format!("{head} is read outside an aggregate"))
                } else {
                    ReasonCode::UnknownMeasure.at(format!(
                        "{head} is not a measure of {}",
                        self.eng.src(ctx).name
                    ))
                });
            };
            return self.expand(ctx, route, &measure, depth);
        }
        // `alias.measure`: a measure of a joined many-side source
        let mut shell = AtomDef {
            route: route.clone(),
            fact: ctx,
            agg: Agg::Count,
            column: None,
            filter: Vec::new(),
        };
        if rest.len() > 1 {
            return Err(ReasonCode::NestedAggregatePath
                .at(format!("{} reaches through several joins", path.join("."))));
        }
        self.cross(ctx, route, head, &mut shell)?;
        let Some(measure) = self.eng.measure_of(shell.fact, &rest[0]) else {
            return Err(ReasonCode::UnknownMeasure.at(format!(
                "{} is not a measure of {}",
                rest[0],
                self.eng.src(shell.fact).name
            )));
        };
        self.expand(shell.fact, &shell.route, &measure, depth)
    }

    fn expand(
        &mut self,
        ctx: usize,
        route: &Option<String>,
        measure: &(String, String),
        depth: usize,
    ) -> R<Node> {
        let key = (ctx, measure.0.to_lowercase());
        if self.stack.contains(&key) {
            return Err(ReasonCode::CyclicMeasure.at(format!("{} uses itself", measure.0)));
        }
        self.stack.push(key);
        let node = self.text(&measure.1, ctx, route, depth + 1);
        self.stack.pop();
        node
    }
}

fn is_ratio(node: &Node) -> bool {
    matches!(node, Node::Bin('/', _, _))
}

fn atoms_of(node: &Node, out: &mut Vec<usize>) {
    match node {
        Node::Atom(i) => out.push(*i),
        Node::Num(_) => {}
        Node::Neg(n) => atoms_of(n, out),
        Node::Bin(_, a, b) => {
            atoms_of(a, out);
            atoms_of(b, out);
        }
        Node::Pick { arms, other } => {
            for (n, _) in arms {
                atoms_of(n, out);
            }
            if let Some(n) = other {
                atoms_of(n, out);
            }
        }
    }
}

fn linear(node: &Node, atoms: &[AtomDef]) -> bool {
    match node {
        Node::Atom(i) => matches!(atoms[*i].agg, Agg::Sum | Agg::Count),
        Node::Num(_) => true,
        Node::Neg(n) => linear(n, atoms),
        Node::Bin('+' | '-', a, b) => linear(a, atoms) && linear(b, atoms),
        Node::Bin('*', a, b) => {
            (matches!(**a, Node::Num(_)) && linear(b, atoms))
                || (matches!(**b, Node::Num(_)) && linear(a, atoms))
        }
        _ => false,
    }
}

fn additivity(node: &Node, atoms: &[AtomDef]) -> Additivity {
    match node {
        Node::Atom(i) => match atoms[*i].agg {
            Agg::Sum | Agg::Count => Additivity::Additive,
            Agg::Min | Agg::Max => Additivity::MinMax,
            Agg::Avg => Additivity::Decomposable,
            Agg::CountDistinct => Additivity::Distinct,
        },
        Node::Pick { .. } => Additivity::Conditional,
        n if is_ratio(n) => Additivity::Ratio,
        n if linear(n, atoms) => Additivity::Additive,
        _ => Additivity::Derived,
    }
}

// ================================================================================ engine

/// The base of a join plan: a table and how the next dimension joins to it.
#[derive(Debug, Clone)]
struct Hop {
    alias: String,
    owner: String,
    kind: String,
    /// `(column of the owner, column of the target)`.
    pairs: Vec<(String, String)>,
    /// The target's table, as named in the cube.
    label: String,
    target: Option<usize>,
    key: Vec<String>,
    evidence: &'static str,
    filtered: bool,
}

struct Walked {
    hops: Vec<Hop>,
    column: String,
}

struct Engine<'a> {
    model: &'a MalloyModel,
    tables: &'a [SpecTable],
}

impl<'a> Engine<'a> {
    fn src(&self, i: usize) -> &'a MalloySourceRecord {
        &self.model.sources[i]
    }

    fn find_source(&self, name: &str) -> R<usize> {
        let wanted = name.trim().trim_matches('`');
        let found: Vec<usize> = (0..self.model.sources.len())
            .filter(|&i| self.src(i).name.eq_ignore_ascii_case(wanted))
            .collect();
        match found.as_slice() {
            [one] => Ok(*one),
            [] => Err(ReasonCode::UnknownSource.at(format!("no source named {wanted}"))),
            _ => Err(ReasonCode::AmbiguousSource.at(format!("several sources are named {wanted}"))),
        }
    }

    fn table_of(&self, i: usize) -> R<String> {
        let s = self.src(i);
        match (&s.table, s.sql) {
            (Some(t), false) => Ok(t.clone()),
            _ => {
                Err(ReasonCode::SourceNotATable
                    .at(format!("{} does not read a single table", s.name)))
            }
        }
    }

    fn spec_table(&self, i: usize) -> Option<&'a SpecTable> {
        let name = &self.src(i).name;
        self.tables
            .iter()
            .find(|t| t.source.eq_ignore_ascii_case(name))
    }

    fn key_of(&self, i: usize) -> Vec<String> {
        if let Some(t) = self.spec_table(i) {
            if !t.key.is_empty() {
                return t.key.clone();
            }
        }
        self.src(i).primary_key.iter().cloned().collect()
    }

    fn decl_of(&self, i: usize, label: &str) -> TableDecl {
        let spec = self.spec_table(i);
        TableDecl {
            name: label.to_string(),
            rows: spec.and_then(|t| t.rows),
            key: self.key_of(i),
            distinct: spec.map(|t| t.distinct.clone()).unwrap_or_default(),
        }
    }

    fn join_of(&self, owner: usize, alias: &str) -> Option<&'a MalloyJoinRecord> {
        self.src(owner)
            .joins
            .iter()
            .find(|j| j.alias.eq_ignore_ascii_case(alias))
    }

    /// `(name, expression)` of a measure of the source.
    fn measure_of(&self, owner: usize, name: &str) -> Option<(String, String)> {
        self.src(owner)
            .measures
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
            .map(|m| (m.name.clone(), m.expression.clone()))
    }

    fn is_dimension(&self, owner: usize, name: &str) -> bool {
        self.src(owner)
            .dimensions
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(name))
    }

    /// The error of an aggregate applied to a measure.
    fn of_measure(&self, owner: usize, measure: &(String, String), func: &str) -> Reason {
        let mut parser = Parser {
            eng: self,
            toks: Vec::new(),
            pos: 0,
            atoms: Vec::new(),
            stack: vec![(owner, measure.0.to_lowercase())],
        };
        let ratio = parser
            .text(&measure.1, owner, &None, 1)
            .map(|n| is_ratio(&n))
            .unwrap_or(false);
        if ratio {
            ReasonCode::AverageOfRatio.at(format!(
                "{func} of {}, a ratio: aggregate its numerator and denominator instead",
                measure.0
            ))
        } else {
            ReasonCode::AggregateOfMeasure.at(format!("{func} of {}, itself a measure", measure.0))
        }
    }

    /// The column a dimension or column name stands for.
    fn dim_column(&self, owner: usize, name: &str, measure_arg: bool) -> R<String> {
        match self
            .src(owner)
            .dimensions
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name))
        {
            None => Ok(name.to_string()),
            Some(d) => {
                let e = d.expression.trim();
                let plain = e.trim_matches('`');
                if is_name(plain) && (plain.len() + 2 == e.len() || plain.len() == e.len()) {
                    Ok(plain.to_string())
                } else if measure_arg {
                    Err(ReasonCode::ComputedArgument.at(format!(
                        "{name} of {} is an expression",
                        self.src(owner).name
                    )))
                } else {
                    Err(ReasonCode::ComputedDimension.at(format!(
                        "{name} of {} is an expression",
                        self.src(owner).name
                    )))
                }
            }
        }
    }

    /// The join `alias` of `owner`, with its condition read.
    fn hop(&self, owner: usize, alias: &str) -> R<Hop> {
        let Some(join) = self.join_of(owner, alias) else {
            return Err(
                ReasonCode::UnknownJoin.at(format!("{} has no join {alias}", self.src(owner).name))
            );
        };
        let owner_name = self.src(owner).name.clone();
        let (target, label, filtered) = match join.target_type.as_str() {
            "source" => {
                let found = join.target_file.as_ref().and_then(|f| {
                    self.model
                        .sources
                        .iter()
                        .position(|s| s.file == *f && s.name.eq_ignore_ascii_case(&join.target))
                });
                let Some(t) = found else {
                    return Err(ReasonCode::JoinTargetUnknown.at(format!(
                        "the source {} joined as {alias} was not found",
                        join.target
                    )));
                };
                let label = self.table_of(t)?;
                (Some(t), label, !self.src(t).filters.is_empty())
            }
            "table" => (None, join.target.clone(), false),
            _ => {
                return Err(ReasonCode::JoinTargetUnknown
                    .at(format!("what {alias} joins could not be read")))
            }
        };
        let (pairs, evidence) = if join.kind == "cross" {
            (Vec::new(), "none")
        } else {
            self.pairs(owner, join, target)?
        };
        let key = target.map(|t| self.key_of(t)).unwrap_or_default();
        let evidence = if evidence == "with_primary_key" {
            evidence
        } else {
            let to: BTreeSet<String> = pairs.iter().map(|(_, t)| t.to_lowercase()).collect();
            let k: BTreeSet<String> = key.iter().map(|c| c.to_lowercase()).collect();
            if !k.is_empty() && k == to {
                "declared_key"
            } else {
                "join_one_declaration"
            }
        };
        // several joins of the owner to one table need distinct names
        let same = self
            .src(owner)
            .joins
            .iter()
            .filter(|j| {
                j.target_type == join.target_type
                    && (j.target.eq_ignore_ascii_case(&join.target)
                        || self.join_table(j).is_some_and(|t| t == label))
            })
            .count();
        let label = if same > 1 {
            format!("{label}@{}", join.alias)
        } else {
            label
        };
        Ok(Hop {
            alias: join.alias.clone(),
            owner: owner_name,
            kind: join.kind.clone(),
            pairs,
            label,
            target,
            key,
            evidence,
            filtered,
        })
    }

    fn join_table(&self, j: &MalloyJoinRecord) -> Option<String> {
        match j.target_type.as_str() {
            "table" => Some(j.target.clone()),
            "source" => j
                .target_file
                .as_ref()
                .and_then(|f| {
                    self.model
                        .sources
                        .iter()
                        .position(|s| s.file == *f && s.name.eq_ignore_ascii_case(&j.target))
                })
                .and_then(|t| self.table_of(t).ok()),
            _ => None,
        }
    }

    /// `(owner column, target column)` pairs of a join condition.
    fn pairs(
        &self,
        owner: usize,
        join: &MalloyJoinRecord,
        target: Option<usize>,
    ) -> R<(Vec<(String, String)>, &'static str)> {
        let unreadable = || {
            ReasonCode::JoinConditionUnreadable.at(format!(
                "the condition of join {} is not a conjunction of column equalities",
                join.alias
            ))
        };
        let toks: Vec<Tok> = join.condition.tokens.iter().map(|t| to_tok(t)).collect();
        if toks.is_empty() {
            return Err(unreadable());
        }
        if join.condition.with_key {
            let Some(parts) = dotted(&toks) else {
                return Err(unreadable());
            };
            let col = match parts.as_slice() {
                [c] => c.clone(),
                [s, c] if s.eq_ignore_ascii_case(&self.src(owner).name) => c.clone(),
                _ => return Err(unreadable()),
            };
            let Some(t) = target else {
                return Err(ReasonCode::JoinKeyUnknown.at(format!(
                    "join {} is to a table with no primary_key",
                    join.alias
                )));
            };
            let Some(pk) = self.src(t).primary_key.clone() else {
                return Err(ReasonCode::JoinKeyUnknown.at(format!(
                    "{} states no primary_key for join {}",
                    self.src(t).name,
                    join.alias
                )));
            };
            let from = self
                .dim_column(owner, &col, false)
                .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?;
            return Ok((vec![(from, pk)], "with_primary_key"));
        }
        let mut pairs = Vec::new();
        for group in toks.split(|t| t.is_id("and")) {
            let eq: Vec<usize> = group
                .iter()
                .enumerate()
                .filter(|(_, t)| **t == Tok::P('='))
                .map(|(i, _)| i)
                .collect();
            let [at] = eq.as_slice() else {
                return Err(unreadable());
            };
            let (Some(l), Some(r)) = (dotted(&group[..*at]), dotted(&group[*at + 1..])) else {
                return Err(unreadable());
            };
            let is_target = |p: &[String]| p.len() == 2 && p[0].eq_ignore_ascii_case(&join.alias);
            let (own, theirs) = match (is_target(&l), is_target(&r)) {
                (false, true) => (l, r),
                (true, false) => (r, l),
                _ => return Err(unreadable()),
            };
            let own_col = match own.as_slice() {
                [c] => c.clone(),
                [s, c] if s.eq_ignore_ascii_case(&self.src(owner).name) => c.clone(),
                _ => return Err(unreadable()),
            };
            let from = self
                .dim_column(owner, &own_col, false)
                .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?;
            let to = match target {
                Some(t) => self
                    .dim_column(t, &theirs[1], false)
                    .map_err(|r| ReasonCode::JoinKeyComputed.at(r.detail))?,
                None => theirs[1].clone(),
            };
            pairs.push((from, to));
        }
        if pairs.is_empty() {
            return Err(unreadable());
        }
        Ok((pairs, "join_one_declaration"))
    }

    /// Walk a path from `start` through `join_one` hops to a column.
    fn walk(&self, start: usize, parts: &[String]) -> R<Walked> {
        if parts.is_empty() || parts.iter().any(String::is_empty) {
            return Err(unreadable("an empty path"));
        }
        let mut cur = Some(start);
        let mut hops: Vec<Hop> = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let Some(here) = cur else {
                // past a join to a table: only its column remains
                if last {
                    return Ok(Walked {
                        hops,
                        column: part.clone(),
                    });
                }
                return Err(ReasonCode::JoinTargetUnknown
                    .at("a path continues past a joined table".to_string()));
            };
            if last {
                if self.join_of(here, part).is_some() {
                    return Err(ReasonCode::NotADimension
                        .at(format!("{part} of {} is a join", self.src(here).name)));
                }
                if self.measure_of(here, part).is_some() {
                    return Err(ReasonCode::NotADimension
                        .at(format!("{part} of {} is a measure", self.src(here).name)));
                }
                if self
                    .src(here)
                    .views
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(part))
                {
                    return Err(ReasonCode::NotADimension
                        .at(format!("{part} of {} is a view", self.src(here).name)));
                }
                let column = self.dim_column(here, part, false)?;
                return Ok(Walked { hops, column });
            }
            let hop = self.hop(here, part)?;
            match hop.kind.as_str() {
                "one" => {}
                "many" => {
                    return Err(ReasonCode::JoinFansOut.at(format!(
                        "{} is a join_many from {}: it would repeat rows of the fact",
                        hop.alias, hop.owner
                    )))
                }
                "cross" => {
                    return Err(ReasonCode::CrossJoin
                        .at(format!("{} is a join_cross from {}", hop.alias, hop.owner)))
                }
                _ => {
                    return Err(ReasonCode::JoinKindUnknown
                        .at(format!("the kind of join {} is unknown", hop.alias)))
                }
            }
            if hop.filtered {
                return Err(ReasonCode::JoinedSourceFiltered.at(format!(
                    "{} has where: filters a join to a dimension cannot express",
                    hop.alias
                )));
            }
            cur = hop.target;
            hops.push(hop);
        }
        Err(unreadable("an empty path"))
    }
}

fn to_tok(text: &str) -> Tok {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_ascii_alphanumeric() && c != '_' => Tok::P(c),
        (Some('\'' | '"'), _) => Tok::Str(text.to_string()),
        _ => Tok::Id(text.trim_matches('`').to_string()),
    }
}

// ================================================================================ families

#[derive(Debug, Clone)]
struct DimBuild {
    label: String,
    path: String,
    on: Vec<(String, String)>,
    key: Vec<String>,
    steps: Vec<JoinStep>,
    definition: String,
}

/// The way a `join_many` target is joined back to the base.
#[derive(Debug, Clone)]
struct Via {
    base: usize,
    root_label: String,
    /// `(fact column, base column)`.
    root_on: Vec<(String, String)>,
    root_key: Vec<String>,
    step: JoinStep,
}

#[derive(Debug, Clone)]
struct Family {
    fact: usize,
    fact_label: String,
    via: Option<Via>,
    dims: Vec<DimBuild>,
    group_by: Vec<String>,
    filters: Vec<Filter>,
    measures: Vec<Measure>,
    atoms: Vec<(String, String)>,
    tables: Vec<TableDecl>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Fact,
    Base,
}

/// What every family of one block shares.
struct Block<'a> {
    base: usize,
    group: Vec<Vec<String>>,
    filters: &'a [Filter],
}

fn step_of(h: &Hop) -> JoinStep {
    JoinStep {
        from: h.owner.clone(),
        alias: h.alias.clone(),
        to: h.label.clone(),
        cardinality: "many_to_one",
        on: h
            .pairs
            .iter()
            .map(|(f, t)| StepColumns {
                from_column: f.clone(),
                to_column: t.clone(),
            })
            .collect(),
        fan_out: false,
        evidence: h.evidence,
    }
}

impl Engine<'_> {
    fn new_family(&self, fact: usize, via: Option<Via>) -> R<Family> {
        let fact_label = self.table_of(fact)?;
        let tables = vec![self.decl_of(fact, &fact_label)];
        Ok(Family {
            fact,
            fact_label,
            via,
            dims: Vec::new(),
            group_by: Vec::new(),
            filters: Vec::new(),
            measures: Vec::new(),
            atoms: Vec::new(),
            tables,
        })
    }

    /// `TABLE.COLUMN` of a path, joining the dimensions it passes through.
    fn col_in(&self, fam: &mut Family, origin: Origin, parts: &[String]) -> R<String> {
        let start = match origin {
            Origin::Fact => fam.fact,
            Origin::Base => fam.via.as_ref().expect("a via family").base,
        };
        let walked = self.walk(start, parts)?;
        let root = match origin {
            Origin::Fact => None,
            Origin::Base => fam.via.clone(),
        };
        if walked.hops.is_empty() && root.is_none() {
            return Ok(format!("{}.{}", fam.fact_label, walked.column));
        }
        let mut labels: Vec<String> = Vec::new();
        if let Some(v) = &root {
            labels.push(v.root_label.clone());
        }
        for h in &walked.hops {
            let mut l = h.label.clone();
            if l == fam.fact_label || labels.contains(&l) {
                l = format!("{l}@{}", h.alias);
            }
            labels.push(l);
        }
        let label = labels.join(">");
        if !fam.dims.iter().any(|d| d.label == label) {
            let aliases: Vec<String> = walked.hops.iter().map(|h| h.alias.clone()).collect();
            let (on, key, mut steps, path) = match &root {
                Some(v) => (
                    v.root_on.clone(),
                    v.root_key.clone(),
                    vec![v.step.clone()],
                    std::iter::once(v.root_label.clone())
                        .chain(aliases)
                        .collect::<Vec<_>>()
                        .join("."),
                ),
                None => {
                    let first = &walked.hops[0];
                    let to: BTreeSet<String> =
                        first.pairs.iter().map(|(_, t)| t.to_lowercase()).collect();
                    let k: BTreeSet<String> = first.key.iter().map(|c| c.to_lowercase()).collect();
                    let key = if !k.is_empty() && k == to {
                        first.key.clone()
                    } else {
                        Vec::new()
                    };
                    (first.pairs.clone(), key, Vec::new(), aliases.join("."))
                }
            };
            steps.extend(walked.hops.iter().map(step_of));
            let definition = definition(&fam.fact_label, &root, &walked.hops, &labels);
            // the table the cube joins: a real table, or the virtual dimension of a chain
            if labels.len() == 1 {
                match (&root, walked.hops.first()) {
                    (Some(v), _) => fam.tables.push(self.decl_of(v.base, &v.root_label)),
                    (None, Some(h)) => match h.target {
                        Some(t) => fam.tables.push(self.decl_of(t, &label)),
                        None => fam.tables.push(TableDecl {
                            name: label.clone(),
                            rows: None,
                            key: Vec::new(),
                            distinct: BTreeMap::new(),
                        }),
                    },
                    (None, None) => {}
                }
            } else {
                fam.tables.push(TableDecl {
                    name: label.clone(),
                    rows: None,
                    key: key.clone(),
                    distinct: BTreeMap::new(),
                });
            }
            fam.dims.push(DimBuild {
                label: label.clone(),
                path,
                on,
                key,
                steps,
                definition,
            });
        }
        Ok(format!("{label}.{}", walked.column))
    }

    /// Row filters read from the text of a Malloy `where:`.
    fn filters_of(&self, fam: &mut Family, origin: Origin, toks: &[Tok]) -> R<Vec<Filter>> {
        let not_representable = |why: &str| ReasonCode::FilterNotRepresentable.at(why.to_string());
        let mut out = Vec::new();
        for group in toks.split(|t| t.is_id("and")) {
            let mut at = None;
            for (i, t) in group.iter().enumerate() {
                if matches!(t, Tok::P('=' | '!' | '<' | '>')) {
                    at = Some(i);
                    break;
                }
            }
            let Some(i) = at else {
                return Err(not_representable(
                    "a condition that is not a comparison with a literal",
                ));
            };
            let Some(path) = dotted(&group[..i]) else {
                return Err(not_representable("a comparison of something but a path"));
            };
            let mut j = i;
            let first = &group[j];
            j += 1;
            let op = match (first, group.get(j)) {
                (Tok::P('!'), Some(Tok::P('='))) => {
                    j += 1;
                    FilterOp::Ne
                }
                (Tok::P('<'), Some(Tok::P('='))) => {
                    j += 1;
                    FilterOp::Le
                }
                (Tok::P('>'), Some(Tok::P('='))) => {
                    j += 1;
                    FilterOp::Ge
                }
                (Tok::P('='), _) => FilterOp::Eq,
                (Tok::P('<'), _) => FilterOp::Lt,
                (Tok::P('>'), _) => FilterOp::Gt,
                _ => return Err(not_representable("an unreadable comparison")),
            };
            let (op, value) = match group.get(j..) {
                Some([Tok::Str(s)]) => (op, Value::String(s.clone())),
                Some([Tok::Num(n)]) => (op, number(n)),
                Some([Tok::P('-'), Tok::Num(n)]) => (op, number(&format!("-{n}"))),
                Some([Tok::Id(w)]) if w.eq_ignore_ascii_case("true") => (op, Value::Bool(true)),
                Some([Tok::Id(w)]) if w.eq_ignore_ascii_case("false") => (op, Value::Bool(false)),
                Some([Tok::Id(w)]) if w.eq_ignore_ascii_case("null") => match op {
                    FilterOp::Eq => (FilterOp::IsNull, Value::Null),
                    FilterOp::Ne => (FilterOp::IsNotNull, Value::Null),
                    _ => return Err(not_representable("an ordering against null")),
                },
                _ => {
                    return Err(not_representable(
                        "a comparison with something but a literal",
                    ))
                }
            };
            let column = self.col_in(fam, origin, &path)?;
            out.push(Filter {
                column,
                op,
                value,
                selectivity: None,
            });
        }
        Ok(out)
    }

    /// A family on the base (`alias` is `None`) or on the target of the base's `join_many`
    /// `alias`, with the block's group-by columns and filters resolved on it.
    fn family(&self, blk: &Block<'_>, alias: Option<&str>) -> R<Family> {
        let mut fam = match alias {
            None => self.new_family(blk.base, None)?,
            Some(alias) => {
                let hop = self.hop(blk.base, alias)?;
                let Some(target) = hop.target else {
                    return Err(ReasonCode::JoinTargetUnknown
                        .at(format!("{alias} joins a table, not a source of the model")));
                };
                let root_label = self.table_of(blk.base)?;
                let fact_label = self.table_of(target)?;
                if root_label == fact_label {
                    return Err(ReasonCode::LabelCollision.at(format!(
                        "{} and {} read the same table",
                        self.src(blk.base).name,
                        self.src(target).name
                    )));
                }
                // the joined facts find their base row only when the base side is a key
                let base_cols: BTreeSet<String> =
                    hop.pairs.iter().map(|(b, _)| b.to_lowercase()).collect();
                let key = self.key_of(blk.base);
                let key_set: BTreeSet<String> = key.iter().map(|c| c.to_lowercase()).collect();
                if key_set.is_empty() || key_set != base_cols {
                    return Err(ReasonCode::ReverseKeyUnknown.at(format!(
                        "the join columns of {alias} are not a declared key of {}",
                        self.src(blk.base).name
                    )));
                }
                let step = JoinStep {
                    from: fact_label.clone(),
                    alias: format!("(back to {})", self.src(blk.base).name),
                    to: root_label.clone(),
                    cardinality: "many_to_one",
                    on: hop
                        .pairs
                        .iter()
                        .map(|(b, f)| StepColumns {
                            from_column: f.clone(),
                            to_column: b.clone(),
                        })
                        .collect(),
                    fan_out: false,
                    evidence: "base_key_declared",
                };
                let via = Via {
                    base: blk.base,
                    root_label,
                    root_on: hop
                        .pairs
                        .iter()
                        .map(|(b, f)| (f.clone(), b.clone()))
                        .collect(),
                    root_key: key,
                    step,
                };
                self.new_family(target, Some(via))?
            }
        };
        // filters of the fact's own source
        let own_filters = self.src(fam.fact).filters.clone();
        for text in &own_filters {
            let toks = lex(text).map_err(|()| unreadable("a source filter"))?;
            let mut fs = self.filters_of(&mut fam, Origin::Fact, &toks)?;
            fam.filters.append(&mut fs);
        }
        // the base's filters and the output's, on the base
        let origin = if fam.via.is_some() {
            Origin::Base
        } else {
            Origin::Fact
        };
        if fam.via.is_some() {
            let base_filters = self.src(blk.base).filters.clone();
            for text in &base_filters {
                let toks = lex(text).map_err(|()| unreadable("a source filter"))?;
                let mut fs = self.filters_of(&mut fam, origin, &toks)?;
                fam.filters.append(&mut fs);
            }
        }
        for f in blk.filters {
            let Some(parts) = dotted(&lex(&f.column).map_err(|()| unreadable("a filter path"))?)
            else {
                return Err(unreadable("a filter column that is not a path"));
            };
            let column = self.col_in(&mut fam, origin, &parts)?;
            fam.filters.push(Filter {
                column,
                ..f.clone()
            });
        }
        for parts in &blk.group {
            let col = self.col_in(&mut fam, origin, parts)?;
            if !fam.group_by.contains(&col) {
                fam.group_by.push(col);
            }
        }
        Ok(fam)
    }
}

fn number(text: &str) -> Value {
    if let Ok(i) = text.parse::<i64>() {
        return Value::from(i);
    }
    text.parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn definition(fact: &str, root: &Option<Via>, hops: &[Hop], labels: &[String]) -> String {
    let mut text = fact.to_string();
    let mut prev = fact.to_string();
    let mut idx = 0;
    if let Some(v) = root {
        let on: Vec<String> = v
            .root_on
            .iter()
            .map(|(f, b)| format!("{fact}.{f} = {}.{b}", v.root_label))
            .collect();
        text.push_str(&format!(
            " LEFT JOIN {} ON {}",
            v.root_label,
            on.join(" AND ")
        ));
        prev = v.root_label.clone();
        idx = 1;
    }
    for h in hops {
        let label = &labels[idx];
        idx += 1;
        let on: Vec<String> = h
            .pairs
            .iter()
            .map(|(f, t)| format!("{prev}.{f} = {label}.{t}"))
            .collect();
        text.push_str(&format!(" LEFT JOIN {label} ON {}", on.join(" AND ")));
        prev = label.clone();
    }
    text
}

// ================================================================================ translation

/// One planned measure, before it is joined into the report.
struct Compiled {
    additivity: Additivity,
    formula: String,
    components: Vec<(Option<String>, String)>,
    numerator: Vec<String>,
    denominator: Vec<String>,
    facts: Vec<String>,
}

fn render(node: &Node, names: &[String], out: &mut String) {
    match node {
        Node::Atom(i) => out.push_str(&names[*i]),
        Node::Num(n) => out.push_str(n),
        Node::Neg(n) => {
            out.push('-');
            render(n, names, out);
        }
        Node::Bin(op, a, b) => {
            out.push('(');
            render(a, names, out);
            out.push_str(&format!(" {op} "));
            render(b, names, out);
            out.push(')');
        }
        Node::Pick { arms, other } => {
            out.push_str("CASE");
            for (v, cond) in arms {
                out.push_str(" WHEN ");
                for t in cond {
                    match t {
                        Tok::Id(w) => out.push_str(&format!("{w} ")),
                        Tok::Num(_) | Tok::Str(_) => out.push_str("? "),
                        Tok::P(c) => out.push_str(&format!("{c} ")),
                    }
                }
                out.push_str("THEN ");
                render(v, names, out);
            }
            if let Some(o) = other {
                out.push_str(" ELSE ");
                render(o, names, out);
            }
            out.push_str(" END");
        }
    }
}

fn collect_roles(node: &Node, role: &str, out: &mut Vec<(usize, String)>) {
    match node {
        Node::Atom(i) => out.push((*i, role.to_string())),
        Node::Num(_) => {}
        Node::Neg(n) => collect_roles(n, role, out),
        Node::Bin('/', a, b) if role == "part" => {
            collect_roles(a, "numerator", out);
            collect_roles(b, "denominator", out);
        }
        Node::Bin(_, a, b) => {
            collect_roles(a, role, out);
            collect_roles(b, role, out);
        }
        Node::Pick { arms, other } => {
            for (n, _) in arms {
                collect_roles(n, role, out);
            }
            if let Some(n) = other {
                collect_roles(n, role, out);
            }
        }
    }
}

impl Engine<'_> {
    /// Parse `text` as a measure of `base` and add its aggregates to `fams`.
    fn compile(
        &self,
        blk: &Block<'_>,
        grain: &[String],
        fams: &mut BTreeMap<Option<String>, Family>,
        name: &str,
        text: &str,
    ) -> R<Compiled> {
        let mut parser = Parser {
            eng: self,
            toks: Vec::new(),
            pos: 0,
            atoms: Vec::new(),
            stack: Vec::new(),
        };
        let node = parser.text(text, blk.base, &None, 0)?;
        let atoms = parser.atoms;
        // `pick` conditions must read the grain only
        check_picks(&node, grain)?;
        let mut order = Vec::new();
        atoms_of(&node, &mut order);
        let mut roles = Vec::new();
        collect_roles(&node, "part", &mut roles);
        if roles.is_empty() {
            return Err(ReasonCode::UnsupportedExpression.at("the expression has no aggregate"));
        }
        let single = matches!(node, Node::Atom(_));
        let mut names = vec![String::new(); atoms.len()];
        let mut counters: BTreeMap<String, usize> = BTreeMap::new();
        let mut totals: BTreeMap<String, usize> = BTreeMap::new();
        for (_, r) in &roles {
            *totals.entry(r.clone()).or_default() += 1;
        }
        let mut components = Vec::new();
        let (mut numerator, mut denominator) = (Vec::new(), Vec::new());
        let mut facts: Vec<String> = Vec::new();
        for (i, role) in &roles {
            let atom = &atoms[*i];
            let want = if single {
                name.to_string()
            } else {
                let n = counters.entry(role.clone()).or_default();
                *n += 1;
                if totals[role] == 1 {
                    format!("{name}__{role}")
                } else {
                    format!("{name}__{role}_{n}")
                }
            };
            let key = atom.route.clone();
            if !fams.contains_key(&key) {
                fams.insert(key.clone(), self.family(blk, atom.route.as_deref())?);
            }
            let fam = fams.get_mut(&key).expect("inserted");
            let column = atom
                .column
                .as_ref()
                .map(|c| format!("{}.{c}", fam.fact_label));
            let filters = if atom.filter.is_empty() {
                Vec::new()
            } else {
                self.filters_of(fam, Origin::Fact, &atom.filter)?
            };
            let sig = format!("{:?}|{:?}|{:?}", atom.agg, column, filters);
            let cube_name = match fam.atoms.iter().find(|(s, _)| *s == sig) {
                Some((_, n)) => n.clone(),
                None => {
                    let mut n = want.clone();
                    let mut k = 1;
                    while fam.measures.iter().any(|m| m.name == n) {
                        k += 1;
                        n = format!("{want}_{k}");
                    }
                    fam.measures.push(Measure {
                        name: n.clone(),
                        agg: atom.agg,
                        column: column.clone(),
                        filters,
                    });
                    fam.atoms.push((sig, n.clone()));
                    n
                }
            };
            if !facts.contains(&fam.fact_label) {
                facts.push(fam.fact_label.clone());
            }
            names[*i] = cube_name.clone();
            match role.as_str() {
                "numerator" => numerator.push(cube_name.clone()),
                "denominator" => denominator.push(cube_name.clone()),
                _ => {}
            }
            components.push((key, cube_name));
        }
        let mut formula = String::new();
        render(&node, &names, &mut formula);
        if let Node::Bin(_, a, b) = &node {
            if is_ratio(&node) {
                formula = format!("{} / {}", unparen(a, &names), unparen(b, &names));
            }
        }
        Ok(Compiled {
            additivity: additivity(&node, &atoms),
            formula,
            components,
            numerator: if is_ratio(&node) {
                numerator
            } else {
                Vec::new()
            },
            denominator: if is_ratio(&node) {
                denominator
            } else {
                Vec::new()
            },
            facts,
        })
    }
}

fn unparen(node: &Node, names: &[String]) -> String {
    let mut s = String::new();
    render(node, names, &mut s);
    s
}

fn check_picks(node: &Node, grain: &[String]) -> R<()> {
    match node {
        Node::Atom(_) | Node::Num(_) => Ok(()),
        Node::Neg(n) => check_picks(n, grain),
        Node::Bin(_, a, b) => {
            check_picks(a, grain)?;
            check_picks(b, grain)
        }
        Node::Pick { arms, other } => {
            for (value, cond) in arms {
                check_picks(value, grain)?;
                check_condition(cond, grain)?;
            }
            if let Some(o) = other {
                check_picks(o, grain)?;
            }
            Ok(())
        }
    }
}

/// Every name of a `pick` condition must be a group-by path of the output.
fn check_condition(cond: &[Tok], grain: &[String]) -> R<()> {
    let mut i = 0;
    while i < cond.len() {
        if let Tok::Id(first) = &cond[i] {
            let keyword = ["and", "or", "not", "null", "true", "false", "is"]
                .iter()
                .any(|k| first.eq_ignore_ascii_case(k));
            let mut parts = vec![first.clone()];
            let mut j = i + 1;
            while j + 1 < cond.len() && cond[j] == Tok::P('.') {
                if let Tok::Id(n) = &cond[j + 1] {
                    parts.push(n.clone());
                    j += 2;
                } else {
                    break;
                }
            }
            if cond.get(j) == Some(&Tok::P('(')) {
                return Err(ReasonCode::PickConditionNotOnGrain
                    .at("a pick condition calls a function".to_string()));
            }
            if !keyword {
                let path = parts.join(".").to_lowercase();
                if !grain.contains(&path) {
                    return Err(ReasonCode::PickConditionNotOnGrain.at(format!(
                        "{} is not a group-by path of the output",
                        parts.join(".")
                    )));
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// The measure's name and expression.
fn measure_text(m: &SpecMeasure) -> Result<(String, String), Reason> {
    match m {
        SpecMeasure::Defined(d) => Ok((d.name.clone(), d.expression.clone())),
        SpecMeasure::Name(s) => {
            let toks = lex(s).map_err(|()| unreadable("a measure name"))?;
            match dotted(&toks) {
                Some(parts) => Ok((parts.last().expect("a part").clone(), s.clone())),
                None => Err(unreadable(
                    "a measure given by name must be a name or join.name; define an expression with a name",
                )),
            }
        }
    }
}

struct Accumulator {
    outputs: Vec<CubeSpec>,
    tables: Vec<TableDecl>,
    measures: Vec<MeasureCoverage>,
    join_plans: Vec<JoinPlan>,
    merges: Vec<MergePlan>,
}

/// One family (or a plain output) of the spec, planned.
struct BlockResult {
    cubes: Vec<(String, String)>,
}

impl Engine<'_> {
    #[allow(clippy::too_many_arguments)]
    fn block(
        &self,
        acc: &mut Accumulator,
        output: &str,
        family: Option<&str>,
        cube_id: &str,
        source: &str,
        group_by: &[String],
        filters: &[Filter],
        measures: &[SpecMeasure],
        taken: &mut BTreeSet<String>,
    ) -> BlockResult {
        let fail_all = |acc: &mut Accumulator, reason: Reason, grain: Vec<String>| {
            for m in measures {
                let name = measure_text(m)
                    .map(|(n, _)| n)
                    .unwrap_or_else(|_| "(unreadable)".to_string());
                acc.measures.push(MeasureCoverage {
                    output: output.to_string(),
                    family: family.map(str::to_string),
                    name,
                    covered: false,
                    reason: Some(reason.clone()),
                    base_fact: Vec::new(),
                    grain: grain.clone(),
                    additivity: None,
                    formula: None,
                    components: Vec::new(),
                    numerator: Vec::new(),
                    denominator: Vec::new(),
                });
            }
        };
        let base = match self.find_source(source) {
            Ok(b) => b,
            Err(r) => {
                fail_all(acc, r, Vec::new());
                return BlockResult { cubes: Vec::new() };
            }
        };
        let mut group = Vec::new();
        for (i, p) in group_by.iter().enumerate() {
            match lex(p).ok().and_then(|t| dotted(&t)) {
                Some(parts) => group.push(parts),
                None => {
                    let r = unreadable(&format!("group_by[{i}] is not a path"));
                    fail_all(acc, r, Vec::new());
                    return BlockResult { cubes: Vec::new() };
                }
            }
        }
        let grain_paths: Vec<String> = group.iter().map(|p| p.join(".").to_lowercase()).collect();
        let blk = Block {
            base,
            group,
            filters,
        };
        let mut fams: BTreeMap<Option<String>, Family> = BTreeMap::new();
        let base_family = match self.family(&blk, None) {
            Ok(f) => f,
            Err(r) => {
                let detail = Reason {
                    code: r.code,
                    detail: r.detail,
                };
                fail_all(acc, detail, Vec::new());
                return BlockResult { cubes: Vec::new() };
            }
        };
        let grain = base_family.group_by.clone();
        fams.insert(None, base_family);
        for m in measures {
            let (name, text) = match measure_text(m) {
                Ok(x) => x,
                Err(r) => {
                    acc.measures
                        .push(uncovered(output, family, "(unreadable)", r, grain.clone()));
                    continue;
                }
            };
            if !taken.insert(name.clone()) {
                acc.measures.push(uncovered(
                    output,
                    family,
                    &name,
                    ReasonCode::DuplicateMeasureName
                        .at(format!("{name} is already a measure of the output")),
                    grain.clone(),
                ));
                continue;
            }
            let mut scratch = fams.clone();
            match self.compile(&blk, &grain_paths, &mut scratch, &name, &text) {
                Ok(c) => {
                    fams = scratch;
                    let id_of = |key: &Option<String>| match key {
                        None => cube_id.to_string(),
                        Some(a) => format!("{cube_id}.{a}"),
                    };
                    let components = c
                        .components
                        .iter()
                        .map(|(key, n)| {
                            let fam = &fams[key];
                            let measure = fam.measures.iter().find(|m| m.name == *n).expect("kept");
                            Component {
                                name: n.clone(),
                                cube: id_of(key),
                                agg: measure.agg,
                                column: measure.column.clone(),
                            }
                        })
                        .collect();
                    acc.measures.push(MeasureCoverage {
                        output: output.to_string(),
                        family: family.map(str::to_string),
                        name,
                        covered: true,
                        reason: None,
                        base_fact: c.facts,
                        grain: grain.clone(),
                        additivity: Some(c.additivity),
                        formula: Some(c.formula),
                        components,
                        numerator: c.numerator,
                        denominator: c.denominator,
                    });
                }
                Err(r) => {
                    acc.measures
                        .push(uncovered(output, family, &name, r, grain.clone()));
                }
            }
        }
        // a spine (or any base whose own rows define the groups): the base is planned too
        let has_via = fams.keys().any(Option::is_some);
        if has_via {
            let base = fams.get_mut(&None).expect("base family");
            if base.measures.is_empty() {
                base.measures.push(Measure {
                    name: "row_count".to_string(),
                    agg: Agg::Count,
                    column: None,
                    filters: Vec::new(),
                });
            }
        }
        let mut cubes = Vec::new();
        for (key, fam) in &fams {
            if fam.measures.is_empty() {
                continue;
            }
            let id = match key {
                None => cube_id.to_string(),
                Some(a) => format!("{cube_id}.{a}"),
            };
            cubes.push((
                key.clone().unwrap_or_else(|| "base".to_string()),
                id.clone(),
            ));
            acc.join_plans.push(JoinPlan {
                cube: id.clone(),
                fact: fam.fact_label.clone(),
                joins: fam
                    .dims
                    .iter()
                    .map(|d| DimPlan {
                        dim: d.label.clone(),
                        path: d.path.clone(),
                        key: d.key.clone(),
                        steps: d.steps.clone(),
                        definition: d.definition.clone(),
                    })
                    .collect(),
            });
            acc.outputs.push(CubeSpec {
                id,
                table: None,
                fact: fam.fact_label.clone(),
                joins: fam
                    .dims
                    .iter()
                    .map(|d| JoinSpec {
                        dim: d.label.clone(),
                        on: d
                            .on
                            .iter()
                            .map(|(f, t)| JoinKey {
                                fact: f.clone(),
                                dim: t.clone(),
                            })
                            .collect(),
                        kind: JoinKind::Left,
                        every_row_matches: false,
                    })
                    .collect(),
                group_by: fam.group_by.clone(),
                filters: fam.filters.clone(),
                measures: fam.measures.clone(),
                rows: None,
                columns: std::collections::BTreeMap::new(),
            });
            acc.tables.extend(fam.tables.iter().cloned());
        }
        if cubes.len() > 1 {
            acc.merges.push(MergePlan {
                output: output.to_string(),
                kind: "left_from_base",
                keys: grain.clone(),
                cubes: cubes
                    .iter()
                    .map(|(n, c)| MergeCube {
                        name: n.clone(),
                        cube: c.clone(),
                    })
                    .collect(),
                note: "the base source's groups are the rows; each joined family is left-joined on the keys, NULL where it has no row",
            });
        }
        BlockResult { cubes }
    }
}

fn uncovered(
    output: &str,
    family: Option<&str>,
    name: &str,
    reason: Reason,
    grain: Vec<String>,
) -> MeasureCoverage {
    MeasureCoverage {
        output: output.to_string(),
        family: family.map(str::to_string),
        name: name.to_string(),
        covered: false,
        reason: Some(reason),
        base_fact: Vec::new(),
        grain,
        additivity: None,
        formula: None,
        components: Vec::new(),
        numerator: Vec::new(),
        denominator: Vec::new(),
    }
}

/// Translate the outputs of `spec` over the sources of `model`.
///
/// A source, join or measure that cannot be planned never fails the call: its measures are
/// reported uncovered with a typed reason. An error is a spec the planner cannot even read.
pub fn translate_output_spec(
    model: &MalloyModel,
    spec: &OutputSpec,
) -> Result<Translation, SemanticError> {
    validate_spec(spec)?;
    let eng = Engine {
        model,
        tables: &spec.tables,
    };
    let mut acc = Accumulator {
        outputs: Vec::new(),
        tables: Vec::new(),
        measures: Vec::new(),
        join_plans: Vec::new(),
        merges: Vec::new(),
    };
    for o in &spec.outputs {
        if o.families.is_empty() {
            let mut taken = BTreeSet::new();
            eng.block(
                &mut acc,
                &o.id,
                None,
                &o.id,
                o.source.as_deref().unwrap_or(""),
                &o.group_by,
                &o.filters,
                &o.measures,
                &mut taken,
            );
            continue;
        }
        let kind = o.merge.expect("validated");
        let first_len = o.families[0].group_by.len();
        let aligned = o.families.iter().all(|f| f.group_by.len() == first_len)
            && (kind == MergeKind::Stack || o.keys.len() == first_len);
        if !aligned {
            for fam in &o.families {
                for m in &fam.measures {
                    let name = measure_text(m)
                        .map(|(n, _)| n)
                        .unwrap_or_else(|_| "(unreadable)".to_string());
                    acc.measures.push(uncovered(
                        &o.id,
                        Some(&fam.name),
                        &name,
                        ReasonCode::MergeKeysMismatch
                            .at("every family needs as many group_by paths as the output has keys"),
                        Vec::new(),
                    ));
                }
            }
            continue;
        }
        let mut taken = BTreeSet::new();
        let mut members = Vec::new();
        for fam in &o.families {
            let cube_id = format!("{}.{}", o.id, fam.name);
            let mut fresh = BTreeSet::new();
            let result = eng.block(
                &mut acc,
                &o.id,
                Some(&fam.name),
                &cube_id,
                &fam.source,
                &fam.group_by,
                &fam.filters,
                &fam.measures,
                if kind == MergeKind::Stack {
                    &mut fresh
                } else {
                    &mut taken
                },
            );
            for (name, cube) in result.cubes {
                members.push(MergeCube {
                    name: if name == "base" {
                        fam.name.clone()
                    } else {
                        format!("{}.{name}", fam.name)
                    },
                    cube,
                });
            }
        }
        if !members.is_empty() {
            acc.merges.push(MergePlan {
                output: o.id.clone(),
                kind: match kind {
                    MergeKind::FullOuter => "full_outer",
                    MergeKind::Stack => "stack",
                },
                keys: if kind == MergeKind::FullOuter {
                    o.keys.clone()
                } else {
                    Vec::new()
                },
                cubes: members,
                note: match kind {
                    MergeKind::FullOuter => {
                        "one row per key of any family, the families' measures side by side, NULL where a family has no row; each family has one row per key, so no row repeats"
                    }
                    MergeKind::Stack => {
                        "the families' rows one after the other with a column naming the family; the group-by columns align by position"
                    }
                },
            });
        }
    }
    let total = acc.measures.len();
    let covered = acc.measures.iter().filter(|m| m.covered).count();
    let share = if total == 0 {
        1.0
    } else {
        ((covered as f64 / total as f64) * 10_000.0).round() / 10_000.0
    };
    let mut tables: Vec<TableDecl> = Vec::new();
    for t in acc.tables {
        if !tables.iter().any(|x| x.name == t.name) {
            tables.push(t);
        }
    }
    Ok(Translation {
        outputs: acc.outputs,
        tables,
        report: SemanticReport {
            spec: OUTPUT_SPEC.to_string(),
            measures_total: total,
            measures_covered: covered,
            share_covered: share,
            measures: acc.measures,
            join_plans: acc.join_plans,
            merges: acc.merges,
        },
    })
}
