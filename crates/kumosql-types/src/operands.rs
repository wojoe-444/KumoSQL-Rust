//! Operand type checks for a typed query: the mismatches that fail most often in BigQuery, each with
//! the two sides named and a fix.
//!
//! * a **comparison** (`= != < <= > >= IS [NOT] DISTINCT FROM`), `BETWEEN` or `IN` whose sides have no
//!   common type: `STRING` against `INT64`, a number or a quoted text against the wrong column,
//!   `DATETIME` against `TIMESTAMP`, `DATE` against `TIMESTAMP`; the sides may be a join condition (`ON`
//!   or `USING`);
//! * an **arithmetic operator or numeric function** whose argument types have no signature:
//!   `MOD(FLOAT64, INT64)`, `STRING + INT64`, `SUM(STRING)`.
//!
//! It is conservative: a check runs only when every operand's type is known and scalar, a literal is
//! allowed the types GoogleSQL coerces it to, and a pair of different numeric types or of two STRUCT,
//! ARRAY, JSON or GEOGRAPHY values is never reported. An operand that is a column whose type is unknown
//! is not guessed; it is returned in [`OperandReport::unknown`] so the caller can say what it could not
//! check.

use std::collections::HashSet;

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::gtype::GType;
use crate::infer::{infer_ast, FindingCode, TypeCatalog, TypeInferenceResult};
use crate::signatures as sig;

/// A certain mismatch: `code` is `IncompatibleOperands` or `NoMatchingSignature`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OperandFinding {
    pub code: FindingCode,
    pub what: String,
    pub fix: String,
}

/// A column whose type is unknown where a check needed it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UnknownOperand {
    /// The column as written.
    pub column: String,
    /// The table it is read from, when that can be told.
    pub table: Option<String>,
    /// Where the check was: `WHERE`, `join condition`, `UNION branch`, `MOD argument`, ...
    pub place: String,
}

/// What [`check_operands`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperandReport {
    pub findings: Vec<OperandFinding>,
    /// Columns of unknown type that stood in a comparison, join, set operation or numeric call.
    pub unknown: Vec<UnknownOperand>,
    /// How many operand pairs were compared (both types known).
    pub decided: usize,
    /// How many checks could not be decided because a type is unknown.
    pub undecided: usize,
    /// Of those, how many had an unknown operand that is not a column (nothing to name).
    pub unnamed: usize,
}

/// Run the operand checks over `query`, which `typed` typed (`infer_ast(query, ...)`).
pub fn check_operands(query: &Query, typed: &TypeInferenceResult) -> OperandReport {
    let mut checker = Checker {
        typed,
        report: OperandReport::default(),
        seen: HashSet::new(),
        frames: Vec::new(),
    };
    checker.query(query);
    checker.report
}

/// Parse, type and check one query; the error is the parse error.
pub fn check_operands_sql(
    sql: &str,
    catalog: &TypeCatalog,
) -> Result<(TypeInferenceResult, OperandReport), String> {
    let input = crate::sqlx::prepare(sql).map_err(|e| e.message())?;
    let statement = kumosql_sql::parse_statement(&input.sql).map_err(|e| e.message())?;
    let query = statement.query().ok_or_else(|| "not a query".to_string())?;
    let typed = infer_ast(query, catalog);
    let report = check_operands(query, &typed);
    Ok((typed, report))
}

// ------------------------------------------------------------------ operands

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lit {
    String,
    Number,
}

fn literal(e: &Expr) -> Option<Lit> {
    match e.unnested() {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(
            expr.unnested(),
            Expr::Literal(Literal::Int(_) | Literal::Float(_))
        )
        .then_some(Lit::Number),
        Expr::Literal(Literal::String(_)) => Some(Lit::String),
        Expr::Literal(Literal::Int(_) | Literal::Float(_)) => Some(Lit::Number),
        _ => None,
    }
}

