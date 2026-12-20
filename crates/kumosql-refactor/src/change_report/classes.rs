//! One class per modified model: `config_only`, `refactor`, `behavior_change` or `unclassified`.
//!
//! The class is what a reviewer wants first. It never overrides the verification label; it
//! reads the same evidence and says what kind of change it is:
//!
//! * `config_only`: the description, tags, assertions or column docs changed and the query is
//!   identical after normalization (layout, keyword case). The prover is **not** run for such a
//!   change: there is no query change to prove.
//! * `refactor`: the query changed, the verification label is `proven` and the proof was admitted
//!   under the active admission policy. The evidence lists the assumption categories the proof
//!   rests on.
//! * `behavior_change`: a difference is *established*, never merely unproven: the prover found a
//!   witnessed difference (a database on which the two queries return different results), the
//!   difference surface is exact (every row satisfying it is treated differently), the output
//!   columns moved, or an execution setting changed (`disabled`, incremental settings, ...). The
//!   evidence summarizes the affected columns and rows and, for a changed `WHERE`, `HAVING` or
//!   `QUALIFY`, the predicate before and after.
//! * `unclassified`: anything else, with the typed `unknown_reason` of the verification. An
//!   unproven change with no evidence of a difference is `unclassified`.

use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_pipeline::Model;
use kumosql_prover::admission::PremiseKind;
use kumosql_prover::assumptions::category_of;
use kumosql_prover::{
    DifferenceSurface, Resolution, ResolutionKind, UnknownReasonCode, VerdictReason,
};
use kumosql_rewrite::{layout_only_change, Verification};
use kumosql_sql::ast::{
    walk_expr_mut, BinaryOperator, Expr, Ident, Literal, ObjectName, Parameter, Query, Select,
    SelectItem, SetExpr, TableFactor, UnaryOperator,
};
use kumosql_sql::printer::{expr_to_sql, query_to_sql};
use serde::Serialize;
use serde_json::{json, Map, Value};

/// The four classes, as spelled in the JSON.
pub const CLASSES: [&str; 4] = ["config_only", "refactor", "behavior_change", "unclassified"];

/// Definition parts that are configuration of what is checked or in what order things run, not of
/// what is materialized: `constraints` (the assertions) can be part of a config-only change.
const CONFIG_PARTS: &[&str] = &["constraints"];
/// Parts that neither change what is materialized nor are config the issue lists.
const ORDERING_PARTS: &[&str] = &["dependencies"];

/// Counts the runs of the equivalence prover and of the difference search, so a caller (a test)
/// can show a change never reached them.
pub(super) fn count(counter: Option<&AtomicUsize>) {
    if let Some(counter) = counter {
        counter.fetch_add(1, Ordering::SeqCst);
    }
}

fn same<T: Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

/// Which of description, tags, assertions and column docs differ, by name.
pub(super) fn config_changes(old: &Model, new: &Model) -> Vec<&'static str> {
    let mut changed = Vec::new();
    if old.description != new.description {
        changed.push("description");
    }
    let tags = |m: &Model| {
        m.tags
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    if tags(old) != tags(new) {
        changed.push("tags");
    }
    if old.non_null != new.non_null
        || old.assertion_unique_keys != new.assertion_unique_keys
        || old.row_conditions != new.row_conditions
        || old.assertion_scope.claims != new.assertion_scope.claims
    {
        changed.push("assertions");
    }
    if old.columns_doc != new.columns_doc {
        changed.push("column_docs");
    }
    changed
}

/// Whether everything of the model other than its description, tags, assertions and column docs
/// reads the same.
fn rest_unchanged(old: &Model, new: &Model) -> bool {
    old.target == new.target
        && old.partition_by == new.partition_by
        && old.cluster_by == new.cluster_by
        && old.require_partition_filter == new.require_partition_filter
        && old.has_output == new.has_output
        && old.masked_expressions == new.masked_expressions
        && old.config_reads_unread == new.config_reads_unread
        && !old.assertion_scope.config_unreadable
        && !new.assertion_scope.config_unreadable
        && same(&old.policy_tags, &new.policy_tags)
}

