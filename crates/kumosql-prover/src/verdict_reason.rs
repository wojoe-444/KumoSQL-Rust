//! Typed reasons for every verdict that is not a positive answer.
//!
//! A pair that stays [`Unknown`](crate::EquivalenceStatus::Unknown) carries a [`VerdictReason`]
//! next to the free-text `reason` it has always had:
//!
//! * a [`UnknownReasonCode`] from a closed, documented list, so tooling can group and count
//!   unknowns without reading prose;
//! * a [`ReasonLocation`]: where the prover stopped (the model, CTE or operator path) and the
//!   SQL fragment of each side, with every literal replaced by `?` and long text cut short, so
//!   a report never carries the values of a query;
//! * a [`Resolution`]: the smallest input that would settle the pair: a declaration to add, a
//!   schema column, a compiled graph, a limit to raise, or the named rule family that the
//!   prover does not have yet.
//!
//! The reason is derived once, where a result leaves the public entry points, from the signals
//! the prover already records (its flags, the conditions it found, the diagnostics and the
//! reason text), and, for a pair blocked by a missing algebraic rule, from a structural
//! comparison of the two queries ([`blocked_shape`]). A reason is never evidence: it explains an
//! unknown, it does not turn one into a proof. Nothing here reads data, opens a file or
//! contacts a service.
//!
//! ```
//! use kumosql_prover::{prove_equivalent, ProveOptions, UnknownReasonCode};
//!
//! let result = prove_equivalent(
//!     "SELECT k, c FROM (SELECT k, COUNT(*) AS c FROM t GROUP BY k) WHERE k > 1",
//!     "SELECT k, COUNT(*) AS c FROM t WHERE k > 1 GROUP BY k",
//!     &ProveOptions::default(),
//! );
//! if let Some(reason) = &result.unknown_reason {
//!     assert_eq!(reason.code, UnknownReasonCode::MissingRule);
//!     assert!(!reason.location.scope.is_empty());
//! }
//! ```

use std::collections::BTreeSet;

use kumosql_sql::ast::*;
use serde::{Deserialize, Serialize};

use crate::smt::Condition;

/// Why a pair is not proven or refuted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReasonCode {
    /// The queries differ in a way the prover has no algebraic rule for. The
    /// [`Resolution::rule_family`] names the family (`unclassified` when nothing matches).
    MissingRule,
    /// A masked SQLX template (`${...}`) can expand to any SQL: the pair needs the compiled
    /// graph, not the template.
    MaskedTemplate,
    /// A declared table, column or type the proof needs is not in the supplied schema.
    MissingSchema,
    /// The pair would be equivalent under facts that nothing declares (a unique key, a NOT NULL
    /// column, a foreign key): a declaration resolves it.
    MissingDeclaration,
    /// A value or row selection can differ between two runs (random or clock values, `LIMIT`
    /// without a total order, tie-dependent windows).
    Nondeterministic,
    /// A construct the prover does not model, or one that its backend cannot encode.
    UnsupportedSyntax,
    /// The SQL does not parse (as GoogleSQL, or as the extended syntax when that was asked).
    ParseError,
    /// The compared units have a different shape (statement count, written object, a config
    /// block) that is outside what a query proof compares.
    StatementMismatch,
    /// The proof attempt ran past its time limit.
    Timeout,
    /// An input or intermediate form exceeded a size limit.
    SizeLimit,
    /// A bounded search (rows, trials, depth) used up its budget without a verdict.
    Budget,
    /// The question as posed cannot be answered (for example an exact sequence comparison
    /// without an `ORDER BY`).
    InvalidRequest,
    /// An optional external backend (Z3, SQLSolver) was asked for and is not available.
    BackendUnavailable,
}

impl UnknownReasonCode {
    /// Every code, in documentation order.
    pub const ALL: [UnknownReasonCode; 13] = [
        UnknownReasonCode::MissingRule,
        UnknownReasonCode::MaskedTemplate,
        UnknownReasonCode::MissingSchema,
        UnknownReasonCode::MissingDeclaration,
        UnknownReasonCode::Nondeterministic,
        UnknownReasonCode::UnsupportedSyntax,
        UnknownReasonCode::ParseError,
        UnknownReasonCode::StatementMismatch,
        UnknownReasonCode::Timeout,
        UnknownReasonCode::SizeLimit,
        UnknownReasonCode::Budget,
        UnknownReasonCode::InvalidRequest,
        UnknownReasonCode::BackendUnavailable,
    ];

    /// The snake_case spelling used in JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            UnknownReasonCode::MissingRule => "missing_rule",
            UnknownReasonCode::MaskedTemplate => "masked_template",
            UnknownReasonCode::MissingSchema => "missing_schema",
            UnknownReasonCode::MissingDeclaration => "missing_declaration",
            UnknownReasonCode::Nondeterministic => "nondeterministic",
            UnknownReasonCode::UnsupportedSyntax => "unsupported_syntax",
            UnknownReasonCode::ParseError => "parse_error",
            UnknownReasonCode::StatementMismatch => "statement_mismatch",
            UnknownReasonCode::Timeout => "timeout",
            UnknownReasonCode::SizeLimit => "size_limit",
            UnknownReasonCode::Budget => "budget",
            UnknownReasonCode::InvalidRequest => "invalid_request",
            UnknownReasonCode::BackendUnavailable => "backend_unavailable",
        }
    }
}

/// What kind of input would resolve an unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionKind {
    /// Declare a fact (a unique key, NOT NULL, a foreign key, a column type).
    Declaration,
    /// Add a column or table to the supplied schema.
    SchemaColumn,
    /// Supply a compiled graph (compiled SQLX) instead of the template.
    CompiledGraph,
    /// A prover rule that does not exist yet (see [`Resolution::rule_family`]).
    ProverRule,
    /// Raise a limit (time, search size).
    RaiseLimit,
    /// Change the compared input: fix its syntax, remove a construct, add an `ORDER BY`.
    ReviseInput,
}

/// Where the prover stopped. Literals are redacted; fragments are cut to a short length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasonLocation {
    /// A path through the compared unit, for example `query`, `CTE `daily` > WHERE`,
    /// `statement 2: output column 3`. Never empty.
    pub scope: String,
    /// The SQL fragment on the left side at that place (literals shown as `?`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_fragment: Option<String>,
    /// The SQL fragment on the right side at that place (literals shown as `?`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_fragment: Option<String>,
}

/// The smallest input that would settle the pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub kind: ResolutionKind,
    /// What to supply, in words. Never empty.
    pub detail: String,
    /// For [`ResolutionKind::ProverRule`]: the family of algebraic rule the prover lacks (for
    /// example `filter on a grouping key above an aggregate`), or `unclassified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_family: Option<String>,
}

/// A typed explanation of a result that is not a proof or a refutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictReason {
    pub code: UnknownReasonCode,
    pub location: ReasonLocation,
    pub resolution: Resolution,
}

/// The family of a filter that sits above an aggregate on one side only.
const FILTER_ABOVE_AGGREGATE: &str = "filter on a grouping key above an aggregate";

/// The rule family of a pair that no classifier matched.
pub const UNCLASSIFIED_FAMILY: &str = "unclassified";

const FRAGMENT_LIMIT: usize = 120;

impl VerdictReason {
    /// A reason with a scope only (no fragments).
    pub fn new(code: UnknownReasonCode, scope: impl Into<String>, resolution: Resolution) -> Self {
        VerdictReason {
            code,
            location: ReasonLocation {
                scope: scope.into(),
                left_fragment: None,
                right_fragment: None,
            },
            resolution,
        }
    }

