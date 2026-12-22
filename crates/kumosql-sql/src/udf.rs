//! Scalar SQL user-defined functions: collect their definitions and model their calls.
//!
//! A BigQuery SQL UDF (`CREATE [TEMP] FUNCTION f(x STRING) AS (CASE UPPER(x) ... END)`) is a named
//! expression. [`UdfRegistry`] holds definitions read from SQL text ([`UdfRegistry::add_sql`]) or
//! built by the caller ([`UdfRegistry::add`]). [`inline_query`] replaces each call of a registered
//! function in a query with the function's body, its parameters replaced by the call's arguments,
//! so later analysis (column lineage, expressions) sees what the call computes. Nothing is
//! executed and nothing leaves the process.
//!
//! A call is replaced only when the substitution means the same as the call:
//!
//! * the function is a scalar SQL function with an expression body (`LANGUAGE js`, remote and
//!   aggregate functions are left alone);
//! * the body reads no table (no subquery: a subquery could capture a column of the argument);
//! * the call passes one plain value per parameter (no `*`, `TABLE`, named arguments, `DISTINCT`,
//!   `OVER` or other aggregate modifiers);
//! * an argument used more than once in the body is safe to repeat (no subquery, `RAND()`,
//!   `GENERATE_UUID()` or call of a function that is not deterministic);
//! * no parameter is hidden by a lambda parameter, a `WITH(...)` binding or a date part of the
//!   same name in the body;
//! * the function's name resolves to exactly one definition, and the function does not call
//!   itself (directly or through others). Nesting stops at [`MAX_DEPTH`] functions.
//!
//! A typed parameter whose type accepts implicit coercion (`NUMERIC`, `BIGNUMERIC`, `FLOAT64`,
//! `DATETIME`, `TIMESTAMP`, arrays, structs and ranges) receives its argument through a `CAST`, as
//! does any parameter given a literal or query parameter; a declared `RETURNS` type of that kind
//! is applied to the body the same way. `ANY TYPE` parameters take the argument as written.
//!
//! Every call that is not replaced is listed in [`UdfExpansion::gaps`] with a [`UdfGapReason`],
//! and stays in the query as written, so its arguments still count as what it reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use regex::Regex;
use std::sync::OnceLock;

use crate::ast::{
    walk_expr, walk_expr_mut, walk_query_exprs_mut, CreateFunction, DataType, Expr, FunctionArg,
    FunctionBody, Ident, ParamType, Query, Statement, Visitor,
};
use crate::catalog::{volatility, Volatility};
use crate::scripts::{script_tree, NodeKind, ScriptNode};

/// How many functions deep a call is expanded (a function calling a function ...).
pub const MAX_DEPTH: usize = 16;

/// Functions whose date-part argument is a bare word, by the position of that argument.
const DATE_PART_FUNCTIONS: &[&str] = &[
    "DATE_TRUNC",
    "DATETIME_TRUNC",
    "TIMESTAMP_TRUNC",
    "TIME_TRUNC",
    "DATE_DIFF",
    "DATETIME_DIFF",
    "TIMESTAMP_DIFF",
    "TIME_DIFF",
    "LAST_DAY",
    "DATE_BUCKET",
    "DATETIME_BUCKET",
    "TIMESTAMP_BUCKET",
];

// ------------------------------------------------------------------------ registry

/// Scalar function definitions by lower-cased dotted name (backticks removed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UdfRegistry {
    by_name: BTreeMap<String, Vec<CreateFunction>>,
}