const FAMILIES: [&str; 8] = [
    "NUMBER",
    "STRING",
    "BYTES",
    "BOOL",
    "DATE",
    "DATETIME",
    "TIMESTAMP",
    "TIME",
];
const NOT_NUMBERS: [&str; 7] = [
    "STRING",
    "BYTES",
    "BOOL",
    "DATE",
    "DATETIME",
    "TIMESTAMP",
    "TIME",
];

fn family(kind: Option<&GType>) -> Option<&'static str> {
    let kind = kind.filter(|k| k.is_complete())?;
    if kind.is_numeric() {
        return Some("NUMBER");
    }
    let name = kind.kind_name();
    FAMILIES.contains(&name).then_some(name)
}

fn short(e: &Expr, limit: usize) -> String {
    let text = expr_to_sql(e);
    if text.chars().count() <= limit {
        text
    } else {
        let cut: String = text.chars().take(limit.saturating_sub(3)).collect();
        format!("{cut}...")
    }
}

struct Operand<'a> {
    node: &'a Expr,
    literal: Option<Lit>,
    family: Option<&'static str>,
    kind: Option<GType>,
    is_null: bool,
    typed: bool,
}

impl Operand<'_> {
    fn known(&self) -> bool {
        self.family.is_some()
    }

    /// The type is not known (a known type this module does not compare is not unresolved).
    fn unresolved(&self) -> bool {
        !self.is_null && !self.kind.as_ref().is_some_and(GType::is_complete)
    }

    fn type_sql(&self) -> String {
        self.kind
            .as_ref()
            .map_or_else(|| "?".to_string(), GType::to_sql_string)
    }

    fn label(&self) -> String {
        format!(
            "{} ({}{})",
            short(self.node, 40),
            self.type_sql(),
            if self.literal.is_some() {
                " literal"
            } else {
                ""
            }
        )
    }

    fn is_column(&self) -> bool {
        matches!(self.node, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
    }
}

/// Whether GoogleSQL certainly has no common type for the two sides (a literal takes the types it
/// coerces to).
fn comparison_problem(left: &Operand, right: &Operand) -> bool {
    for (one, other) in [(left, right), (right, left)] {
        match one.literal {
            Some(Lit::String) => {
                if other.literal == Some(Lit::String) {
                    return false;
                }
                // a quoted text becomes DATE, DATETIME, TIME, TIMESTAMP or STRING
                return matches!(other.family, Some("NUMBER" | "BOOL"));
            }
            Some(Lit::Number) => {
                if other.literal.is_some() {
                    return other.literal == Some(Lit::String);
                }
                return other.family.is_some_and(|f| NOT_NUMBERS.contains(&f));
            }
            None => {}
        }
    }
    if left.family == right.family {
        return false;
    }
    if left.family == Some("NUMBER") || right.family == Some("NUMBER") {
        return true;
    }
    let pair: HashSet<&str> = [left.family, right.family].into_iter().flatten().collect();
    pair != HashSet::from(["DATE", "DATETIME"])
}

/// The fix for a mismatch between `subject` and `others` (all typed): a matching literal or a CAST.
fn cast_fix(subject: &Operand, others: &[&Operand]) -> String {
    let first = others[0];
    let cast = |o: &Operand, to: &str| format!("CAST({} AS {to})", short(o.node, 30));
    if let Some(lit) = first.literal {
        if subject.family == Some("STRING") && lit == Lit::Number {
            let texts: Vec<String> = others
                .iter()
                .filter(|o| o.literal == Some(Lit::Number))
                .map(|o| format!("'{}'", short(o.node, 20)))
                .collect();
            return format!(
                "Write the literal as text ({}) to match the STRING column, or {} to compare as numbers.",
                texts.join(", "),
                cast(subject, "INT64")
            );
        }
        if lit == Lit::String && subject.family == Some("NUMBER") {
            return format!(
                "Write the number without quotes, or {} to compare as text.",
                cast(subject, "STRING")
            );
        }
        return format!(
            "Write the literal as a {} value, or {} if it is text.",
            subject.type_sql(),
            cast(subject, "STRING")
        );
    }
    let fams = [subject.family, first.family];
    if fams.contains(&Some("STRING")) && fams.contains(&Some("NUMBER")) {
        let (number, text) = if subject.family == Some("NUMBER") {
            (subject, first)
        } else {
            (first, subject)
        };
        return format!(
            "Compare like with like: {} to compare as text, or {} as numbers.",
            cast(number, "STRING"),
            cast(text, &number.type_sql())
        );
    }
    format!(
        "Make both sides one type: {} or {} ({} vs {}).",
        cast(subject, &first.type_sql()),
        cast(first, &subject.type_sql()),
        subject.type_sql(),
        first.type_sql()
    )
}