    /// A construct the comparison cannot model. `detail` says what to change in the input;
    /// it names columns or tables at most, never SQL text.
    pub fn unsupported_syntax(scope: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::revise_input(UnknownReasonCode::UnsupportedSyntax, scope, detail)
    }

    /// An input that cannot be compared as given (an empty query, a selection that selects
    /// nothing, a name that matches nothing).
    pub fn invalid_request(scope: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::revise_input(UnknownReasonCode::InvalidRequest, scope, detail)
    }

    /// Two units whose statement kind or shape differs, or a unit that is not a single query.
    pub fn statement_mismatch(scope: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::revise_input(UnknownReasonCode::StatementMismatch, scope, detail)
    }

    /// A table or column the comparison needs is absent from the supplied schema.
    pub fn missing_schema(scope: impl Into<String>, detail: impl Into<String>) -> Self {
        VerdictReason::new(
            UnknownReasonCode::MissingSchema,
            scope,
            Resolution {
                kind: ResolutionKind::SchemaColumn,
                detail: detail.into(),
                rule_family: None,
            },
        )
    }

    fn revise_input(
        code: UnknownReasonCode,
        scope: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        VerdictReason::new(
            code,
            scope,
            Resolution {
                kind: ResolutionKind::ReviseInput,
                detail: detail.into(),
                rule_family: None,
            },
        )
    }

    /// Put `prefix` (for example `statement 2`) in front of the location's scope.
    pub fn within(mut self, prefix: &str) -> Self {
        self.location.scope = format!("{prefix}: {}", self.location.scope);
        self
    }

    /// The reason for a pair that was not shown equal but whose cause is only known as text
    /// (a rewrite's problem line, a script diagnostic). Classified by the same patterns as a
    /// prover result.
    pub fn from_text(reason: &str, scope: &str) -> Self {
        derive(&Signals::text(reason), None, scope)
    }
}

/// The signals a result records, from which the reason is derived.
#[derive(Debug, Clone, Copy)]
pub struct Signals<'a> {
    pub reason: &'a str,
    pub diagnostics: &'a [String],
    pub conditions: &'a [Condition],
    pub timed_out: bool,
    pub unsupported: bool,
}

impl<'a> Signals<'a> {
    pub fn text(reason: &'a str) -> Self {
        Signals {
            reason,
            diagnostics: &[],
            conditions: &[],
            timed_out: false,
            unsupported: false,
        }
    }
}

/// Derive the typed reason of an unresolved pair. `pair` holds the parsed queries when both
/// sides are single queries; `scope` names the compared unit (`query`, `statement 2`).
pub fn derive(signals: &Signals<'_>, pair: Option<(&Query, &Query)>, scope: &str) -> VerdictReason {
    let reason = signals.reason;
    let side = side_of(reason);
    let unit = |what: &str| format!("{scope}: {what}");
    let revise = |detail: &str| Resolution {
        kind: ResolutionKind::ReviseInput,
        detail: detail.into(),
        rule_family: None,
    };

    if signals.timed_out {
        return VerdictReason::new(
            UnknownReasonCode::Timeout,
            unit("whole proof attempt"),
            Resolution {
                kind: ResolutionKind::RaiseLimit,
                detail: "raise the time limit (ProveOptions::timeout), or compare smaller queries"
                    .into(),
                rule_family: None,
            },
        );
    }
    if let Some(found) = declaration(signals.conditions, scope) {
        return found;
    }
    let lower = reason.to_ascii_lowercase();
    if lower.contains("does not parse")
        || lower.contains("parse error")
        || lower.contains("strict parse failed")
    {
        return VerdictReason::new(
            UnknownReasonCode::ParseError,
            unit(side.unwrap_or("query")),
            revise(
                "fix the SQL so it parses as GoogleSQL (set extended_syntax for Spark or Calcite constructs)",
            ),
        );
    }
    if lower.contains("dynamic sqlx")
        || lower.contains("dynamic dataform")
        || lower.contains("could not be masked")
        || lower.starts_with("sqlx")
        || lower.contains("masked")
        || lower.contains("interpolation")
        || lower.contains("sqlx references differ")
    {
        return VerdictReason::new(
            UnknownReasonCode::MaskedTemplate,
            unit("SQLX template"),
            Resolution {
                kind: ResolutionKind::CompiledGraph,
                detail:
                    "compile the SQLX project and compare the compiled SQL (a compiled graph), or make the two files identical"
                        .into(),
                rule_family: None,
            },
        );
    }
    if lower.contains("differ outside their sql")
        || lower.contains("section layout changed")
        || lower.contains("block changed")
        || lower.contains("statement count changed")
        || lower.contains("script structure changed")
        || lower.contains("outside the query changed")
        || lower.contains("final order by changed")
    {
        return VerdictReason::new(
            UnknownReasonCode::StatementMismatch,
            unit("outside the compared query"),
            revise("only the query is compared: keep the statements, blocks and final ORDER BY around it identical"),
        );
    }
    if lower.contains("nondeterministic") || lower.contains("not shown to be deterministic") {
        return nondeterministic(signals, pair, scope);
    }
    if lower.contains("floating-point") {
        return VerdictReason::new(
            UnknownReasonCode::MissingSchema,
            unit("aggregate over a FLOAT64 or untyped column"),
            Resolution {
                // the fix is a column type in the schema, so the unlocker is `schema`, not `facts`
                kind: ResolutionKind::SchemaColumn,
                detail:
                    "declare the aggregated columns with an exact type (INT64, NUMERIC) in the schema"
                        .into(),
                rule_family: None,
            },
        );
    }
    if lower.contains("references a column absent")
        || lower.contains("without declared columns")
        || lower.contains("needs a schema")
        || lower.contains("columns are not shown to agree")
    {
        return VerdictReason::new(
            UnknownReasonCode::MissingSchema,
            unit(side.unwrap_or("query")),
            Resolution {
                kind: ResolutionKind::SchemaColumn,
                detail:
                    "add the table's columns (with types) to the supplied schema, or correct the column name"
                        .into(),
                rule_family: None,
            },
        );
    }
    if lower.contains("automatic use does not admit") {
        return VerdictReason::new(
            UnknownReasonCode::MissingDeclaration,
            unit("premises of the proof"),
            Resolution {
                kind: ResolutionKind::Declaration,
                detail: "authorize the premises the proof relied on (declared facts, the successful-results scope), or prove the pair without them".into(),
                rule_family: None,
            },
        );
    }
    if lower.contains("requires an explicit order by") {
        return VerdictReason::new(
            UnknownReasonCode::InvalidRequest,
            unit("ORDER BY"),
            revise("add an explicit ORDER BY to both queries, or compare the results as bags"),
        );
    }
    if lower.contains("unavailable") && (lower.contains("z3") || lower.contains("sqlsolver")) {
        return VerdictReason::new(
            UnknownReasonCode::BackendUnavailable,
            unit("external backend"),
            revise("install the external solver, or run without selecting that backend"),
        );
    }
    if lower.contains("too large") || lower.contains("too many") || lower.contains("exceeds") {
        return VerdictReason::new(
            UnknownReasonCode::SizeLimit,
            unit(side.unwrap_or("query")),
            Resolution {
                kind: ResolutionKind::RaiseLimit,
                detail: "split the query, or raise the size limit".into(),
                rule_family: None,
            },
        );
    }
    if lower.contains("statements")
        && (lower.contains("hold") || lower.contains("differ") || lower.contains("write"))
        || lower.contains("no statements")
        || lower.contains("not queries the prover reads")
        || lower.contains("case-sensitive script function")
    {
        return VerdictReason::new(
            UnknownReasonCode::StatementMismatch,
            unit("statements"),
            revise(
                "compare scripts with the same statements in the same order, writing the same objects",
            ),
        );
    }
    if signals.unsupported
        || lower.contains("unknown type")
        || lower.contains("could not be normalized")
        || lower.contains("path through another range")
    {
        let mut out = VerdictReason::new(
            UnknownReasonCode::UnsupportedSyntax,
            unit(side.unwrap_or("query")),
            Resolution {
                kind: ResolutionKind::ProverRule,
                detail:
                    "rewrite the unsupported construct in supported SQL, or add prover support for it"
                        .into(),
                rule_family: Some("support for the construct".into()),
            },
        );
        if let Some((l, r)) = pair {
            if let Some(d) = locate_difference(l, r) {
                out.location = location(scope, d);
            }
        }
        return out;
    }
    if let Some((l, r)) = pair {
        if let Some((construct, side)) = crate::canonical::unexpanded_by_name(l)
            .map(|c| (c, "left"))
            .or_else(|| crate::canonical::unexpanded_by_name(r).map(|c| (c, "right")))
        {
            return by_name_reason(l, r, scope, side, &construct);
        }
    }
    missing_rule(pair, scope)
}