fn sql_identical(old: &Model, new: &Model) -> bool {
    old.sql == new.sql || layout_only_change(&old.sql, &new.sql)
}

/// The config-only change of a model, when it is one: some of description, tags, assertions and
/// column docs changed and nothing else did (the query is identical after normalization, the
/// resolved output and the execution settings are unchanged). `None` otherwise.
pub(super) fn config_only(
    old: &Model,
    new: &Model,
    delta: &Map<String, Value>,
    definition: &[&str],
) -> Option<Vec<&'static str>> {
    let changed = config_changes(old, new);
    let only_config = definition.iter().all(|d| CONFIG_PARTS.contains(d));
    (!changed.is_empty()
        && only_config
        && delta.is_empty()
        && rest_unchanged(old, new)
        && sql_identical(old, new))
    .then_some(changed)
}

/// What the verifier established about a changed query, read once from its result.
#[derive(Debug, Clone, Default)]
pub(super) struct ProofSummary {
    /// A check recorded a witnessed difference for some statement.
    pub refuted: bool,
    pub admitted: bool,
    pub methods: Vec<String>,
    pub assumptions: Vec<String>,
    pub categories: Vec<&'static str>,
}

impl ProofSummary {
    pub(super) fn of(result: &Verification) -> Self {
        let mut summary = ProofSummary {
            admitted: result.admission.permitted,
            ..ProofSummary::default()
        };
        let kinds = [
            PremiseKind::SuccessfulResultsScope,
            PremiseKind::ClosedEvaluation,
            PremiseKind::DeclaredType,
            PremiseKind::DeclaredFact,
            PremiseKind::NoNan,
            PremiseKind::FloatAggregationOrder,
            PremiseKind::SameTieBreaking,
            PremiseKind::Routine,
            PremiseKind::ExactArithmetic,
            PremiseKind::NameResolution,
            PremiseKind::StableQuery,
            PremiseKind::Unrecognized,
        ];
        for check in result
            .checks
            .iter()
            .filter(|c| c.kind == "equivalence_proof")
        {
            for key in ["methods", "assumptions"] {
                let target = if key == "methods" {
                    &mut summary.methods
                } else {
                    &mut summary.assumptions
                };
                for item in check
                    .evidence
                    .get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !target.iter().any(|t| t == item) {
                        target.push(item.to_string());
                    }
                }
            }
            for proof in check
                .evidence
                .get("proofs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if proof["outcome"] == "witnessed_difference" {
                    summary.refuted = true;
                }
                for premise in proof["premises"].as_array().into_iter().flatten() {
                    let category = kinds
                        .iter()
                        .find(|k| serde_json::to_value(k).ok().as_ref() == Some(&premise["kind"]))
                        .map(|k| category_of(*k).as_str());
                    if let Some(category) = category {
                        if !summary.categories.contains(&category) {
                            summary.categories.push(category);
                        }
                    }
                }
            }
        }
        summary.categories.sort_unstable();
        summary
    }
}

/// `WHERE`, `HAVING` and `QUALIFY` of each select that reads differently, the output columns of
/// the main select whose expression changed, and whether a `WHERE` filter switched to or from an
/// obviously constant-false predicate.
#[derive(Debug, Clone, Default)]
pub(super) struct QueryDiff {
    pub predicates: Vec<Value>,
    pub columns: Vec<String>,
    pub constant_false_filter: bool,
}

fn redact_table_names(query: &mut Query) {
    query.visit_tables_mut(&mut |factor, bound| {
        if !bound {
            if let TableFactor::Table { name, .. } = factor {
                *name = ObjectName(vec![Ident::new("redacted_table")]);
            }
        }
    });
}