// ------------------------------------------------------------------ the walk

/// The tables of one select, for naming the table an unknown column is read from.
struct Frame {
    tables: Vec<(String, String, String)>, // (qualifier, table name, dotted), lower case but dotted
    single: bool,
}

struct Checker<'a> {
    typed: &'a TypeInferenceResult,
    report: OperandReport,
    seen: HashSet<usize>,
    frames: Vec<Frame>,
}

impl<'a> Checker<'a> {
    fn operand<'e>(&self, e: &'e Expr) -> Operand<'e> {
        let kind = self.typed.type_of(e).cloned();
        let node = e.unnested();
        Operand {
            node,
            literal: literal(e),
            family: family(kind.as_ref()),
            kind,
            is_null: matches!(node, Expr::Literal(Literal::Null)),
            typed: self.typed.was_typed(e),
        }
    }

    fn query(&mut self, q: &Query) {
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                self.query(&cte.query);
            }
        }
        if let SetExpr::SetOperation { .. } = &q.body {
            self.set_operation(&q.body);
        }
        let pipe_frame = match &q.body {
            SetExpr::From(items) => Some(frame_of(items)),
            _ => None,
        };
        self.set_expr(&q.body);
        for o in &q.order_by {
            self.expr(&o.expr, "expression");
        }
        if let Some(frame) = pipe_frame {
            self.frames.push(frame);
        }
        for pipe in &q.pipes {
            self.pipe(pipe);
        }
        if matches!(q.body, SetExpr::From(_)) {
            self.frames.pop();
        }
    }

    fn set_expr(&mut self, body: &SetExpr) {
        match body {
            SetExpr::Select(s) => self.select(s),
            SetExpr::Query(q) => self.query(q),
            SetExpr::SetOperation { left, right, .. } => {
                self.set_expr(left);
                self.set_expr(right);
            }
            SetExpr::From(items) => {
                self.frames.push(frame_of(items));
                self.from(items);
                self.frames.pop();
            }
        }
    }

    fn pipe(&mut self, pipe: &PipeOperator) {
        match pipe {
            PipeOperator::Where(e) => self.expr(e, "WHERE"),
            PipeOperator::Select { items, .. }
            | PipeOperator::Extend(items)
            | PipeOperator::Window(items) => self.items(items),
            PipeOperator::Set(assignments) => {
                for a in assignments {
                    self.expr(&a.value, "expression");
                }
            }
            PipeOperator::Aggregate {
                items, group_by, ..
            } => {
                for item in items.iter().chain(group_by) {
                    self.expr(&item.expr, "expression");
                }
            }
            PipeOperator::Join(join) => {
                self.factor(&join.relation);
                if let JoinConstraint::On(e) = &join.constraint {
                    self.expr(e, "join condition");
                }
            }
            PipeOperator::OrderBy(items) => {
                for o in items {
                    self.expr(&o.expr, "expression");
                }
            }
            PipeOperator::SetOperation { queries, .. } => {
                for q in queries {
                    self.query(q);
                }
            }
            PipeOperator::Call { function, .. } => self.function_args(function, "expression"),
            PipeOperator::Assert { condition, payload } => {
                self.expr(condition, "expression");
                for p in payload {
                    self.expr(p, "expression");
                }
            }
            PipeOperator::Pivot {
                aggregates, values, ..
            } => {
                for a in aggregates.iter().chain(values) {
                    self.expr(&a.expr, "expression");
                }
            }
            _ => {}
        }
    }

    fn items(&mut self, items: &[SelectItem]) {
        for item in items {
            match item {
                SelectItem::Expr { expr, .. } => self.expr(expr, "expression"),
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    for r in &o.replace {
                        self.expr(&r.expr, "expression");
                    }
                }
            }
        }
    }

    fn select(&mut self, s: &Select) {
        self.frames.push(frame_of(&s.from));
        self.items(&s.projection);
        self.from(&s.from);
        if let Some(e) = &s.where_clause {
            self.expr(e, "WHERE");
        }
        if let Some(GroupBy::Items(items)) = &s.group_by {
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    self.expr(e, "expression");
                }
            }
        }
        if let Some(e) = &s.having {
            self.expr(e, "HAVING");
        }
        if let Some(e) = &s.qualify {
            self.expr(e, "QUALIFY");
        }
        self.frames.pop();
    }

    fn from(&mut self, from: &[TableWithJoins]) {
        let mut before: Vec<&TableFactor> = Vec::new();
        for twj in from {
            self.factor(&twj.relation);
            before.push(&twj.relation);
            for join in &twj.joins {
                self.factor(&join.relation);
                match &join.constraint {
                    JoinConstraint::On(e) => self.expr(e, "join condition"),
                    JoinConstraint::Using(names) => self.using(&before, &join.relation, names),
                    JoinConstraint::None => {}
                }
                before.push(&join.relation);
            }
        }
    }

    fn factor(&mut self, f: &TableFactor) {
        match f {
            TableFactor::Table { system_time, .. } => {
                if let Some(e) = system_time {
                    self.expr(e, "expression");
                }
            }
            TableFactor::Derived { subquery, .. } => self.query(subquery),
            TableFactor::Unnest { array, .. } => self.expr(array, "expression"),
            TableFactor::TableFunction { function, .. } => {
                self.function_args(function, "expression")
            }
            TableFactor::NestedJoin { table, .. } => self.from(std::slice::from_ref(table)),
            TableFactor::Pivot { table, .. }
            | TableFactor::Unpivot { table, .. }
            | TableFactor::MatchRecognize { table, .. }
            | TableFactor::Align { table, .. } => self.factor(table),
        }
    }

    fn function_args(&mut self, f: &Function, place: &str) {
        for arg in &f.args {
            if let FunctionArg::Expr(e) = arg {
                self.expr(e, place);
            }
        }
    }

    fn expr(&mut self, e: &Expr, place: &str) {
        match e {
            Expr::BinaryOp { left, op, right } => {
                match op {
                    BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq => self.compare(op.as_str(), left, &[right], place),
                    BinaryOperator::Plus
                    | BinaryOperator::Minus
                    | BinaryOperator::Multiply
                    | BinaryOperator::Divide => self.signature(op.as_str(), left, right),
                    _ => {}
                }
                self.expr(left, place);
                self.expr(right, place);
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let op = if *negated {
                    "IS NOT DISTINCT FROM"
                } else {
                    "IS DISTINCT FROM"
                };
                self.compare(op, left, &[right], place);
                self.expr(left, place);
                self.expr(right, place);
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let op = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
                self.compare(op, expr, &[low, high], place);
                for x in [expr, low, high] {
                    self.expr(x, place);
                }
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let op = if *negated { "NOT IN" } else { "IN" };
                let others: Vec<&Expr> = list.iter().collect();
                self.compare(op, expr, &others, place);
                self.expr(expr, place);
                for x in list {
                    self.expr(x, place);
                }
            }
            Expr::InUnnest { expr, array, .. } => {
                self.in_unnest(expr, array, place);
                self.expr(expr, place);
                self.expr(array, place);
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.expr(expr, place);
                self.query(subquery);
            }
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => self.query(q),
            Expr::LikeQuantified { expr, patterns, .. } => {
                self.expr(expr, place);
                match patterns {
                    LikePatterns::List(list) => {
                        for x in list {
                            self.expr(x, place);
                        }
                    }
                    LikePatterns::Unnest(a) => self.expr(a, place),
                    LikePatterns::Subquery(q) => self.query(q),
                }
            }
            Expr::Function(f) => {
                self.function(f);
                self.function_args(f, place);
                if let Some(h) = &f.having {
                    self.expr(&h.expr, place);
                }
            }
            Expr::Lambda { .. } => {}
            other => {
                for child in children(other) {
                    self.expr(child, place);
                }
            }
        }
    }

    fn compare(&mut self, op: &str, subject: &Expr, others: &[&Expr], place: &str) {
        let subject = self.operand(subject);
        let others: Vec<Operand> = others.iter().map(|o| self.operand(o)).collect();
        let mut problems: Vec<&Operand> = Vec::new();
        for other in &others {
            if subject.is_null || other.is_null || !subject.typed || !other.typed {
                continue;
            }
            if subject.unresolved() || other.unresolved() {
                self.undecided(&[&subject, other], place);
                continue;
            }
            if !(subject.known() && other.known()) {
                continue; // a STRUCT, ARRAY, JSON value ...: not compared here
            }
            self.report.decided += 1;
            if comparison_problem(&subject, other) {
                problems.push(other);
            }
        }
        if !problems.is_empty() {
            let finding = mismatch(op, place, &subject, &problems);
            self.report.findings.push(finding);
        }
    }

    fn in_unnest(&mut self, subject: &Expr, array: &Expr, place: &str) {
        let Some(GType::Array(Some(element))) = self.typed.type_of(array).cloned() else {
            return;
        };
        let subject = self.operand(subject);
        let element = Operand {
            node: array.unnested(),
            literal: None,
            family: family(Some(&element)),
            kind: Some(*element),
            is_null: false,
            typed: true,
        };
        if subject.typed && subject.known() && element.known() {
            self.report.decided += 1;
            if comparison_problem(&subject, &element) {
                let finding = mismatch("IN UNNEST", place, &subject, &[&element]);
                self.report.findings.push(finding);
            }
        }
    }

    /// A check that needed a type it does not have: name each unknown column, and count the rest.
    fn undecided(&mut self, operands: &[&Operand], place: &str) {
        self.report.undecided += 1;
        let mut unnamed = false;
        for o in operands {
            if !o.unresolved() {
                continue;
            }
            if o.is_column() {
                self.note_unknown(o, place);
            } else if !matches!(o.node, Expr::Parameter(_)) {
                unnamed = true;
            }
        }
        if unnamed {
            self.report.unnamed += 1;
        }
    }

    fn note_unknown(&mut self, o: &Operand, place: &str) {
        let key = o.node as *const Expr as usize;
        if !self.seen.insert(key) {
            return;
        }
        let table = self.table_of(o.node);
        self.report.unknown.push(UnknownOperand {
            column: short(o.node, 60),
            table,
            place: place.to_string(),
        });
    }

    /// The table a column is read from: the one its qualifier names, or the only table of its select.
    fn table_of(&self, column: &Expr) -> Option<String> {
        let qualifier = match column {
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                Some(parts[0].value.to_lowercase())
            }
            _ => None,
        };
        for frame in self.frames.iter().rev() {
            match &qualifier {
                Some(q) => {
                    if let Some((_, _, dotted)) = frame
                        .tables
                        .iter()
                        .find(|(alias, name, _)| alias == q || name == q)
                    {
                        return Some(dotted.clone());
                    }
                }
                None => {
                    if frame.single && frame.tables.len() == 1 {
                        return Some(frame.tables[0].2.clone());
                    }
                }
            }
        }
        None
    }

    fn using(&mut self, before: &[&TableFactor], right: &TableFactor, names: &[Ident]) {
        let right_cols = self.typed.relation_of(right);
        let left: Option<Vec<_>> = before.iter().map(|f| self.typed.relation_of(f)).collect();
        let (Some(right_cols), Some(left)) = (right_cols, left) else {
            self.report.undecided += 1;
            return;
        };
        if left.is_empty() {
            self.report.undecided += 1;
            return;
        }
        for name in names {
            let have: Vec<_> = left
                .iter()
                .flat_map(|r| r.iter())
                .filter(|c| {
                    c.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&name.value))
                })
                .collect();
            let there: Vec<_> = right_cols
                .iter()
                .filter(|c| {
                    c.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&name.value))
                })
                .collect();
            if have.len() != 1 || there.len() != 1 {
                continue;
            }
            let (Some(a_ty), Some(b_ty)) = (&have[0].ty, &there[0].ty) else {
                self.report.undecided += 1;
                self.report.unknown.push(UnknownOperand {
                    column: name.value.clone(),
                    table: None,
                    place: "join condition".into(),
                });
                continue;
            };
            let (Some(a), Some(b)) = (family(Some(a_ty)), family(Some(b_ty))) else {
                continue;
            };
            self.report.decided += 1;
            let date_pair = HashSet::from([a, b]) == HashSet::from(["DATE", "DATETIME"]);
            if a != b && !date_pair {
                let (lt, rt) = (a_ty.to_sql_string(), b_ty.to_sql_string());
                let n = &name.value;
                self.report.findings.push(OperandFinding {
                    code: FindingCode::IncompatibleOperands,
                    what: format!(
                        "join condition: USING ({n}) joins a {lt} column to a {rt} column; BigQuery has no implicit conversion between them"
                    ),
                    fix: format!(
                        "Join with ON and convert one side: ON CAST(left.{n} AS {rt}) = right.{n} (or CAST(right.{n} AS {lt}) = left.{n})."
                    ),
                });
            }
        }
    }

    /// Branch columns by position whose type is unknown: the typer cannot compare them, so say so.
    fn set_operation(&mut self, body: &SetExpr) {
        let SetExpr::SetOperation {
            mode,
            corresponding,
            ..
        } = body
        else {
            return;
        };
        if mode.is_some() || corresponding.is_some() {
            return;
        }
        let mut leaves = Vec::new();
        collect_leaves(body, &mut leaves);
        let selects: Vec<&Select> = leaves
            .iter()
            .filter_map(|l| match l {
                SetExpr::Select(s) => Some(&**s),
                _ => None,
            })
            .collect();
        if selects.len() != leaves.len() {
            return;
        }
        let widths: HashSet<usize> = selects.iter().map(|s| s.projection.len()).collect();
        if widths.len() != 1
            || selects
                .iter()
                .any(|s| s.projection.iter().any(SelectItem::is_star))
        {
            return;
        }
        for position in 0..selects[0].projection.len() {
            let exprs: Vec<&Expr> = selects
                .iter()
                .filter_map(|s| match &s.projection[position] {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                })
                .collect();
            let column: Vec<Operand> = exprs.iter().map(|e| self.operand(e)).collect();
            if column.iter().any(|o| o.typed && o.unresolved()) {
                let refs: Vec<&Operand> = column.iter().collect();
                self.undecided(&refs, "UNION branch");
            }
        }
    }

    fn signature(&mut self, name: &str, left: &Expr, right: &Expr) {
        let (l, r) = (self.operand(left), self.operand(right));
        if l.is_null || r.is_null || !l.typed || !r.typed {
            return;
        }
        let label = format!("{name} argument");
        if l.unresolved() || r.unresolved() {
            self.undecided(&[&l, &r], &label);
            return;
        }
        if !(l.known() && r.known()) {
            return;
        }
        self.report.decided += 1;
        if numeric_signature_missing(name, &l, &r) {
            let what = format!(
                "{name} has no signature for ({}, {}): {} and {}",
                l.type_sql(),
                r.type_sql(),
                l.label(),
                r.label()
            );
            self.report.findings.push(OperandFinding {
                code: FindingCode::NoMatchingSignature,
                what,
                fix: signature_fix(name, &l, &r),
            });
        }
    }

    fn function(&mut self, f: &Function) {
        let (name, _) = sig::strip_safe(&f.name.parts().join("."));
        let args: Vec<&Expr> = f
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                _ => None,
            })
            .collect();
        if sig::is_unary_numeric(&name) {
            if args.len() != 1 {
                return;
            }
            let o = self.operand(args[0]);
            if o.is_null || o.literal.is_some() || !o.typed {
                return;
            }
            if o.unresolved() {
                self.undecided(&[&o], &format!("{name} argument"));
                return;
            }
            if !o.known() {
                return;
            }
            self.report.decided += 1;
            if o.family.is_some_and(|f| NOT_NUMBERS.contains(&f)) {
                self.report.findings.push(OperandFinding {
                    code: FindingCode::NoMatchingSignature,
                    what: format!("{name} has no signature for {}: {}", o.type_sql(), o.label()),
                    fix: format!(
                        "{name} needs a number: CAST({} AS FLOAT64) (or INT64 / NUMERIC), or SAFE_CAST to get NULL instead of an error.",
                        short(o.node, 30)
                    ),
                });
            }
        } else if sig::is_binary_numeric(&name) && args.len() == 2 {
            self.signature(&name, args[0], args[1]);
        }
    }
}