impl UdfRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one definition. A second, different definition of the same name makes calls of that
    /// name ambiguous ([`UdfGapReason::Ambiguous`]); an identical one is ignored.
    pub fn add(&mut self, definition: CreateFunction) {
        let key = definition.name.dotted().to_lowercase();
        if key.is_empty() {
            return;
        }
        let entry = self.by_name.entry(key).or_default();
        if !entry.contains(&definition) {
            entry.push(definition);
        }
    }

    /// Add every `CREATE [TEMP] FUNCTION` statement of a SQL text or script (statements inside
    /// procedure bodies are skipped). With `temporary` false, temporary functions are skipped:
    /// they belong to the script that defines them. Returns how many definitions were read.
    pub fn add_sql(&mut self, text: &str, temporary: bool) -> usize {
        let mut added = 0;
        for definition in function_definitions(text) {
            if definition.temporary && !temporary {
                continue;
            }
            self.add(definition);
            added += 1;
        }
        added
    }

    /// Add every definition of `other`.
    pub fn extend(&mut self, other: &UdfRegistry) {
        for definitions in other.by_name.values() {
            for definition in definitions {
                self.add(definition.clone());
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// The registered names (lower-cased, dotted).
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }

    /// The definitions a call of `name` (its parts as written) may mean: the exact name, else every
    /// name that ends with it or that it ends with (`ds.f` and `p.ds.f`). A one-part name only
    /// matches exactly.
    fn lookup(&self, parts: &[String]) -> Vec<(&str, &CreateFunction)> {
        let key = parts.join(".").to_lowercase();
        if let Some((name, definitions)) = self.by_name.get_key_value(&key) {
            return definitions.iter().map(|d| (name.as_str(), d)).collect();
        }
        if parts.len() < 2 {
            return Vec::new();
        }
        let dotted_suffix = |long: &str, short: &str| {
            long.len() > short.len()
                && long.ends_with(short)
                && long.as_bytes()[long.len() - short.len() - 1] == b'.'
        };
        self.by_name
            .iter()
            .filter(|(name, _)| name.contains('.'))
            .filter(|(name, _)| dotted_suffix(name, &key) || dotted_suffix(&key, name))
            .flat_map(|(name, definitions)| definitions.iter().map(move |d| (name.as_str(), d)))
            .collect()
    }

    /// The SQL bodies with a subquery that a call of `name` ([`UdfGap::function`]) may run, each
    /// as the query `SELECT <body>`: those of its definitions and of the functions they call.
    pub fn subqueries_of(&self, name: &str) -> Vec<String> {
        #[derive(Default)]
        struct Calls(Vec<Vec<String>>);
        impl Visitor for Calls {
            fn visit_expr(&mut self, expr: &Expr) {
                if let Expr::Function(call) = expr {
                    self.0.push(call.name.parts());
                }
            }
        }
        let mut calls = Calls(vec![name.split('.').map(str::to_string).collect()]);
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut out = Vec::new();
        while let Some(parts) = calls.0.pop() {
            let found = self.lookup(&parts);
            let new: BTreeSet<&str> = found
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| !seen.contains(name))
                .collect();
            for (name, definition) in found {
                let FunctionBody::Expr(body) = &definition.body else {
                    continue;
                };
                if is_js(definition) || !new.contains(name) {
                    continue;
                }
                if body.has_subquery() {
                    out.push(format!("SELECT {}", crate::printer::expr_to_sql(body)));
                }
                walk_expr(body, &mut calls);
            }
            seen.extend(new);
        }
        out
    }

    /// Whether some definition the call may mean is not a deterministic SQL expression.
    fn maybe_volatile(&self, parts: &[String]) -> bool {
        self.lookup(parts).into_iter().any(|(_, d)| {
            d.determinism == Some(false) || !matches!(d.body, FunctionBody::Expr(_)) || is_js(d)
        })
    }
}

fn function_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bFUNCTION\b").expect("valid regex"))
}