fn redact_predicate(expr: &Expr) -> String {
    let mut e = expr.clone();
    walk_expr_mut(&mut e, true, &mut |x| match x {
        Expr::Literal(l)
            if !matches!(l, Literal::Null | Literal::Bool(_) | Literal::Interval(_)) =>
        {
            *x = Expr::Parameter(Parameter::Positional);
        }
        Expr::Subquery(q)
        | Expr::ArraySubquery(q)
        | Expr::Exists(q)
        | Expr::InSubquery { subquery: q, .. } => {
            redact_table_names(q);
        }
        _ => {}
    });
    walk_expr_mut(&mut e, true, &mut |x| match x {
        Expr::Identifier(id) if id.quoted => {
            id.quoted = false;
            if id.value.contains('.') {
                id.value = "redacted_table".to_string();
            }
        }
        Expr::CompoundIdentifier(parts) => {
            for p in parts {
                if p.quoted {
                    p.quoted = false;
                    if p.value.contains('.') {
                        p.value = "redacted_table".to_string();
                    }
                }
            }
        }
        _ => {}
    });
    expr_to_sql(&e)
}

fn strip_trailing_ellipsis(text: &str) -> (&str, bool) {
    match text.strip_suffix("...") {
        Some(rest) => (rest, true),
        None => (text, false),
    }
}

fn is_join_or_from_scope(scope: &str) -> bool {
    let last = scope.rsplit(['>', ':']).next().unwrap_or(scope).trim();
    matches!(last, "FROM" | "JOIN")
}

fn redact_table_fragment(fragment: &str) -> String {
    let trimmed = fragment.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("(subquery)")
        || trimmed.starts_with("UNNEST(")
        || trimmed.starts_with('<')
        || trimmed.ends_with("relation(s)")
        || trimmed.ends_with("join(s)")
    {
        return trimmed.to_string();
    }
    for prefix in [
        "INNER JOIN ",
        "LEFT JOIN ",
        "RIGHT JOIN ",
        "FULL JOIN ",
        "CROSS JOIN ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return format!("{prefix}{}", redact_table_fragment(rest));
        }
    }
    "redacted_table".to_string()
}