fn mismatch(op: &str, place: &str, subject: &Operand, others: &[&Operand]) -> OperandFinding {
    let mut names: Vec<String> = others.iter().take(3).map(|o| o.label()).collect();
    if others.len() > 3 {
        names.push("...".into());
    }
    let what = format!(
        "{place}: {op} compares {} with {}; BigQuery has no implicit conversion between {} and {}",
        subject.label(),
        names.join(", "),
        subject.type_sql(),
        others[0].type_sql()
    );
    OperandFinding {
        code: FindingCode::IncompatibleOperands,
        what,
        fix: cast_fix(subject, others),
    }
}

fn kinds(o: &Operand) -> Vec<&'static str> {
    if o.literal == Some(Lit::Number) {
        if o.kind == Some(GType::Int64) {
            return vec![
                "INT64",
                "INT32",
                "UINT32",
                "UINT64",
                "NUMERIC",
                "BIGNUMERIC",
                "FLOAT64",
            ];
        }
        return vec!["FLOAT64", "NUMERIC", "BIGNUMERIC", "FLOAT32"];
    }
    o.kind.as_ref().map(GType::kind_name).into_iter().collect()
}

fn numeric_signature_missing(name: &str, left: &Operand, right: &Operand) -> bool {
    if !sig::is_binary_numeric(name) {
        return false;
    }
    if left.literal == Some(Lit::String) || right.literal == Some(Lit::String) {
        return false; // a quoted text may be coerced; not certain
    }
    let fams = [left.family, right.family];
    if fams
        .iter()
        .any(|f| matches!(f, Some("BOOL" | "BYTES" | "STRING")))
    {
        return true;
    }
    if fams
        .iter()
        .any(|f| matches!(f, Some("DATE" | "DATETIME" | "TIMESTAMP" | "TIME")))
    {
        return false; // date arithmetic has its own signatures
    }
    !kinds(left).iter().any(|a| {
        kinds(right)
            .iter()
            .any(|b| sig::binary_numeric_accepts(name, a, b))
    })
}