/// The reason of a pair with a by-name set operation that could not be made positional.
fn by_name_reason(l: &Query, r: &Query, scope: &str, side: &str, construct: &str) -> VerdictReason {
    let mut out = VerdictReason::new(
        UnknownReasonCode::UnsupportedSyntax,
        format!("{scope}: {side} query: {construct}"),
        Resolution {
            kind: ResolutionKind::ReviseInput,
            detail: format!(
                "{construct} matches columns by name and is compared only once every branch lists named columns (no star, no unnamed expression, no repeated name) that line up as its mode requires: list the columns, or write the set operation with positional columns"
            ),
            rule_family: None,
        },
    );
    if let Some(d) = locate_difference(l, r) {
        out.location = location(scope, d);
        out.location.scope = format!("{}: {construct}", out.location.scope);
    }
    out
}

/// The reason of a pair the prover has no rule for: the family and the first difference.
fn missing_rule(pair: Option<(&Query, &Query)>, scope: &str) -> VerdictReason {
    let (family, resolution_detail, mut place) = match pair {
        Some((l, r)) => {
            let (family, detail) = blocked_shape(l, r);
            let place = if family == FILTER_ABOVE_AGGREGATE {
                filter_site(l, r).or_else(|| locate_difference(l, r))
            } else {
                locate_difference(l, r)
            };
            (family, detail, place)
        }
        None => (
            UNCLASSIFIED_FAMILY.to_string(),
            "no rule of the prover relates the two units".to_string(),
            None,
        ),
    };
    let rule = Resolution {
        kind: ResolutionKind::ProverRule,
        detail: resolution_detail,
        rule_family: Some(family),
    };
    let location = match place.take() {
        Some(d) => location(scope, d),
        None => ReasonLocation {
            scope: scope.to_string(),
            left_fragment: None,
            right_fragment: None,
        },
    };
    VerdictReason {
        code: UnknownReasonCode::MissingRule,
        location,
        resolution: rule,
    }
}

fn declaration(conditions: &[Condition], scope: &str) -> Option<VerdictReason> {
    let first = conditions.first()?;
    let texts: Vec<&str> = conditions.iter().take(4).map(|c| c.text.as_str()).collect();
    let more = conditions.len().saturating_sub(texts.len());
    let mut detail = format!("declare: {}", texts.join("; "));
    if more > 0 {
        detail.push_str(&format!("; and {more} more"));
    }
    let columns = first.columns.join(", ");
    let place = if columns.is_empty() {
        first.table.clone()
    } else {
        format!("{}({columns})", first.table)
    };
    Some(VerdictReason::new(
        UnknownReasonCode::MissingDeclaration,
        format!("{scope}: table {place}"),
        Resolution {
            kind: ResolutionKind::Declaration,
            detail,
            rule_family: None,
        },
    ))
}

fn nondeterministic(
    signals: &Signals<'_>,
    pair: Option<(&Query, &Query)>,
    scope: &str,
) -> VerdictReason {
    let hinted = signals
        .diagnostics
        .iter()
        .any(|d| d.starts_with("hint: declare a unique key"));
    let (what, left, right) = match pair {
        Some((l, r)) => {
            let a = nondeterministic_site(l);
            let b = nondeterministic_site(r);
            match (&a, &b) {
                (Some((w, _)), _) | (None, Some((w, _))) => (
                    w.clone(),
                    a.as_ref().map(|s| s.1.clone()),
                    b.as_ref().map(|s| s.1.clone()),
                ),
                _ => (
                    "nondeterministic value or row selection".to_string(),
                    None,
                    None,
                ),
            }
        }
        None => (
            "nondeterministic value or row selection".to_string(),
            None,
            None,
        ),
    };
    let detail = if hinted {
        "declare a unique key that the ordering covers, or set same_tie_breaking to compare on the assumption that ties are broken the same way"
    } else {
        "remove the nondeterministic call or give the selection a total ORDER BY; identical text is always the same query"
    };
    VerdictReason {
        code: UnknownReasonCode::Nondeterministic,
        location: ReasonLocation {
            scope: format!("{scope}: {what}"),
            left_fragment: left,
            right_fragment: right,
        },
        resolution: Resolution {
            kind: if hinted {
                ResolutionKind::Declaration
            } else {
                ResolutionKind::ReviseInput
            },
            detail: detail.into(),
            rule_family: None,
        },
    }
}

fn side_of(reason: &str) -> Option<&'static str> {
    let lower = reason.to_ascii_lowercase();
    if lower.starts_with("the left ") || lower.contains("the left query") {
        Some("left query")
    } else if lower.starts_with("the right ") || lower.contains("the right query") {
        Some("right query")
    } else {
        None
    }
}

// ------------------------------------------------------------------ fragments and places

/// A literal-free, short rendering.
fn clip(text: String) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= FRAGMENT_LIMIT {
        return flat;
    }
    let cut: String = flat.chars().take(FRAGMENT_LIMIT).collect();
    format!("{cut}...")
}

fn redacted(expr: &Expr) -> Expr {
    let mut e = expr.clone();
    walk_expr_mut(&mut e, true, &mut |x| {
        if matches!(x, Expr::Literal(l) if !matches!(l, Literal::Null | Literal::Bool(_) | Literal::Interval(_)))
        {
            *x = Expr::Parameter(Parameter::Positional);
        }
    });
    e
}

fn expr_text(expr: &Expr) -> String {
    clip(kumosql_sql::printer::expr_to_sql(&redacted(expr)))
}

fn item_text(item: &SelectItem) -> String {
    match item {
        SelectItem::Expr { expr, alias } => match alias {
            Some(a) => clip(format!("{} AS {}", expr_text(expr), a.value)),
            None => expr_text(expr),
        },
        SelectItem::Wildcard(_) => "*".to_string(),
        _ => "<select item>".to_string(),
    }
}

fn factor_text(factor: &TableFactor) -> String {
    match factor {
        TableFactor::Table { name, .. } => name.dotted(),
        TableFactor::Derived { alias, .. } => match alias {
            Some(a) => format!("(subquery) AS {}", a.value),
            None => "(subquery)".to_string(),
        },
        TableFactor::Unnest { .. } => "UNNEST(...)".to_string(),
        _ => "<relation>".to_string(),
    }
}