fn is_dotted_ident(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() >= 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Lexical fallback for fragments that do not parse as a single SQL expression
/// (for example comma-separated lists, `expr AS alias`, or clipped fragments).
fn redact_fragment_lexical(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut expect_table = false;
    while i < bytes.len() {
        let b = bytes[i];
        // Backtick-quoted identifier
        if b == b'`' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let inner = &text[start + 1..i.min(bytes.len())];
            if i < bytes.len() {
                i += 1;
            }
            if expect_table || inner.contains('.') {
                out.push_str("redacted_table");
            } else {
                out.push('`');
                out.push_str(inner);
                out.push('`');
            }
            expect_table = false;
            continue;
        }
        // Raw/bytes prefixed string literals (r'...', b'...', rb'...', br'...')
        if matches!(b, b'r' | b'R' | b'b' | b'B') {
            let prev_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            if prev_ok {
                let mut j = i + 1;
                if j < bytes.len()
                    && matches!(bytes[j], b'r' | b'R' | b'b' | b'B')
                    && !bytes[j].eq_ignore_ascii_case(&b)
                {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'\'' | b'"') {
                    let quote = bytes[j];
                    let triple =
                        j + 2 < bytes.len() && bytes[j + 1] == quote && bytes[j + 2] == quote;
                    let is_raw = text[i..j].bytes().any(|c| c == b'r' || c == b'R');
                    i = j + if triple { 3 } else { 1 };
                    while i < bytes.len() {
                        if !is_raw && bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if triple {
                            if i + 2 < bytes.len()
                                && bytes[i] == quote
                                && bytes[i + 1] == quote
                                && bytes[i + 2] == quote
                            {
                                i += 3;
                                break;
                            }
                        } else if bytes[i] == quote {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    out.push('?');
                    expect_table = false;
                    continue;
                }
            }
        }
        // Quoted string literal (single or double quotes, including triple quotes)
        if b == b'\'' || b == b'"' {
            let quote = b;
            let triple = i + 2 < bytes.len() && bytes[i + 1] == quote && bytes[i + 2] == quote;
            i += if triple { 3 } else { 1 };
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if triple {
                    if i + 2 < bytes.len()
                        && bytes[i] == quote
                        && bytes[i + 1] == quote
                        && bytes[i + 2] == quote
                    {
                        i += 3;
                        break;
                    }
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push('?');
            expect_table = false;
            continue;
        }
        // Numeric literal
        if b.is_ascii_digit() && (i == 0 || !is_ident_char(bytes[i - 1])) {
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || bytes[i] == b'.'
                    || bytes[i] == b'_'
                    || (matches!(bytes[i], b'e' | b'E')
                        && i + 1 < bytes.len()
                        && (bytes[i + 1].is_ascii_digit() || matches!(bytes[i + 1], b'+' | b'-'))))
            {
                if matches!(bytes[i], b'e' | b'E')
                    && i + 1 < bytes.len()
                    && matches!(bytes[i + 1], b'+' | b'-')
                {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push('?');
            expect_table = false;
            continue;
        }
        // Word or unbackticked dotted table identifier
        if is_ident_char(b) {
            let start = i;
            while i < bytes.len()
                && (is_ident_char(bytes[i]) || bytes[i] == b'.' || bytes[i] == b'-')
            {
                if bytes[i] == b'-' && !expect_table {
                    break;
                }
                i += 1;
            }
            let word = &text[start..i];
            let upper = word.to_ascii_uppercase();
            if expect_table && !matches!(upper.as_str(), "UNNEST" | "LATERAL" | "TABLE") {
                out.push_str("redacted_table");
                expect_table = false;
                continue;
            }
            if matches!(upper.as_str(), "FROM" | "JOIN") {
                out.push_str(word);
                expect_table = true;
                continue;
            }
            out.push_str(word);
            expect_table = false;
            continue;
        }
        if !b.is_ascii_whitespace() {
            expect_table = false;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_fragment(fragment: &str, scope: &str) -> String {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_join_or_from_scope(scope) {
        return redact_table_fragment(trimmed);
    }
    let (body, clipped) = strip_trailing_ellipsis(trimmed);
    let body_trimmed = body.trim();
    if is_dotted_ident(body_trimmed) && body_trimmed.split('.').count() >= 3 {
        let suffix = if clipped { "..." } else { "" };
        return format!("redacted_table{suffix}");
    }
    let redacted = if let Ok(expr) = kumosql_sql::parse_expr(body_trimmed) {
        redact_predicate(&expr)
    } else if let Some((expr_part, alias_part)) = body_trimmed.rsplit_once(" AS ") {
        if let Ok(expr) = kumosql_sql::parse_expr(expr_part.trim()) {
            format!("{} AS {}", redact_predicate(&expr), alias_part.trim())
        } else {
            redact_fragment_lexical(body)
        }
    } else {
        redact_fragment_lexical(body)
    };
    if clipped {
        format!("{redacted}...")
    } else {
        redacted
    }
}

/// Redact table identifiers and literals in `unknown_reason.location` fragments so
/// change-report JSON, Markdown, and SARIF outputs do not echo private SQL values.
pub(super) fn redact_unknown_reason(reason: &mut VerdictReason) {
    let scope = reason.location.scope.clone();
    if let Some(left) = reason.location.left_fragment.as_deref() {
        reason.location.left_fragment = Some(redact_fragment(left, &scope));
    }
    if let Some(right) = reason.location.right_fragment.as_deref() {
        reason.location.right_fragment = Some(redact_fragment(right, &scope));
    }
}

#[derive(Debug, PartialEq)]
enum ConstVal<'a> {
    Int(i128),
    Float(f64),
    Str(&'a str),
    Bool(bool),
}

fn const_val(expr: &Expr) -> Option<ConstVal<'_>> {
    match expr {
        Expr::Nested(inner) => const_val(inner),
        Expr::Literal(Literal::Bool(b)) => Some(ConstVal::Bool(*b)),
        Expr::Literal(Literal::Int(s)) => s.parse::<i128>().ok().map(ConstVal::Int),
        Expr::Literal(Literal::Float(s)) => s
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(ConstVal::Float),
        Expr::Literal(Literal::String(s)) => Some(ConstVal::Str(&s.value)),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match const_val(expr)? {
            ConstVal::Int(n) => n.checked_neg().map(ConstVal::Int),
            ConstVal::Float(f) => Some(ConstVal::Float(-f)),
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => match const_val(expr)? {
            ConstVal::Int(n) => Some(ConstVal::Int(n)),
            ConstVal::Float(f) => Some(ConstVal::Float(f)),
            _ => None,
        },
        _ => None,
    }
}

fn cmp_const(op: BinaryOperator, left: &ConstVal<'_>, right: &ConstVal<'_>) -> Option<bool> {
    use std::cmp::Ordering;
    let ord = match (left, right) {
        (ConstVal::Int(a), ConstVal::Int(b)) => a.cmp(b),
        (ConstVal::Float(a), ConstVal::Float(b)) => a.partial_cmp(b)?,
        (ConstVal::Int(a), ConstVal::Float(b)) => (*a as f64).partial_cmp(b)?,
        (ConstVal::Float(a), ConstVal::Int(b)) => a.partial_cmp(&(*b as f64))?,
        (ConstVal::Str(a), ConstVal::Str(b)) => a.cmp(b),
        (ConstVal::Bool(a), ConstVal::Bool(b)) => a.cmp(b),
        _ => return None,
    };
    Some(match op {
        BinaryOperator::Eq => ord == Ordering::Equal,
        BinaryOperator::NotEq => ord != Ordering::Equal,
        BinaryOperator::Lt => ord == Ordering::Less,
        BinaryOperator::LtEq => ord != Ordering::Greater,
        BinaryOperator::Gt => ord == Ordering::Greater,
        BinaryOperator::GtEq => ord != Ordering::Less,
        _ => return None,
    })
}

fn const_bool(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Nested(inner) => const_bool(inner),
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => const_bool(expr).map(|b| !b),
        Expr::BinaryOp {
            op: BinaryOperator::And,
            left,
            right,
        } => match (const_bool(left), const_bool(right)) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        },
        Expr::BinaryOp {
            op: BinaryOperator::Or,
            left,
            right,
        } => match (const_bool(left), const_bool(right)) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        Expr::BinaryOp {
            op:
                op @ (BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq),
            left,
            right,
        } => cmp_const(*op, &const_val(left)?, &const_val(right)?),
        _ => None,
    }
}

fn collect<'a>(query: &'a Query, prefix: &str, out: &mut Vec<(String, &'a Select)>) {
    for cte in query.with.iter().flat_map(|w| &w.ctes) {
        collect(&cte.query, &format!("CTE {}", cte.name.value), out);
    }
    fn body<'a>(set: &'a SetExpr, found: &mut Vec<&'a Select>, nested: &mut Vec<&'a Query>) {
        match set {
            SetExpr::Select(select) => found.push(select),
            SetExpr::Query(query) => nested.push(query),
            SetExpr::SetOperation { left, right, .. } => {
                body(left, found, nested);
                body(right, found, nested);
            }
            SetExpr::From(_) => {}
        }
    }
    let (mut found, mut nested) = (Vec::new(), Vec::new());
    body(&query.body, &mut found, &mut nested);
    let many = found.len() > 1;
    for (n, select) in found.into_iter().enumerate() {
        let label = if many {
            format!("{prefix} (select {})", n + 1)
        } else {
            prefix.to_string()
        };
        out.push((label, select));
    }
    for query in nested {
        collect(query, prefix, out);
    }
}

fn item_name(item: &SelectItem) -> String {
    match item {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => alias.value.to_lowercase(),
        SelectItem::Expr {
            expr: Expr::Identifier(id),
            ..
        } => id.value.to_lowercase(),
        SelectItem::Expr {
            expr: Expr::CompoundIdentifier(parts),
            ..
        } => parts
            .last()
            .map(|p| p.value.to_lowercase())
            .unwrap_or_default(),
        _ => query_to_sql(&Query::from_select(Select::new(vec![item.clone()]))),
    }
}

fn item_sql(item: &SelectItem) -> String {
    query_to_sql(&Query::from_select(Select::new(vec![item.clone()])))
}

/// Compare the resolved queries of two models clause by clause. `None` when either does not
/// parse as one query.
pub(super) fn query_diff(old: &Model, new: &Model) -> Option<QueryDiff> {
    let (a, b) = (
        kumosql_sql::parse_query(&old.sql).ok()?,
        kumosql_sql::parse_query(&new.sql).ok()?,
    );
    let (mut left, mut right) = (Vec::new(), Vec::new());
    collect(&a, "main query", &mut left);
    collect(&b, "main query", &mut right);
    let mut diff = QueryDiff::default();
    for (label, before) in &left {
        let Some((_, after)) = right.iter().find(|(l, _)| l == label) else {
            continue;
        };
        let before_false = before
            .where_clause
            .as_ref()
            .is_some_and(|e| const_bool(e) == Some(false));
        let after_false = after
            .where_clause
            .as_ref()
            .is_some_and(|e| const_bool(e) == Some(false));
        if before_false != after_false {
            diff.constant_false_filter = true;
        }
        let clauses: [(&str, &Option<Expr>, &Option<Expr>); 3] = [
            ("where", &before.where_clause, &after.where_clause),
            ("having", &before.having, &after.having),
            ("qualify", &before.qualify, &after.qualify),
        ];
        for (clause, x, y) in clauses {
            if x == y {
                continue;
            }
            let text = |e: &Option<Expr>| e.as_ref().map(redact_predicate);
            diff.predicates.push(json!({
                "in": label, "clause": clause, "before": text(x), "after": text(y),
            }));
        }
    }
    if let (Some((_, before)), Some((_, after))) = (
        left.iter().find(|(l, _)| l.starts_with("main query")),
        right.iter().find(|(l, _)| l.starts_with("main query")),
    ) {
        let names = |s: &Select| s.projection.iter().map(item_name).collect::<Vec<_>>();
        let (old_names, new_names) = (names(before), names(after));
        for (name, item) in old_names.iter().zip(&before.projection) {
            if let Some(position) = new_names.iter().position(|n| n == name) {
                if item_sql(item) != item_sql(&after.projection[position])
                    && !diff.columns.contains(name)
                {
                    diff.columns.push(name.clone());
                }
            }
        }
    }
    diff.columns.sort();
    Some(diff)
}

/// What the classifier reads.
pub(super) struct Facts<'a> {
    /// The config-only change, from [`config_only`].
    pub config: Option<Vec<&'static str>>,
    pub delta: &'a Map<String, Value>,
    pub definition: &'a [&'a str],
    /// The final verification object of the change.
    pub verification: &'a Value,
    pub proof: Option<&'a ProofSummary>,
    pub surface: Option<&'a DifferenceSurface>,
    pub diff: Option<&'a QueryDiff>,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn fallback_reason(verification: &Value) -> VerdictReason {
    VerdictReason::new(
        UnknownReasonCode::MissingRule,
        format!(
            "change class: verification is {}",
            verification["label"].as_str().unwrap_or("unknown")
        ),
        Resolution {
            kind: ResolutionKind::ProverRule,
            detail: "no evidence either way: a rule for this kind of change, or a check on data, would settle it".into(),
            rule_family: None,
        },
    )
}

/// The class of one modified model and the evidence for it: `(class, evidence)`.
pub(super) fn classify(f: &Facts<'_>) -> (&'static str, Value) {
    if let Some(changed) = &f.config {
        return (
            "config_only",
            json!({
                "reason": format!("only configuration changed: {}; the query is identical after normalization", changed.join(", ")),
                "changed": changed,
                "sql": "identical_after_normalization",
                "prover_run": false,
            }),
        );
    }
    let behavioral: Vec<&str> = f
        .definition
        .iter()
        .copied()
        .filter(|d| !CONFIG_PARTS.contains(d) && !ORDERING_PARTS.contains(d))
        .collect();
    let columns_moved = ["columns_added", "columns_removed"].iter().any(|k| {
        f.delta
            .get(*k)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    }) || f.delta.get("columns_reordered") == Some(&json!(true));
    let refuted = f.proof.is_some_and(|p| p.refuted);
    let surface = f.surface.filter(|s| s.verified && s.exact);
    let constant_false =
        f.verification["label"] != "proven" && f.diff.is_some_and(|d| d.constant_false_filter);
    let mut bases: Vec<&str> = Vec::new();
    if !behavioral.is_empty() {
        bases.push("execution_settings");
    }
    if columns_moved {
        bases.push("output_columns");
    }
    if refuted {
        bases.push("counterexample");
    }
    if surface.is_some() {
        bases.push("difference_surface");
    }
    if constant_false {
        bases.push("constant_false_predicate");
    }
    let predicates = f.diff.map(|d| d.predicates.clone()).unwrap_or_default();
    if !bases.is_empty() {
        let mut evidence = Map::new();
        evidence.insert(
            "reason".into(),
            json!(format!("a difference is established: {}", bases.join(", "))),
        );
        evidence.insert("bases".into(), json!(bases));
        evidence.insert("prover_run".into(), json!(f.proof.is_some()));
        if !behavioral.is_empty() {
            evidence.insert("definition_changed".into(), json!(behavioral));
        }
        let mut columns: Vec<String> = Vec::new();
        for key in ["columns_added", "columns_removed"] {
            columns.extend(strings(f.delta.get(key)));
        }
        columns.extend(f.diff.map(|d| d.columns.clone()).unwrap_or_default());
        columns.sort();
        columns.dedup();
        if !columns.is_empty() {
            evidence.insert("affected_columns".into(), json!(columns));
        }
        if !predicates.is_empty() {
            evidence.insert("predicate_changes".into(), json!(predicates));
        }
        if let Some(surface) = surface {
            evidence.insert(
                "difference_surface".into(),
                json!({
                    "predicate_sql": surface.predicate_sql, "tables": surface.tables,
                    "exact": surface.exact, "description": surface.description,
                }),
            );
            evidence.insert("affected_rows".into(), json!(surface.description));
        } else if !predicates.is_empty() {
            evidence.insert(
                "affected_rows".into(),
                json!("the rows a changed WHERE, HAVING or QUALIFY clause keeps"),
            );
        }
        return ("behavior_change", Value::Object(evidence));
    }
    if f.verification["label"] == "proven" {
        if let Some(proof) = f.proof.filter(|p| p.admitted && !p.refuted) {
            return (
                "refactor",
                json!({
                    "reason": "the query changed and was proved equivalent; the proof was admitted",
                    "prover_run": true,
                    "admitted": true,
                    "proof_methods": proof.methods,
                    "assumption_categories": proof.categories,
                    "assumptions": proof.assumptions,
                }),
            );
        }
    }
    let reason = serde_json::from_value::<VerdictReason>(f.verification["unknown_reason"].clone())
        .unwrap_or_else(|_| fallback_reason(f.verification));
    let mut evidence = Map::new();
    evidence.insert(
        "reason".into(),
        json!("nothing establishes either that the behavior is kept or that it changed"),
    );
    evidence.insert("prover_run".into(), json!(f.proof.is_some()));
    evidence.insert("unknown_reason".into(), json!(reason));
    if !predicates.is_empty() {
        evidence.insert("predicate_changes".into(), json!(predicates));
    }
    ("unclassified", Value::Object(evidence))
}