fn signature_fix(name: &str, left: &Operand, right: &Operand) -> String {
    let text_family = |o: &Operand| matches!(o.family, Some("BOOL" | "BYTES" | "STRING"));
    if text_family(left) || text_family(right) {
        let text = if text_family(left) { left } else { right };
        return format!(
            "{name} needs numbers: CAST({} AS INT64) (or NUMERIC / FLOAT64), or SAFE_CAST to get NULL instead of an error.",
            short(text.node, 30)
        );
    }
    format!(
        "Cast one argument so both have a type {name} accepts (INT64 or NUMERIC for MOD and DIV): CAST({} AS INT64) if the values are whole numbers, or use FLOOR / TRUNC and a float-safe formula.",
        short(left.node, 30)
    )
}

fn collect_leaves<'a>(body: &'a SetExpr, out: &mut Vec<&'a SetExpr>) {
    match body {
        SetExpr::SetOperation { left, right, .. } => {
            collect_leaves(left, out);
            collect_leaves(right, out);
        }
        other => out.push(other),
    }
}

fn frame_of(from: &[TableWithJoins]) -> Frame {
    let mut tables = Vec::new();
    let mut joins = 0;
    for twj in from {
        joins += twj.joins.len();
        for f in std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)) {
            if let TableFactor::Table { name, alias, .. } = f {
                let base = name.base_name().to_lowercase();
                let qualifier = alias
                    .as_ref()
                    .map_or(base.clone(), |a| a.value.to_lowercase());
                tables.push((qualifier, base, name.dotted()));
            }
        }
    }
    Frame {
        single: joins == 0 && from.len() == 1,
        tables,
    }
}