/// Every scalar `CREATE FUNCTION` statement of a script, in order (procedure bodies skipped).
pub fn function_definitions(text: &str) -> Vec<CreateFunction> {
    if !function_re().is_match(text) {
        return Vec::new();
    }
    fn walk(nodes: &[ScriptNode], out: &mut Vec<CreateFunction>) {
        for node in nodes {
            match node.kind {
                NodeKind::Procedure => {}
                NodeKind::Stmt => {
                    if !function_re().is_match(&node.header) {
                        continue;
                    }
                    if let Ok(statements) = crate::parser::parse_statements(&node.header) {
                        for statement in statements {
                            if let Statement::CreateFunction(def) = statement {
                                out.push(*def);
                            }
                        }
                    }
                }
                _ => {
                    for branch in &node.branches {
                        walk(branch, out);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(&script_tree(text), &mut out);
    out
}

// ------------------------------------------------------------------------ results

/// Why a call of a registered function was left as written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UdfGapReason {
    /// The function's body is not SQL (`LANGUAGE js`, `LANGUAGE python`, ...), or it has none.
    NotSql,
    /// A remote function (`REMOTE WITH CONNECTION`).
    Remote,
    /// A user-defined aggregate function.
    Aggregate,
    /// A table-valued parameter (`TABLE<...>`, `ANY TABLE`).
    TableParameter,
    /// The body contains a subquery, so it reads tables.
    ReadsTables,
    /// The call is not a plain list of values (`*`, `TABLE t`, named arguments, `DISTINCT`, `OVER`,
    /// `ORDER BY`, `LIMIT` or `HAVING` inside the call).
    CallForm,
    /// The number of arguments differs from the number of parameters.
    ArgumentCount { expected: usize, found: usize },
    /// An argument the body uses more than once could give a different value each time.
    RepeatedArgument { parameter: String },
    /// A parameter name is also a lambda parameter, a `WITH(...)` binding or a date part in the body.
    ShadowedParameter { parameter: String },
    /// The name matches more than one definition.
    Ambiguous,
    /// The function calls itself, directly or through other functions.
    Recursive,
    /// More than [`MAX_DEPTH`] functions deep.
    DepthLimit,
}

impl UdfGapReason {
    /// A stable snake_case code.
    pub fn code(&self) -> &'static str {
        match self {
            UdfGapReason::NotSql => "not_sql",
            UdfGapReason::Remote => "remote",
            UdfGapReason::Aggregate => "aggregate",
            UdfGapReason::TableParameter => "table_parameter",
            UdfGapReason::ReadsTables => "reads_tables",
            UdfGapReason::CallForm => "call_form",
            UdfGapReason::ArgumentCount { .. } => "argument_count",
            UdfGapReason::RepeatedArgument { .. } => "repeated_argument",
            UdfGapReason::ShadowedParameter { .. } => "shadowed_parameter",
            UdfGapReason::Ambiguous => "ambiguous",
            UdfGapReason::Recursive => "recursive",
            UdfGapReason::DepthLimit => "depth_limit",
        }
    }
}

impl fmt::Display for UdfGapReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UdfGapReason::NotSql => f.write_str("its body is not a SQL expression"),
            UdfGapReason::Remote => f.write_str("it is a remote function"),
            UdfGapReason::Aggregate => f.write_str("it is an aggregate function"),
            UdfGapReason::TableParameter => f.write_str("it takes a table parameter"),
            UdfGapReason::ReadsTables => f.write_str("its body reads tables through a subquery"),
            UdfGapReason::CallForm => {
                f.write_str("the call passes something other than one value per parameter")
            }
            UdfGapReason::ArgumentCount { expected, found } => write!(
                f,
                "the call passes {found} argument(s) to {expected} parameter(s)"
            ),
            UdfGapReason::RepeatedArgument { parameter } => write!(
                f,
                "the body uses `{parameter}` more than once and its argument may change between uses"
            ),
            UdfGapReason::ShadowedParameter { parameter } => write!(
                f,
                "the body uses `{parameter}` as another name too (a lambda, WITH binding or date part)"
            ),
            UdfGapReason::Ambiguous => f.write_str("its name matches more than one definition"),
            UdfGapReason::Recursive => f.write_str("it calls itself"),
            UdfGapReason::DepthLimit => {
                write!(f, "it is nested more than {MAX_DEPTH} functions deep")
            }
        }
    }
}

