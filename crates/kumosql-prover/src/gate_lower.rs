//! The summaries [`gate_kernel`](crate::gate_kernel) decides on, built from parsed SQL and the
//! schema, and the messages of the notes it returns.
//!
//! Lowering walks the AST with the same visitors as `volatile::Scanner` and `scan_shallow`, and
//! records every site raw (a call by name, text and window; a system variable; a sample). The
//! kernel classifies them. It also runs the tie analysis (`tie_determinism`) where the gate
//! reads it and passes the reports on. The kernel decides what blocks and what is assumed.
//!
//! Production reports a kernel decision. Each gate also runs its earlier implementation (the
//! `legacy_*` functions), which the `--volatility` projection reads. Debug builds assert that
//! the two agree, and [`agreed`] admits only what both admit.

use kumosql_sql::ast::*;

use crate::gate_kernel::{
    Call, Note, Over, QueryFacts, Site, TieFinding, TieKind, TieReport, Verdict,
};
use crate::schema::ProverSchema;

/// The raw sites a walk visits, in order.
#[derive(Default)]
pub(crate) struct Sites {
    pub sites: Vec<Site>,
}

/// Whether a call's `ORDER BY` decides an order-dependent aggregate (`volatile::order_decides`).
fn order_decides(f: &Function) -> bool {
    let name = f.upper_name();
    if !matches!(
        name.as_str(),
        "ARRAY_AGG" | "STRING_AGG" | "ARRAY_CONCAT_AGG"
    ) || f.order_by.is_empty()
    {
        return false;
    }
    let first = match f.args.first() {
        Some(FunctionArg::Expr(e)) => e.unnested(),
        _ => return false,
    };
    f.order_by.iter().any(|o| o.expr.unnested() == first)
}

fn over(f: &Function) -> Over {
    match &f.over {
        None => Over::Plain,
        Some(WindowType::Named(_)) => Over::Named,
        Some(WindowType::Spec(spec)) => Over::Spec(
            spec.frame
                .as_ref()
                .is_some_and(|frame| frame.units == FrameUnits::Rows)
                && !spec.order_by.is_empty(),
        ),
    }
}

impl Visitor for Sites {
    fn visit_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Parameter(Parameter::System(name)) => {
                self.sites.push(Site::System(format!("@@{name}")))
            }
            Expr::Function(f) => self.sites.push(Site::Call(Call {
                name: f.upper_name(),
                text: kumosql_sql::expr_to_sql(expr),
                over: over(f),
                order_decides: order_decides(f),
            })),
            _ => {}
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        if let TableFactor::Table {
            sample: Some(_), ..
        }
        | TableFactor::Derived {
            sample: Some(_), ..
        } = factor
        {
            self.sites.push(Site::Sample);
        }
    }

    fn visit_query(&mut self, query: &Query) {
        for pipe in &query.pipes {
            if matches!(pipe, PipeOperator::TableSample(_)) {
                self.sites.push(Site::Sample);
            }
        }
    }
}

/// The sites of one expression.
pub(crate) fn expr_sites(expr: &Expr) -> Vec<Site> {
    let mut v = Sites::default();
    walk_expr(expr, &mut v);
    v.sites
}

/// The kernel's copy of a tie report.
pub(crate) fn report(r: &crate::tie_determinism::TieReport) -> TieReport {
    use crate::tie_determinism::TieKind as K;
    TieReport {
        unsupported: r.unsupported.is_some(),
        findings: r
            .findings
            .iter()
            .map(|f| TieFinding {
                kind: match f.kind {
                    K::Window => TieKind::Window,
                    K::Limit => TieKind::Limit,
                    K::Array => TieKind::Array,
                    K::Aggregate | K::Approximate => TieKind::Other,
                },
                detail: f.detail.clone(),
            })
            .collect(),
        judged: r.judged_assuming.clone(),
    }
}

fn tie_facts(schema: Option<&ProverSchema>) -> crate::tie_determinism::TieFacts {
    schema.map(ProverSchema::tie_facts).unwrap_or_default()
}

/// `LIMIT`s below the root of a query (`volatile::count_inner_limits`).
fn has_inner_limit(query: &Query) -> bool {
    struct Limits(bool, bool);
    impl Visitor for Limits {
        fn visit_query(&mut self, query: &Query) {
            if self.1 {
                self.1 = false;
                return;
            }
            self.0 |= query.limit.is_some()
                || query
                    .pipes
                    .iter()
                    .any(|p| matches!(p, PipeOperator::Limit(_)));
        }
    }
    let mut v = Limits(false, true);
    walk_query(query, &mut v);
    v.0
}

/// Whether a query builds an `ARRAY(SELECT ...)` anywhere.
fn builds_array(query: &Query) -> bool {
    struct Arrays(bool);
    impl Visitor for Arrays {
        fn visit_expr(&mut self, expr: &Expr) {
            self.0 |= matches!(expr, Expr::ArraySubquery(_));
        }
    }
    let mut v = Arrays(false);
    walk_query(query, &mut v);
    v.0
}