/// The direct sub-expressions of an expression (subqueries excluded).
fn children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default
        | Expr::Lambda { .. }
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => vec![],
        Expr::Literal(Literal::Interval(i)) => vec![&i.value],
        Expr::Literal(_) => vec![],
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Nested(expr)
        | Expr::FieldAccess { expr, .. } => vec![expr],
        Expr::NamedArg { value, .. } => vec![value],
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            vec![left, right]
        }
        Expr::InList { expr, list, .. } => std::iter::once(&**expr).chain(list).collect(),
        Expr::InSubquery { expr, .. } => vec![expr],
        Expr::InUnnest { expr, array, .. } => vec![expr, array],
        Expr::Between {
            expr, low, high, ..
        } => vec![expr, low, high],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        Expr::LikeQuantified { expr, patterns, .. } => {
            let mut out = vec![&**expr];
            match patterns {
                LikePatterns::List(list) => out.extend(list),
                LikePatterns::Unnest(a) => out.push(a),
                LikePatterns::Subquery(_) => {}
            }
            out
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            let mut out: Vec<&Expr> = operand.iter().map(|o| &**o).collect();
            for b in branches {
                out.push(&b.condition);
                out.push(&b.result);
            }
            out.extend(else_result.iter().map(|e| &**e));
            out
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => {
            let mut out = vec![&**expr];
            out.extend(format.iter().map(|e| &**e));
            out.extend(time_zone.iter().map(|e| &**e));
            out
        }
        Expr::Extract {
            expr, time_zone, ..
        } => {
            let mut out = vec![&**expr];
            out.extend(time_zone.iter().map(|e| &**e));
            out
        }
        Expr::Struct { fields, .. } => fields.iter().map(|f| &f.expr).collect(),
        Expr::Tuple(items)
        | Expr::Array {
            elements: items, ..
        } => items.iter().collect(),
        Expr::Subscript { expr, index, .. } => vec![expr, index],
        Expr::Function(f) => f
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                _ => None,
            })
            .collect(),
        Expr::ScalarWith { bindings, body } => {
            let mut out: Vec<&Expr> = bindings.iter().map(|(_, e)| e).collect();
            out.push(body);
            out
        }
    }
}