/// A call of a registered function that was left as written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UdfGap {
    /// The function's name as registered (lower-cased, dotted); the call's name for
    /// [`UdfGapReason::Ambiguous`].
    pub function: String,
    pub reason: UdfGapReason,
}

/// What [`inline_query`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UdfExpansion {
    /// Each function whose calls were replaced, with how many calls (nested calls included).
    pub modeled: BTreeMap<String, usize>,
    /// Calls left as written, once per function and reason.
    pub gaps: BTreeSet<UdfGap>,
}

impl UdfExpansion {
    /// Nothing was replaced and nothing was left out.
    pub fn is_empty(&self) -> bool {
        self.modeled.is_empty() && self.gaps.is_empty()
    }

    /// Add what another expansion did.
    pub fn merge(&mut self, other: UdfExpansion) {
        for (name, count) in other.modeled {
            *self.modeled.entry(name).or_default() += count;
        }
        self.gaps.extend(other.gaps);
    }
}

// ------------------------------------------------------------------------ inlining

/// Replace every call of a registered scalar SQL function in `query` (subqueries and CTEs
/// included) with its body (see the module text).
pub fn inline_query(query: &mut Query, registry: &UdfRegistry) -> UdfExpansion {
    let mut out = UdfExpansion::default();
    if registry.is_empty() {
        return out;
    }
    let mut stack = Vec::new();
    walk_query_exprs_mut(query, &mut |e| {
        inline_at(e, registry, &mut stack, &mut out);
    });
    out
}

/// [`inline_query`] for one expression.
pub fn inline_expr(expr: &mut Expr, registry: &UdfRegistry) -> UdfExpansion {
    let mut out = UdfExpansion::default();
    if registry.is_empty() {
        return out;
    }
    let mut stack = Vec::new();
    expand(expr, registry, &mut stack, &mut out);
    out
}

fn expand(
    expr: &mut Expr,
    registry: &UdfRegistry,
    stack: &mut Vec<String>,
    out: &mut UdfExpansion,
) {
    walk_expr_mut(expr, true, &mut |e| inline_at(e, registry, stack, out));
}

fn inline_at(
    e: &mut Expr,
    registry: &UdfRegistry,
    stack: &mut Vec<String>,
    out: &mut UdfExpansion,
) {
    let Expr::Function(call) = e else {
        return;
    };
    let parts = call.name.parts();
    let found = registry.lookup(&parts);
    let (name, definition) = match found.as_slice() {
        [] => return,
        [one] => (one.0.to_string(), one.1),
        many => {
            let names: BTreeSet<&str> = many.iter().map(|(n, _)| *n).collect();
            let function = if names.len() == 1 {
                names.into_iter().next().unwrap_or_default().to_string()
            } else {
                parts.join(".").to_lowercase()
            };
            out.gaps.insert(UdfGap {
                function,
                reason: UdfGapReason::Ambiguous,
            });
            return;
        }
    };
    match replacement(call, &name, definition, registry, stack, out) {
        Ok(body) => {
            *out.modeled.entry(name).or_default() += 1;
            *e = body;
        }
        Err(reason) => {
            out.gaps.insert(UdfGap {
                function: name,
                reason,
            });
        }
    }
}

fn is_js(definition: &CreateFunction) -> bool {
    definition
        .language
        .as_ref()
        .is_some_and(|l| !l.value.eq_ignore_ascii_case("sql"))
}