fn group_text(group: &Option<GroupBy>) -> Option<String> {
    match group {
        None => None,
        Some(GroupBy::All) => Some("ALL".to_string()),
        Some(GroupBy::Items(items)) => Some(clip(
            items
                .iter()
                .map(|i| match i {
                    GroupByItem::Expr(e) => expr_text(e),
                    GroupByItem::Rollup(_) => "ROLLUP(...)".into(),
                    GroupByItem::Cube(_) => "CUBE(...)".into(),
                    GroupByItem::GroupingSets(_) => "GROUPING SETS(...)".into(),
                    GroupByItem::Empty => "()".into(),
                })
                .collect::<Vec<_>>()
                .join(", "),
        )),
    }
}

fn join_text(join: &Join) -> String {
    let kind = match join.kind {
        JoinKind::Inner => "INNER",
        JoinKind::Left => "LEFT",
        JoinKind::Right => "RIGHT",
        JoinKind::Full => "FULL",
        JoinKind::Cross => "CROSS",
    };
    format!("{kind} JOIN {}", factor_text(&join.relation))
}

#[derive(Debug, Clone)]
struct Difference {
    path: Vec<String>,
    left: Option<String>,
    right: Option<String>,
}

fn location(scope: &str, d: Difference) -> ReasonLocation {
    let place = d.path.join(" > ");
    ReasonLocation {
        scope: format!("{scope}: {place}"),
        left_fragment: d.left,
        right_fragment: d.right,
    }
}

fn found(path: &[String], part: &str, left: Option<String>, right: Option<String>) -> Difference {
    let mut p = path.to_vec();
    p.push(part.to_string());
    Difference {
        path: p,
        left,
        right,
    }
}

/// The first place, in evaluation order, where two queries differ.
///
/// Prefers the first structural or expression difference beyond identifier/CTE/alias case so
/// harmless case spelling differences do not mask the real algebraic blocker; falls back to an
/// exact comparison when the two queries differ only by case (e.g. BigQuery table-name case).
fn locate_difference(l: &Query, r: &Query) -> Option<Difference> {
    diff_query(l, r, &mut Vec::new(), true).or_else(|| diff_query(l, r, &mut Vec::new(), false))
}

fn lowercase_ident(id: &mut Ident) {
    id.value = id.value.to_ascii_lowercase();
}

fn lowercase_object_name(name: &mut ObjectName) {
    for p in &mut name.0 {
        lowercase_ident(p);
    }
}

fn lowercase_function_idents(f: &mut Function) {
    lowercase_object_name(&mut f.name);
    for arg in &mut f.args {
        match arg {
            FunctionArg::Expr(e) => lowercase_expr_idents(e),
            FunctionArg::Table(n) | FunctionArg::Model(n) => lowercase_object_name(n),
            FunctionArg::Wildcard => {}
        }
    }
    if let Some(WindowType::Named(id)) = &mut f.over {
        lowercase_ident(id);
    } else if let Some(WindowType::Spec(spec)) = &mut f.over {
        if let Some(base) = &mut spec.base {
            lowercase_ident(base);
        }
    }
}

fn lowercase_expr_idents(e: &mut Expr) {
    walk_expr_mut(e, true, &mut |x| match x {
        Expr::Identifier(id) => lowercase_ident(id),
        Expr::CompoundIdentifier(parts) => {
            for p in parts {
                lowercase_ident(p);
            }
        }
        Expr::FieldAccess { field, .. } => lowercase_ident(field),
        Expr::NamedArg { name, .. } => lowercase_ident(name),
        Expr::Lambda { params, .. } => {
            for p in params {
                lowercase_ident(p);
            }
        }
        Expr::ScalarWith { bindings, .. } => {
            for (id, _) in bindings {
                lowercase_ident(id);
            }
        }
        Expr::Struct { fields, .. } => {
            for f in fields {
                if let Some(a) = &mut f.alias {
                    lowercase_ident(a);
                }
            }
        }
        Expr::Function(f) => {
            lowercase_object_name(&mut f.name);
            for arg in &mut f.args {
                if let FunctionArg::Table(n) | FunctionArg::Model(n) = arg {
                    lowercase_object_name(n);
                }
            }
            if let Some(WindowType::Named(id)) = &mut f.over {
                lowercase_ident(id);
            } else if let Some(WindowType::Spec(spec)) = &mut f.over {
                if let Some(base) = &mut spec.base {
                    lowercase_ident(base);
                }
            }
        }
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => lowercase_query_idents(q),
        Expr::InSubquery { subquery, .. } => lowercase_query_idents(subquery),
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(q),
            ..
        } => lowercase_query_idents(q),
        _ => {}
    });
}