/// What the query gate reads of a query. The tie analysis runs where the gate may read it: on a
/// query that builds an array or has an inner `LIMIT`, and with output keys on one that calls a
/// function with `OVER`.
pub(crate) fn query_facts(
    query: &Query,
    schema: Option<&ProverSchema>,
    keys: &[crate::tie_determinism::SqlxKey],
) -> QueryFacts {
    let mut v = Sites::default();
    walk_query(query, &mut v);
    let arrays = builds_array(query);
    let inner = has_inner_limit(query);
    let plain = (arrays || inner).then(|| {
        report(&crate::tie_determinism::check_query_ties_with(
            query,
            &tie_facts(schema),
        ))
    });
    let windowed = v
        .sites
        .iter()
        .any(|s| matches!(s, Site::Call(c) if c.over != Over::Plain));
    let windows = windowed.then(|| {
        report(&crate::tie_determinism::check_query_ties_with_keys(
            query,
            &tie_facts(schema),
            keys,
        ))
    });
    QueryFacts {
        sites: v.sites,
        arrays: plain.clone().filter(|_| arrays),
        inner_limits: plain.filter(|_| inner),
        windows,
        limit_without_order: query.limit.is_some() && query.order_by.is_empty(),
    }
}

/// The row pick at the top of a query whose rows a statement consumes.
pub(crate) fn top_limit(
    query: &Query,
    schema: Option<&ProverSchema>,
) -> crate::gate_kernel::TopLimit {
    crate::gate_kernel::TopLimit {
        ordered: (query.limit.is_some() && !query.order_by.is_empty()).then(|| {
            report(&crate::tie_determinism::check_query_ties_with(
                query,
                &tie_facts(schema),
            ))
        }),
        pipe: query
            .pipes
            .iter()
            .any(|p| matches!(p, PipeOperator::Limit(_))),
    }
}

/// The row order an `ARRAY(query)` outside queries, or a `FOR ... IN query`, keeps.
pub(crate) fn row_order(
    query: &Query,
    schema: Option<&ProverSchema>,
) -> crate::gate_kernel::RowOrder {
    let probe = Query::from_select(Select::new(vec![SelectItem::Expr {
        expr: Expr::ArraySubquery(Box::new(query.clone())),
        alias: None,
    }]));
    crate::gate_kernel::RowOrder {
        report: report(&crate::tie_determinism::check_query_ties_with(
            &probe,
            &tie_facts(schema),
        )),
        pipe: query.is_pipe(),
    }
}

/// What one statement itself runs, with raw sites (`volatile::scan_shallow`).
pub(crate) struct Shallow {
    pub outside: Vec<Site>,
    pub queries: Vec<Query>,
    pub arrays: Vec<Query>,
    pub table_functions: Vec<String>,
    pub relations: Vec<TableName>,
}

pub(crate) fn shallow(statement: &Statement) -> Shallow {
    struct Outside {
        sites: Sites,
        depth: usize,
        queries: Vec<Query>,
        arrays: Vec<Query>,
        table_functions: Vec<String>,
        relations: Vec<TableName>,
    }
    impl Visitor for Outside {
        fn visit_query(&mut self, query: &Query) {
            if self.depth == 0 {
                self.queries.push(query.clone());
            }
            self.depth += 1;
        }
        fn leave_query(&mut self, _query: &Query) {
            self.depth -= 1;
        }
        fn visit_expr(&mut self, expr: &Expr) {
            if self.depth == 0 {
                if let Expr::ArraySubquery(q) = expr {
                    self.arrays.push((**q).clone());
                }
                self.sites.visit_expr(expr);
            }
        }
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::TableFunction { function, .. } = factor {
                self.table_functions.push(function.name.dotted());
            }
            if self.depth == 0 {
                if let TableFactor::Table { name, .. } = factor {
                    self.relations.push(name.table_name());
                }
                self.sites.visit_table_factor(factor);
            }
        }
    }
    let mut shallow = statement.clone();
    match &mut shallow {
        Statement::CreateView(_) | Statement::CreateTableFunction(_) => {
            return Shallow {
                outside: Vec::new(),
                queries: Vec::new(),
                arrays: Vec::new(),
                table_functions: Vec::new(),
                relations: Vec::new(),
            }
        }
        // assigned, not read
        Statement::Set { targets, .. } => targets.clear(),
        Statement::CreateFunction(f) => f.body = FunctionBody::None,
        Statement::CreateProcedure(p) => {
            p.body.clear();
            p.exception = None;
        }
        Statement::BeginEnd {
            body, exception, ..
        } => {
            body.clear();
            *exception = None;
        }
        Statement::If {
            branches,
            else_branch,
        }
        | Statement::Case {
            branches,
            else_branch,
            ..
        } => {
            for b in branches {
                b.body.clear();
            }
            *else_branch = None;
        }
        Statement::Loop { body, .. }
        | Statement::While { body, .. }
        | Statement::ForIn { body, .. }
        | Statement::Repeat { body, .. } => body.clear(),
        _ => {}
    }
    let mut v = Outside {
        sites: Sites::default(),
        depth: 0,
        queries: Vec::new(),
        arrays: Vec::new(),
        table_functions: Vec::new(),
        relations: Vec::new(),
    };
    walk_statement(&shallow, &mut v);
    let mut relations = v.relations;
    for q in &v.queries {
        relations.extend(q.referenced_tables());
    }
    Shallow {
        outside: v.sites.sites,
        queries: v.queries,
        arrays: v.arrays,
        table_functions: v.table_functions,
        relations,
    }
}