fn replacement(
    call: &crate::ast::Function,
    name: &str,
    definition: &CreateFunction,
    registry: &UdfRegistry,
    stack: &mut Vec<String>,
    out: &mut UdfExpansion,
) -> Result<Expr, UdfGapReason> {
    if definition.aggregate {
        return Err(UdfGapReason::Aggregate);
    }
    let body = match &definition.body {
        FunctionBody::Remote(_) => return Err(UdfGapReason::Remote),
        FunctionBody::Expr(_) if is_js(definition) => return Err(UdfGapReason::NotSql),
        FunctionBody::Expr(body) => body,
        FunctionBody::Code(_) | FunctionBody::None => return Err(UdfGapReason::NotSql),
    };
    if definition
        .params
        .iter()
        .any(|p| matches!(p.param_type, ParamType::Table(_) | ParamType::AnyTable))
    {
        return Err(UdfGapReason::TableParameter);
    }
    if body.has_subquery() {
        return Err(UdfGapReason::ReadsTables);
    }
    if call.distinct
        || call.null_treatment.is_some()
        || call.having.is_some()
        || !call.order_by.is_empty()
        || call.limit.is_some()
        || call.over.is_some()
        || call.no_parens
    {
        return Err(UdfGapReason::CallForm);
    }
    let mut args: Vec<&Expr> = Vec::with_capacity(call.args.len());
    for arg in &call.args {
        match arg {
            FunctionArg::Expr(Expr::NamedArg { .. }) => return Err(UdfGapReason::CallForm),
            FunctionArg::Expr(e) => args.push(e),
            _ => return Err(UdfGapReason::CallForm),
        }
    }
    if args.len() != definition.params.len() {
        return Err(UdfGapReason::ArgumentCount {
            expected: definition.params.len(),
            found: args.len(),
        });
    }
    if stack.iter().any(|s| s == name) || calls_itself(name, registry) {
        return Err(UdfGapReason::Recursive);
    }
    if stack.len() >= MAX_DEPTH {
        return Err(UdfGapReason::DepthLimit);
    }

    let params: Vec<String> = definition
        .params
        .iter()
        .map(|p| p.name.value.to_lowercase())
        .collect();
    let hidden = hidden_names(body);
    if let Some(p) = definition
        .params
        .iter()
        .find(|p| hidden.contains(&p.name.value.to_lowercase()))
    {
        return Err(UdfGapReason::ShadowedParameter {
            parameter: p.name.value.clone(),
        });
    }
    let uses = parameter_uses(body, &params);
    for (index, param) in definition.params.iter().enumerate() {
        if uses[index] > 1 && !repeatable(args[index], registry) {
            return Err(UdfGapReason::RepeatedArgument {
                parameter: param.name.value.clone(),
            });
        }
    }

    // The body with calls of other functions modeled first, then the arguments put in.
    let mut body = body.clone();
    stack.push(name.to_string());
    expand(&mut body, registry, stack, out);
    stack.pop();

    let values: Vec<Expr> = definition
        .params
        .iter()
        .zip(&args)
        .map(|(param, arg)| match &param.param_type {
            ParamType::Type(data_type) if needs_cast(data_type) || is_constant(arg) => {
                cast(arg, data_type)
            }
            _ => (*arg).clone(),
        })
        .collect();
    walk_expr_mut(&mut body, false, &mut |e| substitute(e, &params, &values));
    if let Some(returns) = &definition.returns {
        if needs_cast(returns) || is_constant(&body) {
            body = cast(&body, returns);
        }
    }
    Ok(body)
}

/// Whether `name` reaches a call of itself through the bodies of the functions it calls.
fn calls_itself(name: &str, registry: &UdfRegistry) -> bool {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut pending: Vec<String> = vec![name.to_string()];
    while let Some(current) = pending.pop() {
        let Some(definitions) = registry.by_name.get(&current) else {
            continue;
        };
        for definition in definitions {
            let FunctionBody::Expr(body) = &definition.body else {
                continue;
            };
            let mut called: Vec<String> = Vec::new();
            walk_shared(body, &mut |e| {
                if let Expr::Function(function) = e {
                    for (callee, _) in registry.lookup(&function.name.parts()) {
                        called.push(callee.to_string());
                    }
                }
            });
            for callee in called {
                if callee == name {
                    return true;
                }
                if seen.insert(callee.clone()) {
                    pending.push(callee);
                }
            }
        }
    }
    false
}