fn lowercase_table_factor_idents(f: &mut TableFactor) {
    match f {
        TableFactor::Table { name, alias, .. } => {
            lowercase_object_name(name);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        TableFactor::Derived {
            subquery, alias, ..
        } => {
            lowercase_query_idents(subquery);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        TableFactor::Unnest {
            array,
            alias,
            with_offset,
        } => {
            lowercase_expr_idents(array);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
            if let Some(Some(a)) = with_offset {
                lowercase_ident(a);
            }
        }
        TableFactor::NestedJoin { table, alias } => {
            lowercase_table_with_joins_idents(table);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        TableFactor::Pivot {
            table,
            aggregates,
            value_column,
            values,
            alias,
        } => {
            lowercase_table_factor_idents(table);
            for agg in aggregates {
                lowercase_expr_idents(&mut agg.expr);
                if let Some(id) = &mut agg.alias {
                    lowercase_ident(id);
                }
            }
            lowercase_expr_idents(value_column);
            for v in values {
                lowercase_expr_idents(&mut v.expr);
                if let Some(id) = &mut v.alias {
                    lowercase_ident(id);
                }
            }
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        TableFactor::Unpivot {
            table,
            value_columns,
            name_column,
            columns,
            alias,
            ..
        } => {
            lowercase_table_factor_idents(table);
            for c in value_columns {
                lowercase_ident(c);
            }
            lowercase_ident(name_column);
            for col in columns {
                for c in &mut col.columns {
                    lowercase_ident(c);
                }
                if let Some(a) = &mut col.alias {
                    lowercase_expr_idents(a);
                }
            }
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        TableFactor::TableFunction { function, alias } => {
            lowercase_function_idents(function);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        TableFactor::MatchRecognize { table, alias, .. }
        | TableFactor::Align { table, alias, .. } => {
            lowercase_table_factor_idents(table);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
    }
}

fn lowercase_join_idents(j: &mut Join) {
    lowercase_table_factor_idents(&mut j.relation);
    match &mut j.constraint {
        JoinConstraint::On(e) => lowercase_expr_idents(e),
        JoinConstraint::Using(cols) => {
            for c in cols {
                lowercase_ident(c);
            }
        }
        JoinConstraint::None => {}
    }
}

fn lowercase_table_with_joins_idents(t: &mut TableWithJoins) {
    lowercase_table_factor_idents(&mut t.relation);
    for j in &mut t.joins {
        lowercase_join_idents(j);
    }
}

fn lowercase_wildcard_options(opts: &mut WildcardOptions) {
    for id in &mut opts.except {
        lowercase_ident(id);
    }
    for r in &mut opts.replace {
        lowercase_expr_idents(&mut r.expr);
        if let Some(id) = &mut r.alias {
            lowercase_ident(id);
        }
    }
}

fn lowercase_select_item_idents(item: &mut SelectItem) {
    match item {
        SelectItem::Expr { expr, alias } => {
            lowercase_expr_idents(expr);
            if let Some(a) = alias {
                lowercase_ident(a);
            }
        }
        SelectItem::Wildcard(opts) => lowercase_wildcard_options(opts),
        SelectItem::QualifiedWildcard { qualifier, options } => {
            lowercase_expr_idents(qualifier);
            lowercase_wildcard_options(options);
        }
    }
}

fn lowercase_group_by_item_idents(item: &mut GroupByItem) {
    match item {
        GroupByItem::Expr(e) => lowercase_expr_idents(e),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            for e in es {
                lowercase_expr_idents(e);
            }
        }
        GroupByItem::GroupingSets(sets) => {
            for s in sets {
                lowercase_group_by_item_idents(s);
            }
        }
        GroupByItem::Empty => {}
    }
}

fn lowercase_group_by_idents(g: &mut GroupBy) {
    if let GroupBy::Items(items) = g {
        for item in items {
            lowercase_group_by_item_idents(item);
        }
    }
}

fn lowercase_select_idents(s: &mut Select) {
    for item in &mut s.projection {
        lowercase_select_item_idents(item);
    }
    for t in &mut s.from {
        lowercase_table_with_joins_idents(t);
    }
    if let Some(w) = &mut s.where_clause {
        lowercase_expr_idents(w);
    }
    if let Some(g) = &mut s.group_by {
        lowercase_group_by_idents(g);
    }
    if let Some(h) = &mut s.having {
        lowercase_expr_idents(h);
    }
    if let Some(q) = &mut s.qualify {
        lowercase_expr_idents(q);
    }
    for w in &mut s.window {
        lowercase_ident(&mut w.name);
        if let Some(base) = &mut w.spec.base {
            lowercase_ident(base);
        }
        for e in &mut w.spec.partition_by {
            lowercase_expr_idents(e);
        }
        for o in &mut w.spec.order_by {
            lowercase_expr_idents(&mut o.expr);
        }
    }
}

fn lowercase_body_idents(b: &mut SetExpr) {
    match b {
        SetExpr::Select(s) => lowercase_select_idents(s),
        SetExpr::Query(q) => lowercase_query_idents(q),
        SetExpr::SetOperation { left, right, .. } => {
            lowercase_body_idents(left);
            lowercase_body_idents(right);
        }
        SetExpr::From(tables) => {
            for t in tables {
                lowercase_table_with_joins_idents(t);
            }
        }
    }
}

fn lowercase_query_idents(q: &mut Query) {
    if let Some(w) = &mut q.with {
        for cte in &mut w.ctes {
            cte.name.value = cte.name.value.to_ascii_lowercase();
            lowercase_query_idents(&mut cte.query);
        }
    }
    lowercase_body_idents(&mut q.body);
    for o in &mut q.order_by {
        lowercase_expr_idents(&mut o.expr);
    }
}

fn same_query(l: &Query, r: &Query, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    let (mut a, mut b) = (l.clone(), r.clone());
    lowercase_query_idents(&mut a);
    lowercase_query_idents(&mut b);
    a == b
}

fn same_body(l: &SetExpr, r: &SetExpr, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    let (mut a, mut b) = (l.clone(), r.clone());
    lowercase_body_idents(&mut a);
    lowercase_body_idents(&mut b);
    a == b
}

fn same_item(l: &SelectItem, r: &SelectItem, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    let (mut a, mut b) = (l.clone(), r.clone());
    lowercase_select_item_idents(&mut a);
    lowercase_select_item_idents(&mut b);
    a == b
}

fn same_twj(l: &TableWithJoins, r: &TableWithJoins, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    let (mut a, mut b) = (l.clone(), r.clone());
    lowercase_table_with_joins_idents(&mut a);
    lowercase_table_with_joins_idents(&mut b);
    a == b
}

fn same_factor(l: &TableFactor, r: &TableFactor, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    let (mut a, mut b) = (l.clone(), r.clone());
    lowercase_table_factor_idents(&mut a);
    lowercase_table_factor_idents(&mut b);
    a == b
}

fn same_join(l: &Join, r: &Join, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    let (mut a, mut b) = (l.clone(), r.clone());
    lowercase_join_idents(&mut a);
    lowercase_join_idents(&mut b);
    a == b
}

fn same_opt_expr(l: &Option<Expr>, r: &Option<Expr>, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    match (l, r) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let (mut a, mut b) = (x.clone(), y.clone());
            lowercase_expr_idents(&mut a);
            lowercase_expr_idents(&mut b);
            a == b
        }
        _ => false,
    }
}

fn same_group_by(l: &Option<GroupBy>, r: &Option<GroupBy>, ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    match (l, r) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let (mut a, mut b) = (x.clone(), y.clone());
            lowercase_group_by_idents(&mut a);
            lowercase_group_by_idents(&mut b);
            a == b
        }
        _ => false,
    }
}

fn same_order_by(l: &[OrderByExpr], r: &[OrderByExpr], ci: bool) -> bool {
    if !ci {
        return l == r;
    }
    if l.len() != r.len() {
        return false;
    }
    l.iter().zip(r).all(|(x, y)| {
        let (mut a, mut b) = (x.clone(), y.clone());
        lowercase_expr_idents(&mut a.expr);
        lowercase_expr_idents(&mut b.expr);
        a == b
    })
}

fn diff_query(l: &Query, r: &Query, path: &mut Vec<String>, ci: bool) -> Option<Difference> {
    match (&l.with, &r.with) {
        (None, None) => {}
        (Some(a), Some(b)) if a.ctes.len() == b.ctes.len() => {
            for (x, y) in a.ctes.iter().zip(&b.ctes) {
                let name_differs = if ci {
                    !x.name.value.eq_ignore_ascii_case(&y.name.value)
                } else {
                    x.name.value != y.name.value
                };
                if name_differs {
                    return Some(found(
                        path,
                        "WITH",
                        Some(format!("CTE {}", x.name.value)),
                        Some(format!("CTE {}", y.name.value)),
                    ));
                }
                if !same_query(&x.query, &y.query, ci) {
                    path.push(format!("CTE `{}`", x.name.value));
                    let d = diff_query(&x.query, &y.query, path, ci);
                    path.pop();
                    if d.is_some() {
                        return d;
                    }
                }
            }
        }
        (a, b) => {
            let count = |w: &Option<With>| match w {
                Some(w) => format!("{} CTE(s)", w.ctes.len()),
                None => "no WITH".to_string(),
            };
            return Some(found(path, "WITH", Some(count(a)), Some(count(b))));
        }
    }
    if !same_body(&l.body, &r.body, ci) {
        if let Some(d) = diff_body(&l.body, &r.body, path, ci) {
            return Some(d);
        }
    }
    if !same_order_by(&l.order_by, &r.order_by, ci) {
        let text = |q: &Query| {
            Some(clip(
                q.order_by
                    .iter()
                    .map(|o| expr_text(&o.expr))
                    .collect::<Vec<_>>()
                    .join(", "),
            ))
            .filter(|s| !s.is_empty())
        };
        return Some(found(path, "ORDER BY", text(l), text(r)));
    }
    if l.limit != r.limit {
        let text = |q: &Query| q.limit.as_ref().map(|_| "LIMIT ?".to_string());
        return Some(found(path, "LIMIT", text(l), text(r)));
    }
    if l.pipes != r.pipes {
        return Some(found(path, "pipe operators", None, None));
    }
    None
}

fn diff_body(l: &SetExpr, r: &SetExpr, path: &mut Vec<String>, ci: bool) -> Option<Difference> {
    match (l, r) {
        (SetExpr::Select(a), SetExpr::Select(b)) => diff_select(a, b, path, ci),
        (SetExpr::Query(a), SetExpr::Query(b)) => diff_query(a, b, path, ci),
        (
            SetExpr::SetOperation {
                op: o1,
                quantifier: q1,
                left: l1,
                right: r1,
                ..
            },
            SetExpr::SetOperation {
                op: o2,
                quantifier: q2,
                left: l2,
                right: r2,
                ..
            },
        ) => {
            if o1 != o2 || q1 != q2 {
                let text = |o: &SetOperator, q: &SetQuantifier| {
                    Some(format!("{} {}", set_op_name(o), quantifier_name(q)))
                };
                return Some(found(path, "set operation", text(o1, q1), text(o2, q2)));
            }
            if !same_body(l1, l2, ci) {
                path.push("left branch".to_string());
                let d = diff_body(l1, l2, path, ci);
                path.pop();
                if d.is_some() {
                    return d;
                }
            }
            path.push("right branch".to_string());
            let d = diff_body(r1, r2, path, ci);
            path.pop();
            d
        }
        _ => Some(found(
            path,
            "query body",
            Some(body_kind(l).into()),
            Some(body_kind(r).into()),
        )),
    }
}

fn body_kind(body: &SetExpr) -> &'static str {
    match body {
        SetExpr::Select(_) => "SELECT",
        SetExpr::Query(_) => "parenthesized query",
        SetExpr::SetOperation { .. } => "set operation",
        SetExpr::From(_) => "FROM (pipe query)",
    }
}

fn set_op_name(op: &SetOperator) -> &'static str {
    match op {
        SetOperator::Union => "UNION",
        SetOperator::Intersect => "INTERSECT",
        SetOperator::Except => "EXCEPT",
    }
}