/// The message of a note: the text the gate has always reported.
pub(crate) fn render(note: &Note) -> String {
    use crate::statement_premises as sp;
    match note {
        Note::Volatile(s) => format!("volatile call {s}"),
        Note::Approximate(s) => format!("approximate aggregate {s}"),
        Note::Sampling => "TABLESAMPLE picks random rows".to_string(),
        Note::System(v) => format!("system variable {v} can differ between runs"),
        Note::OrderDependent(s) => format!("order-dependent aggregate {s}"),
        Note::ArrayUnchecked => "an array whose element order could not be checked".to_string(),
        Note::TiedArray(d) => format!("tie-dependent array order: {d}"),
        Note::InnerLimit => {
            "LIMIT inside a subquery can select different rows on each run".to_string()
        }
        Note::TiedWindow(d) => format!("tie-dependent window: {d}"),
        Note::WindowsUnread => "window calls the tie analysis could not read".to_string(),
        Note::LimitWithoutOrder => {
            "LIMIT without ORDER BY can return different rows on each run".to_string()
        }
        Note::Judged(j) => j.clone(),
        Note::StableQuery => "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries (evaluated at the same time)".to_string(),
        Note::Routine => crate::canonical::ROUTINE_ASSUMPTION.to_string(),
        Note::SameTies(n) => format!(
            "{}: {}",
            crate::smt::SAME_TIE_BREAKING_ASSUMPTION,
            render(n)
        ),
        Note::ExecuteImmediate => "EXECUTE IMMEDIATE runs SQL the prover does not read".to_string(),
        Note::Unmodeled => "a statement the prover does not model".to_string(),
        Note::NestedRoutine => sp::NESTED_ROUTINE.to_string(),
        Note::TableFunction(f) => {
            format!("table function {f}: the prover does not classify what it returns")
        }
        Note::StableStatement => sp::STABLE_STATEMENT_ASSUMPTION.to_string(),
        Note::OrderedLimit => sp::ORDERED_LIMIT.to_string(),
        Note::PipeLimit => sp::PIPE_LIMIT.to_string(),
        Note::RowOrder => sp::ROW_ORDER.to_string(),
        Note::DefaultsPremise => sp::DEFAULTS_PREMISE.to_string(),
        Note::DefaultUnreadable(c) => format!("the DEFAULT of {c} could not be read"),
        Note::DefaultReadsRows(c) => format!("the DEFAULT of {c} reads rows"),
        Note::InDefault(c, n) => format!("the DEFAULT of {c}: {}", render(n)),
        Note::ViewsPremise => sp::VIEWS_PREMISE.to_string(),
        Note::ViewCycle(v) => format!("the view {v} reads itself"),
        Note::ViewUnreadable(v) => format!("the body of the view {v} could not be read"),
        Note::InView(v, n) => format!("the view {v}: {}", render(n)),
    }
}

/// The messages of a verdict, in order.
pub(crate) fn rendered(verdict: &Verdict) -> (Vec<String>, Vec<String>) {
    (
        verdict.blocking.iter().map(render).collect(),
        verdict.assumptions.iter().map(render).collect(),
    )
}

/// The kernel's verdict, checked against the legacy gate's. Debug builds assert that they agree.
/// Should they differ, a proof is blocked by what blocks either and assumes what either assumes,
/// so nothing is admitted that the kernel does not admit.
pub(crate) fn agreed(
    kernel: (Vec<String>, Vec<String>),
    legacy: (Vec<String>, Vec<String>),
) -> (Vec<String>, Vec<String>) {
    debug_assert_eq!(
        kernel, legacy,
        "the kernel gate and the legacy gate disagree"
    );
    if kernel == legacy {
        return kernel;
    }
    (
        crate::util::dedup(kernel.0.into_iter().chain(legacy.0)),
        crate::util::dedup(kernel.1.into_iter().chain(legacy.1)),
    )
}