fn cast(expr: &Expr, data_type: &DataType) -> Expr {
    if let Expr::Cast {
        data_type: existing,
        safe: false,
        format: None,
        time_zone: None,
        ..
    } = expr
    {
        if existing == data_type {
            return expr.clone();
        }
    }
    Expr::Cast {
        expr: Box::new(expr.clone()),
        data_type: data_type.clone(),
        safe: false,
        format: None,
        time_zone: None,
    }
}

/// Whether a value of another type can be coerced to `data_type` without an explicit cast, so the
/// substitution must spell the conversion out.
fn needs_cast(data_type: &DataType) -> bool {
    match data_type {
        DataType::Int64
        | DataType::Bool
        | DataType::String(_)
        | DataType::Bytes(_)
        | DataType::Date
        | DataType::Time
        | DataType::Interval
        | DataType::Json
        | DataType::Geography => false,
        DataType::Numeric(_)
        | DataType::BigNumeric(_)
        | DataType::Float64
        | DataType::Datetime
        | DataType::Timestamp
        | DataType::Array(_)
        | DataType::Struct(_)
        | DataType::Range(_)
        | DataType::Other(_) => true,
    }
}

/// A literal or query parameter: its type is decided by where it is used.
fn is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) => true,
        Expr::Nested(inner) => is_constant(inner),
        Expr::UnaryOp { expr, .. } => is_constant(expr),
        _ => false,
    }
}

fn substitute(e: &mut Expr, params: &[String], values: &[Expr]) {
    let position = |ident: &Ident| params.iter().position(|p| *p == ident.value.to_lowercase());
    match e {
        Expr::Identifier(ident) => {
            if let Some(i) = position(ident) {
                *e = values[i].clone();
            }
        }
        Expr::CompoundIdentifier(parts) if !parts.is_empty() => {
            let Some(i) = position(&parts[0]) else {
                return;
            };
            let rest: Vec<Ident> = parts[1..].to_vec();
            *e = match &values[i] {
                Expr::Identifier(base) => {
                    Expr::CompoundIdentifier(std::iter::once(base.clone()).chain(rest).collect())
                }
                Expr::CompoundIdentifier(base) => {
                    Expr::CompoundIdentifier(base.iter().cloned().chain(rest).collect())
                }
                other => rest
                    .into_iter()
                    .fold(other.clone(), |inner, field| Expr::FieldAccess {
                        expr: Box::new(inner),
                        field,
                    }),
            };
        }
        _ => {}
    }
}

/// How often each parameter is referenced in `body`.
fn parameter_uses(body: &Expr, params: &[String]) -> Vec<usize> {
    let mut uses = vec![0usize; params.len()];
    let mut count = |ident: &Ident| {
        if let Some(i) = params.iter().position(|p| *p == ident.value.to_lowercase()) {
            uses[i] += 1;
        }
    };
    walk_shared(body, &mut |e| match e {
        Expr::Identifier(ident) => count(ident),
        Expr::CompoundIdentifier(parts) => {
            if let Some(first) = parts.first() {
                count(first);
            }
        }
        _ => {}
    });
    uses
}

/// Lower-cased names the body binds or uses as something other than a value: lambda parameters,
/// `WITH(...)` bindings, and bare date parts.
fn hidden_names(body: &Expr) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    walk_shared(body, &mut |e| match e {
        Expr::Lambda { params, .. } => {
            names.extend(params.iter().map(|p| p.value.to_lowercase()));
        }
        Expr::ScalarWith { bindings, .. } => {
            names.extend(bindings.iter().map(|(n, _)| n.value.to_lowercase()));
        }
        Expr::Extract { part, .. } => {
            if let Expr::Identifier(ident) = part.as_ref() {
                names.insert(ident.value.to_lowercase());
            }
        }
        Expr::Function(function) => {
            let upper = function.upper_name();
            let upper = upper.strip_prefix("SAFE.").unwrap_or(&upper);
            if DATE_PART_FUNCTIONS.contains(&upper) {
                for arg in function.args.iter().skip(1) {
                    if let FunctionArg::Expr(Expr::Identifier(ident)) = arg {
                        names.insert(ident.value.to_lowercase());
                    }
                }
            }
        }
        _ => {}
    });
    names
}