fn quantifier_name(q: &SetQuantifier) -> &'static str {
    match q {
        SetQuantifier::All => "ALL",
        SetQuantifier::Distinct => "DISTINCT",
        SetQuantifier::None => "",
    }
}

fn diff_select(l: &Select, r: &Select, path: &mut Vec<String>, ci: bool) -> Option<Difference> {
    if l.distinct != r.distinct {
        let text = |s: &Select| {
            Some(
                if s.distinct {
                    "SELECT DISTINCT"
                } else {
                    "SELECT"
                }
                .into(),
            )
        };
        return Some(found(path, "SELECT DISTINCT", text(l), text(r)));
    }
    if l.projection.len() != r.projection.len() {
        let text = |s: &Select| Some(format!("{} output column(s)", s.projection.len()));
        return Some(found(path, "SELECT list", text(l), text(r)));
    }
    for (i, (a, b)) in l.projection.iter().zip(&r.projection).enumerate() {
        if !same_item(a, b, ci) {
            return Some(found(
                path,
                &format!("output column {}", i + 1),
                Some(item_text(a)),
                Some(item_text(b)),
            ));
        }
    }
    if l.from.len() != r.from.len() {
        let text = |s: &Select| Some(format!("{} relation(s)", s.from.len()));
        return Some(found(path, "FROM", text(l), text(r)));
    }
    for (a, b) in l.from.iter().zip(&r.from) {
        if same_twj(a, b, ci) {
            continue;
        }
        if !same_factor(&a.relation, &b.relation, ci) {
            if let (
                TableFactor::Derived {
                    subquery: x,
                    alias: ax,
                    ..
                },
                TableFactor::Derived { subquery: y, .. },
            ) = (&a.relation, &b.relation)
            {
                path.push(match ax {
                    Some(alias) => format!("derived table `{}`", alias.value),
                    None => "derived table".to_string(),
                });
                let d = diff_query(x, y, path, ci);
                path.pop();
                if d.is_some() {
                    return d;
                }
            }
            return Some(found(
                path,
                "FROM",
                Some(factor_text(&a.relation)),
                Some(factor_text(&b.relation)),
            ));
        }
        if a.joins.len() != b.joins.len() {
            let text = |t: &TableWithJoins| Some(format!("{} join(s)", t.joins.len()));
            return Some(found(path, "JOIN", text(a), text(b)));
        }
        for (x, y) in a.joins.iter().zip(&b.joins) {
            if !same_join(x, y, ci) {
                return Some(found(path, "JOIN", Some(join_text(x)), Some(join_text(y))));
            }
        }
    }
    if !same_opt_expr(&l.where_clause, &r.where_clause, ci) {
        let text = |s: &Select| s.where_clause.as_ref().map(expr_text);
        return Some(found(path, "WHERE", text(l), text(r)));
    }
    if !same_group_by(&l.group_by, &r.group_by, ci) {
        return Some(found(
            path,
            "GROUP BY",
            group_text(&l.group_by),
            group_text(&r.group_by),
        ));
    }
    if !same_opt_expr(&l.having, &r.having, ci) {
        let text = |s: &Select| s.having.as_ref().map(expr_text);
        return Some(found(path, "HAVING", text(l), text(r)));
    }
    if !same_opt_expr(&l.qualify, &r.qualify, ci) {
        let text = |s: &Select| s.qualify.as_ref().map(expr_text);
        return Some(found(path, "QUALIFY", text(l), text(r)));
    }
    if ci {
        None
    } else {
        Some(found(path, "SELECT", None, None))
    }
}

// ------------------------------------------------------------------ nondeterminism

/// The first nondeterministic site of a query: what it is, and its literal-free text.
fn nondeterministic_site(q: &Query) -> Option<(String, String)> {
    #[derive(Default)]
    struct Find {
        volatile: Option<String>,
        tie: Option<(String, String)>,
        routine: Option<String>,
        limit_without_order: bool,
    }
    impl Visitor for Find {
        fn visit_query(&mut self, q: &Query) {
            if q.limit.is_some() && q.order_by.is_empty() {
                self.limit_without_order = true;
            }
        }
        fn visit_expr(&mut self, e: &Expr) {
            let Expr::Function(f) = e else { return };
            let upper = f.upper_name();
            let text = || expr_text(e);
            use crate::volatile::{classify, Volatility};
            match classify(&upper) {
                Volatility::PerRow if self.volatile.is_none() => self.volatile = Some(text()),
                Volatility::Routine if self.routine.is_none() => self.routine = Some(text()),
                Volatility::OrderDependent if self.tie.is_none() => {
                    self.tie = Some(("order-dependent aggregate".into(), text()))
                }
                _ if f.over.is_some() && self.tie.is_none() => {
                    self.tie = Some(("window function".into(), text()))
                }
                _ => {}
            }
        }
    }
    let mut find = Find::default();
    walk_query(q, &mut find);
    if let Some(t) = find.volatile {
        return Some(("volatile function".into(), t));
    }
    if find.limit_without_order {
        return Some(("LIMIT without ORDER BY".into(), "LIMIT ?".into()));
    }
    if let Some(t) = find.tie {
        return Some(t);
    }
    find.routine.map(|t| ("routine call".to_string(), t))
}

// ------------------------------------------------------------------ blocked shapes

/// Where a filter above an aggregate sits, with the filter of the other side's grouped select.
fn filter_site(l: &Query, r: &Query) -> Option<Difference> {
    let (a, b) = (shape_of(l), shape_of(r));
    let path = vec!["outer WHERE above an aggregating subquery".to_string()];
    match (a.outer_filter, b.outer_filter) {
        (Some(outer), None) => Some(Difference {
            path,
            left: Some(outer),
            right: b.grouped_filter,
        }),
        (None, Some(outer)) => Some(Difference {
            path,
            left: a.grouped_filter,
            right: Some(outer),
        }),
        _ => None,
    }
}

/// What a query is made of, for finding the first structural difference.
#[derive(Debug, Default)]
struct Shape {
    ctes: usize,
    derived: usize,
    grouped: usize,
    distinct: usize,
    windows: usize,
    set_ops: BTreeSet<String>,
    subquery_predicates: usize,
    scalar_subqueries: usize,
    inner_joins: usize,
    outer_joins: usize,
    order_by: usize,
    limit: usize,
    having: usize,
    qualify: usize,
    /// A WHERE over a derived table or CTE that aggregates.
    filter_above_aggregate: usize,
    relations: BTreeSet<String>,
    aggregates: BTreeSet<String>,
    functions: BTreeSet<String>,
    unnest: usize,
    case: usize,
    /// The text of the first filter above an aggregate, and of the first filter of a grouped select.
    outer_filter: Option<String>,
    grouped_filter: Option<String>,
}

struct ShapeVisitor {
    shape: Shape,
    aggregating_ctes: BTreeSet<String>,
}

fn select_aggregates(s: &Select) -> bool {
    s.group_by.is_some() || {
        struct Any(bool);
        impl Visitor for Any {
            fn visit_expr(&mut self, e: &Expr) {
                if let Expr::Function(f) = e {
                    if crate::volatile::is_aggregate_call(f) {
                        self.0 = true;
                    }
                }
            }
        }
        let mut any = Any(false);
        for item in &s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr(expr, &mut any);
            }
        }
        any.0
    }
}

fn query_aggregates(q: &Query) -> bool {
    matches!(&q.body, SetExpr::Select(s) if select_aggregates(s))
}

impl Visitor for ShapeVisitor {
    fn visit_query(&mut self, q: &Query) {
        if let Some(with) = &q.with {
            self.shape.ctes += with.ctes.len();
            for cte in &with.ctes {
                if query_aggregates(&cte.query) {
                    self.aggregating_ctes
                        .insert(cte.name.value.to_ascii_lowercase());
                }
            }
        }
        if !q.order_by.is_empty() {
            self.shape.order_by += 1;
        }
        if q.limit.is_some() {
            self.shape.limit += 1;
        }
        let mut ops = Vec::new();
        collect_set_ops(&q.body, &mut ops);
        self.shape.set_ops.extend(ops);
    }

    fn visit_select(&mut self, s: &Select) {
        if s.distinct {
            self.shape.distinct += 1;
        }
        if s.group_by.is_some() {
            self.shape.grouped += 1;
            if self.shape.grouped_filter.is_none() {
                self.shape.grouped_filter = s.where_clause.as_ref().map(expr_text);
            }
        }
        if s.having.is_some() {
            self.shape.having += 1;
        }
        if s.qualify.is_some() {
            self.shape.qualify += 1;
        }
        let reads_aggregate = s.from.iter().any(|t| match &t.relation {
            TableFactor::Derived { subquery, .. } => query_aggregates(subquery),
            TableFactor::Table { name, .. } => self
                .aggregating_ctes
                .contains(&name.dotted().to_ascii_lowercase()),
            _ => false,
        });
        if reads_aggregate && s.where_clause.is_some() && !select_aggregates(s) {
            self.shape.filter_above_aggregate += 1;
            if self.shape.outer_filter.is_none() {
                self.shape.outer_filter = s.where_clause.as_ref().map(expr_text);
            }
        }
        for t in &s.from {
            for j in &t.joins {
                match j.kind {
                    JoinKind::Inner | JoinKind::Cross => self.shape.inner_joins += 1,
                    _ => self.shape.outer_joins += 1,
                }
            }
        }
    }

    fn visit_table_factor(&mut self, f: &TableFactor) {
        match f {
            TableFactor::Table { name, .. } => {
                let key = name.dotted().to_ascii_lowercase();
                if !self.aggregating_ctes.contains(&key) {
                    self.shape.relations.insert(key);
                }
            }
            TableFactor::Derived { .. } => self.shape.derived += 1,
            TableFactor::Unnest { .. } => self.shape.unnest += 1,
            _ => {}
        }
    }

    fn visit_expr(&mut self, e: &Expr) {
        match e {
            Expr::Function(f) => {
                let name = f.upper_name();
                if f.over.is_some() {
                    self.shape.windows += 1;
                } else if crate::volatile::is_aggregate_call(f) {
                    self.shape.aggregates.insert(name);
                } else {
                    self.shape.functions.insert(name);
                }
            }
            Expr::Exists(_) | Expr::InSubquery { .. } => self.shape.subquery_predicates += 1,
            Expr::Subquery(_) | Expr::ArraySubquery(_) => self.shape.scalar_subqueries += 1,
            Expr::Case { .. } => self.shape.case += 1,
            _ => {}
        }
    }
}

fn collect_set_ops(body: &SetExpr, out: &mut Vec<String>) {
    if let SetExpr::SetOperation {
        op,
        quantifier,
        left,
        right,
        ..
    } = body
    {
        out.push(format!(
            "{} {}",
            set_op_name(op),
            quantifier_name(quantifier)
        ));
        collect_set_ops(left, out);
        collect_set_ops(right, out);
    }
}

fn shape_of(q: &Query) -> Shape {
    let mut v = ShapeVisitor {
        shape: Shape::default(),
        aggregating_ctes: BTreeSet::new(),
    };
    walk_query(q, &mut v);
    v.shape
}