/// Whether evaluating `arg` twice in one row gives the same value both times.
fn repeatable(arg: &Expr, registry: &UdfRegistry) -> bool {
    if arg.has_subquery() {
        return false;
    }
    let mut ok = true;
    walk_shared(arg, &mut |e| {
        if let Expr::Function(function) = e {
            let upper = function.upper_name();
            if volatility(&upper) == Some(Volatility::PerRow)
                || registry.maybe_volatile(&function.name.parts())
            {
                ok = false;
            }
        }
    });
    ok
}

/// Call `f` on `expr` and every expression inside it, subqueries excluded.
fn walk_shared(expr: &Expr, f: &mut dyn FnMut(&Expr)) {
    let _ = crate::expr_walk::walk_expr_cf(expr, false, &mut |e| {
        f(e);
        std::ops::ControlFlow::<()>::Continue(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_query;

    fn registry(sql: &str) -> UdfRegistry {
        let mut r = UdfRegistry::new();
        r.add_sql(sql, true);
        r
    }

    fn inline(defs: &str, sql: &str) -> (String, UdfExpansion) {
        let mut q = parse_query(sql).unwrap();
        let out = inline_query(&mut q, &registry(defs));
        (
            crate::printer::to_sql_compact(&Statement::Query(Box::new(q))),
            out,
        )
    }

    #[test]
    fn case_body_is_substituted() {
        let (sql, out) = inline(
            "CREATE TEMP FUNCTION norm(s STRING) AS (CASE UPPER(TRIM(s)) WHEN 'CALIF' THEN 'CA' ELSE s END)",
            "SELECT norm(a.state) AS state FROM t AS a",
        );
        assert_eq!(
            sql,
            "SELECT CASE UPPER(TRIM(a.state)) WHEN 'CALIF' THEN 'CA' ELSE a.state END AS state FROM t AS a"
        );
        assert_eq!(out.modeled["norm"], 1);
        assert!(out.gaps.is_empty());
    }

    #[test]
    fn precedence_and_nesting() {
        let (sql, out) = inline(
            "CREATE TEMP FUNCTION twice(x INT64) AS (x * 2); CREATE TEMP FUNCTION f(y INT64) AS (twice(y) + 1)",
            "SELECT f(a + b) * 3 AS v FROM t",
        );
        assert_eq!(sql, "SELECT ((a + b) * 2 + 1) * 3 AS v FROM t");
        assert_eq!(out.modeled["f"], 1);
        assert_eq!(out.modeled["twice"], 1);
    }

    #[test]
    fn coercible_parameters_and_literals_are_cast() {
        let (sql, _) = inline(
            "CREATE TEMP FUNCTION f(x FLOAT64, s STRING) RETURNS NUMERIC AS (x + LENGTH(s))",
            "SELECT f(n, 'ab') AS v FROM t",
        );
        assert_eq!(
            sql,
            "SELECT CAST(CAST(n AS FLOAT64) + LENGTH(CAST('ab' AS STRING)) AS NUMERIC) AS v FROM t"
        );
    }

    #[test]
    fn unused_argument_is_dropped_and_struct_field_kept() {
        let (sql, _) = inline(
            "CREATE TEMP FUNCTION f(a ANY TYPE, b ANY TYPE) AS (a.city)",
            "SELECT f(o.addr, o.other) AS city, f(STRUCT('x' AS city), 1) AS c2 FROM t AS o",
        );
        assert_eq!(
            sql,
            "SELECT o.addr.city AS city, STRUCT('x' AS city).city AS c2 FROM t AS o"
        );
    }

    #[test]
    fn persistent_names_match_by_dotted_suffix() {
        let defs = "CREATE FUNCTION `proj.util.clean`(s STRING) AS (LOWER(s))";
        let (sql, out) = inline(
            defs,
            "SELECT util.clean(x) AS a, `proj.util.clean`(y) AS b, clean(z) AS c FROM t",
        );
        assert_eq!(
            sql,
            "SELECT LOWER(x) AS a, LOWER(y) AS b, clean(z) AS c FROM t"
        );
        assert_eq!(out.modeled["proj.util.clean"], 2);
    }

    #[test]
    fn gaps_leave_the_call_as_written() {
        let defs = "CREATE TEMP FUNCTION js(x STRING) RETURNS STRING LANGUAGE js AS r'''return x''';\
                    CREATE TEMP FUNCTION label_of(c STRING) AS ((SELECT label FROM codes WHERE code = c));\
                    CREATE TEMP FUNCTION sq(x FLOAT64) AS (x * x);\
                    CREATE TEMP FUNCTION one(x INT64) AS (x);\
                    CREATE TEMP FUNCTION rec(x INT64) AS (rec(x) + 1);\
                    CREATE TEMP FUNCTION part(day DATE) AS (DATE_TRUNC(day, MONTH))";
        let (sql, out) = inline(
            defs,
            "SELECT js(a), label_of(b), sq(RAND()), one(1, 2), rec(c), sq(SUM(d) OVER ()), sq(AI.SCORE(e)) FROM t",
        );
        assert!(sql.contains("sq(AI.SCORE(e))"), "{sql}");
        assert!(sql.contains("js(a)") && sql.contains("label_of(b)") && sql.contains("sq(RAND())"));
        assert!(sql.contains("one(1, 2)"));
        let reasons: BTreeSet<(&str, &str)> = out
            .gaps
            .iter()
            .map(|g| (g.function.as_str(), g.reason.code()))
            .collect();
        assert!(reasons.contains(&("js", "not_sql")));
        assert!(reasons.contains(&("label_of", "reads_tables")));
        assert!(reasons.contains(&("sq", "repeated_argument")));
        assert!(reasons.contains(&("one", "argument_count")));
        assert!(reasons.contains(&("rec", "recursive")));
        assert!(sql.contains("rec(c)") && !sql.contains("+ 1"), "{sql}");
        // a window value repeated is fine: the same value in each use
        assert!(
            sql.contains("CAST(SUM(d) OVER () AS FLOAT64) * CAST(SUM(d) OVER () AS FLOAT64)"),
            "{sql}"
        );
    }

    #[test]
    fn shadowed_and_ambiguous() {
        let defs = "CREATE TEMP FUNCTION m(month DATE) AS (DATE_TRUNC(month, MONTH));\
                    CREATE TEMP FUNCTION d(x INT64) AS (x);\
                    CREATE OR REPLACE TEMP FUNCTION d(x INT64) AS (x + 1)";
        let (sql, out) = inline(defs, "SELECT m(a), d(b) FROM t");
        assert_eq!(sql, "SELECT m(a), d(b) FROM t");
        let codes: Vec<&str> = out.gaps.iter().map(|g| g.reason.code()).collect();
        assert!(codes.contains(&"shadowed_parameter"));
        assert!(codes.contains(&"ambiguous"));
    }

    #[test]
    fn temporary_definitions_can_be_skipped() {
        let mut r = UdfRegistry::new();
        assert_eq!(
            r.add_sql(
                "CREATE TEMP FUNCTION a(x INT64) AS (x); CREATE FUNCTION ds.b(x INT64) AS (x)",
                false
            ),
            1
        );
        assert_eq!(r.names().collect::<Vec<_>>(), ["ds.b"]);
    }
}