/// The family of algebraic rule that would relate two queries the prover could not relate, and
/// what is missing, from their first structural difference. Returns [`UNCLASSIFIED_FAMILY`]
/// only when no known shape matches.
///
/// The families are:
/// `filter on a grouping key above an aggregate`, `set operation rewrite`,
/// `window function rewrite`, `DISTINCT and GROUP BY interchange`,
/// `semi-join and subquery decorrelation`, `outer join reordering or elimination`,
/// `inner join reordering or elimination`, `CTE inlining or derived table flattening`,
/// `aggregate function rewrite`, `relation substitution`, `ORDER BY and LIMIT rewrite`,
/// `scalar function rewrite`, `expression equivalence beyond the predicate solver`.
pub fn blocked_shape(l: &Query, r: &Query) -> (String, String) {
    let (a, b) = (shape_of(l), shape_of(r));
    let family = |name: &str, detail: &str| (name.to_string(), detail.to_string());
    if a.filter_above_aggregate != b.filter_above_aggregate {
        return family(
            FILTER_ABOVE_AGGREGATE,
            "a rule that moves a filter on a grouping key between the outer query and the aggregating subquery (above and below the GROUP BY) does not exist yet",
        );
    }
    if a.set_ops != b.set_ops {
        return family(
            "set operation rewrite",
            "a rule relating UNION, INTERSECT and EXCEPT (ALL or DISTINCT) forms of this shape does not exist yet",
        );
    }
    if a.windows != b.windows {
        return family(
            "window function rewrite",
            "a rule relating a window function to the aggregate or join form on the other side does not exist yet",
        );
    }
    if a.distinct != b.distinct && a.grouped != b.grouped {
        return family(
            "DISTINCT and GROUP BY interchange",
            "a rule that replaces DISTINCT by a GROUP BY over the same columns (or back) for this shape does not exist yet",
        );
    }
    if a.subquery_predicates != b.subquery_predicates || a.scalar_subqueries != b.scalar_subqueries
    {
        return family(
            "semi-join and subquery decorrelation",
            "a rule relating an IN, EXISTS or scalar subquery to the join form on the other side does not exist yet",
        );
    }
    if a.outer_joins != b.outer_joins || (a.outer_joins > 0 && a.inner_joins != b.inner_joins) {
        return family(
            "outer join reordering or elimination",
            "a rule that reorders, rewrites or removes an outer join here (its null-supplying side is observed) does not exist yet",
        );
    }
    if a.inner_joins != b.inner_joins {
        return family(
            "inner join reordering or elimination",
            "a rule that removes or merges an inner join here (it needs a declared key or foreign key) does not exist yet",
        );
    }
    if a.ctes != b.ctes || a.derived != b.derived {
        return family(
            "CTE inlining or derived table flattening",
            "a rule that inlines a CTE or flattens a derived table of this shape does not exist yet",
        );
    }
    if a.relations != b.relations {
        return family(
            "relation substitution",
            "the queries read different relations: declare how they relate (a view definition or a key), or confirm that they differ",
        );
    }
    if a.grouped != b.grouped || a.having != b.having || a.aggregates != b.aggregates {
        return family(
            "aggregate function rewrite",
            "a rule relating these aggregate or grouping forms (including HAVING) does not exist yet",
        );
    }
    if a.order_by != b.order_by || a.limit != b.limit || a.qualify != b.qualify {
        return family(
            "ORDER BY and LIMIT rewrite",
            "a rule relating these ordering, LIMIT or QUALIFY forms does not exist yet",
        );
    }
    if a.functions != b.functions || a.case != b.case || a.unnest != b.unnest {
        return family(
            "scalar function rewrite",
            "a rule relating these scalar functions or CASE forms does not exist yet",
        );
    }
    if l != r {
        return family(
            "expression equivalence beyond the predicate solver",
            "the structures agree but a filter or select-list expression differs in a way the predicate solver and row conditions do not decide",
        );
    }
    family(
        UNCLASSIFIED_FAMILY,
        "no rule of the prover relates the two queries",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_query;

    fn family(a: &str, b: &str) -> String {
        blocked_shape(&parse_query(a).unwrap(), &parse_query(b).unwrap()).0
    }

    #[test]
    fn codes_are_unique_snake_case() {
        let mut seen = BTreeSet::new();
        for c in UnknownReasonCode::ALL {
            assert!(seen.insert(c.as_str()));
            assert_eq!(serde_json::to_value(c).unwrap(), c.as_str());
        }
    }

    #[test]
    fn typed_constructors_set_the_code_and_the_resolution() {
        let cases = [
            (
                VerdictReason::unsupported_syntax("query", "list the columns"),
                UnknownReasonCode::UnsupportedSyntax,
                ResolutionKind::ReviseInput,
            ),
            (
                VerdictReason::invalid_request("query", "give a query"),
                UnknownReasonCode::InvalidRequest,
                ResolutionKind::ReviseInput,
            ),
            (
                VerdictReason::statement_mismatch("query", "give one query"),
                UnknownReasonCode::StatementMismatch,
                ResolutionKind::ReviseInput,
            ),
            (
                VerdictReason::missing_schema("query", "add the column"),
                UnknownReasonCode::MissingSchema,
                ResolutionKind::SchemaColumn,
            ),
        ];
        for (reason, code, kind) in cases {
            assert_eq!(reason.code, code);
            assert_eq!(reason.resolution.kind, kind);
            assert_eq!(reason.location.scope, "query");
            assert!(reason.resolution.rule_family.is_none());
            assert!(!reason.resolution.detail.is_empty());
        }
    }

    #[test]
    fn every_missing_schema_reason_resolves_through_the_schema() {
        // a `missing_schema` reason is settled by the schema file, so its resolution must say
        // so: a `declaration` resolution would point the caller at a facts file instead
        for text in [
            "aggregation order may affect a floating-point result",
            "the query references a column absent from the schema",
            "a table without declared columns",
            "the comparison needs a schema",
            "the output columns are not shown to agree",
        ] {
            let reason = VerdictReason::from_text(text, "query");
            assert_eq!(reason.code, UnknownReasonCode::MissingSchema, "{text}");
            assert_eq!(
                reason.resolution.kind,
                ResolutionKind::SchemaColumn,
                "{text}"
            );
        }
        let float = VerdictReason::from_text(
            "aggregation order may affect a floating-point result",
            "query",
        );
        assert!(float.resolution.detail.contains("in the schema"));
    }

    #[test]
    fn families_name_the_first_difference() {
        assert_eq!(
            family(
                "SELECT k, c FROM (SELECT k, COUNT(*) AS c FROM t GROUP BY k) WHERE k > 1",
                "SELECT k, COUNT(*) AS c FROM t WHERE k > 1 GROUP BY k",
            ),
            "filter on a grouping key above an aggregate"
        );
        assert_eq!(
            family(
                "SELECT a FROM t UNION ALL SELECT a FROM u",
                "SELECT a FROM t"
            ),
            "set operation rewrite"
        );
        assert_eq!(
            family(
                "SELECT a FROM t WHERE a IN (SELECT a FROM u)",
                "SELECT t.a FROM t JOIN u ON t.a = u.a"
            ),
            "semi-join and subquery decorrelation"
        );
        assert_eq!(
            family("SELECT DISTINCT a FROM t", "SELECT a FROM t GROUP BY a"),
            "DISTINCT and GROUP BY interchange"
        );
        assert_eq!(
            family(
                "SELECT a FROM t LEFT JOIN u ON t.a = u.a",
                "SELECT a FROM t"
            ),
            "outer join reordering or elimination"
        );
        assert_eq!(
            family(
                "WITH x AS (SELECT a FROM t) SELECT a FROM x",
                "SELECT a FROM t"
            ),
            "CTE inlining or derived table flattening"
        );
        assert_eq!(
            family("SELECT a FROM t", "SELECT a FROM u"),
            "relation substitution"
        );
    }

    #[test]
    fn fragments_hide_literals() {
        let l = parse_query("SELECT a FROM t WHERE secret = 'hunter2' AND n > 4242").unwrap();
        let r = parse_query("SELECT a FROM t WHERE secret = 'hunter3'").unwrap();
        let d = locate_difference(&l, &r).unwrap();
        let text = format!("{d:?}");
        assert!(!text.contains("hunter") && !text.contains("4242"), "{text}");
        assert_eq!(d.path, ["WHERE"]);
    }

    #[test]
    fn locations_descend_into_ctes_and_derived_tables() {
        let l = parse_query("WITH x AS (SELECT a FROM t WHERE a > 1) SELECT a FROM x").unwrap();
        let r = parse_query("WITH x AS (SELECT a FROM t WHERE a > 2) SELECT a FROM x").unwrap();
        assert_eq!(
            locate_difference(&l, &r).unwrap().path,
            ["CTE `x`", "WHERE"]
        );
        let l = parse_query("SELECT a FROM (SELECT a FROM t WHERE a > 1) AS d").unwrap();
        let r = parse_query("SELECT a FROM (SELECT a FROM t WHERE a > 2) AS d").unwrap();
        assert_eq!(
            locate_difference(&l, &r).unwrap().path,
            ["derived table `d`", "WHERE"]
        );
    }

    #[test]
    fn locations_skip_case_only_cte_and_alias_diffs_for_real_blocker() {
        let l = parse_query(
            "WITH BASE AS (SELECT A AS X FROM T WHERE A > 1) SELECT X FROM BASE WHERE X > 10",
        )
        .unwrap();
        let r = parse_query(
            "WITH base AS (SELECT a AS x FROM t WHERE a > 1) SELECT x FROM base WHERE x > 20",
        )
        .unwrap();
        let d = locate_difference(&l, &r).unwrap();
        assert_eq!(d.path, ["WHERE"], "{d:?}");

        // When queries differ ONLY by case (e.g. BigQuery table-name case), fall back to exact diff.
        let l_case = parse_query("SELECT id FROM sales.Customers").unwrap();
        let r_case = parse_query("SELECT id FROM sales.customers").unwrap();
        let d_case = locate_difference(&l_case, &r_case).unwrap();
        assert_eq!(d_case.path, ["FROM"], "{d_case:?}");
    }
}
