//! What a metric definition needs from the table profile: where an output column is written, how
//! a column reference resolves through CTEs, subqueries and upstream models, and the tagged row
//! filters, group keys and joins of the `SELECT` that writes it.
//!
//! This is the same resolver the table profile uses (meaning strings, CTE scopes, grains), exposed
//! as a small read-only surface so `kumosql-analysis` can describe a column without a second
//! resolver. Nothing here decides what a metric *is*: it only reports what the query says, with
//! the reason when it cannot say.

use super::*;

pub use kumosql_types::ratio_check::{meaning_text, meaning_tree, normal_meaning};

/// The `NULL` a by-name set operation writes for a column a branch lacks. A `static`, so that
/// [`MetricResolver::is_padding`] can tell it from a `NULL` somebody wrote.
static PADDING: Expr = Expr::Literal(Literal::Null);

/// One `SELECT` of a model (its final `SELECT`, one of its CTEs, or a subquery) and the model that
/// wrote it.
#[derive(Clone)]
pub struct SelectRef<'a> {
    ctx: Rc<Ctx<'a>>,
    model: String,
    top: bool,
    limited: bool,
}

impl<'a> SelectRef<'a> {
    /// The key of the model whose SQL contains this `SELECT`.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// A stable identity inside one resolver (the address of the syntax node).
    pub fn id(&self) -> usize {
        sqlutil::addr(self.ctx.select)
    }

    /// Whether this is the model's own final `SELECT`.
    pub fn is_top(&self) -> bool {
        self.top
    }

    pub fn select(&self) -> &'a Select {
        self.ctx.select
    }
}

/// Where a column leads.
#[derive(Clone)]
pub enum Resolved<'a> {
    /// An expression written in a `SELECT` (a projection item, or a `REPLACE` expression).
    Item {
        select: SelectRef<'a>,
        expr: &'a Expr,
        column: String,
    },
    /// A column of a table the project does not build: its meaning (`col:...`).
    Source { meaning: String },
    /// Not followable (a set operation, an `UNNEST`, a missing column), with the reason and the
    /// column's meaning when the table profile still knows it.
    Opaque {
        meaning: Option<String>,
        reason: String,
    },
}

/// The clause a row filter came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilterKind {
    Where,
    Having,
    Qualify,
    /// A condition of an `ON` clause that holds one side only.
    JoinOn,
    /// The existence condition of an inner join: rows without a match are dropped.
    InnerJoin,
}

/// One conjunct that limits the rows of a `SELECT`, with where it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeFilter {
    /// The conjunct over source columns (meaning text).
    pub text: String,
    /// The conjunct as written (printed), for finding its line.
    pub written: String,
    pub kind: FilterKind,
    /// The model whose SQL wrote the conjunct.
    pub origin_model: String,
}

/// The row filters of a `SELECT`, its own and every upstream one, and what could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeFacts {
    pub filters: Vec<ScopeFilter>,
    /// `(reason, model)`: a filter or a source whose rows could not be described.
    pub problems: Vec<(String, String)>,
}

/// What a `SELECT` groups by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupKeys {
    /// No `GROUP BY`.
    None,
    /// The keys as meaning text, in written order.
    Keys(Vec<String>),
    Unknown(String),
}

/// A join that can repeat rows of the side it joins to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinFact {
    /// The joined table, model or CTE.
    pub join: String,
    /// The columns of the joined side the join condition equates with the other side (lower case).
    pub keys: Vec<String>,
    /// `no_proven_unique_key`, `join_columns_do_not_cover_key`, `join_can_multiply_rows` or
    /// `not_a_plain_join`.
    pub reason: String,
    pub origin_model: String,
}

/// The table profile's resolver, for describing one column at a time.
pub struct MetricResolver<'a> {
    prof: Profiler<'a>,
    /// The last `UNION` reached with no branch chosen, and how many branches it has.
    pending: Option<(usize, usize)>,
    /// The `SELECT *`s the column looked up last was read through, outermost first.
    stars: Vec<SelectRef<'a>>,
}

/// Whether every operator of a set operation chain is `UNION`.
fn union_only(e: &SetExpr) -> bool {
    match e {
        SetExpr::SetOperation {
            op, left, right, ..
        } => *op == SetOperator::Union && union_only(left) && union_only(right),
        _ => true,
    }
}

fn opaque<'a>(reason: &str) -> Resolved<'a> {
    Resolved::Opaque {
        meaning: None,
        reason: reason.to_string(),
    }
}

impl<'a> MetricResolver<'a> {
    pub fn new(pipeline: &'a Pipeline, declared: &DeclaredGrains) -> Self {
        let mut prof = Profiler::new(pipeline, declared);
        prof.allow_clock = true;
        MetricResolver {
            prof,
            pending: None,
            stars: Vec::new(),
        }
    }

    /// Reads each `UNION` named by `choices` (`(union, branch)`, the union as
    /// [`Self::pending_union`] names it) as that one branch from now on, and no other one.
    pub fn choose_branches(&mut self, choices: &[(usize, usize)]) {
        self.prof.chosen = choices.iter().copied().collect();
        // meanings read through a union depend on the branch
        self.prof.attrs.clear();
        self.pending = None;
    }

    /// The last `UNION` a column led to (an [`Resolved::Opaque`] `set_operation`) with no branch
    /// chosen since [`Self::choose_branches`]: its identity and number of written branches.
    pub fn pending_union(&self) -> Option<(usize, usize)> {
        self.pending
    }

    /// The `SELECT *`s that the last [`Self::output`], [`Self::follow`] or [`Self::item`] read
    /// its column through, outermost first. None of them is the `select` of the result, so what
    /// their clauses say about the rows ([`Self::scope`], [`Self::fanout`]) has to be added to
    /// it.
    pub fn take_stars(&mut self) -> Vec<SelectRef<'a>> {
        std::mem::take(&mut self.stars)
    }

    /// Whether `expr` is the `NULL` of a branch that lacks the column, not one written in SQL.
    pub fn is_padding(expr: &Expr) -> bool {
        std::ptr::eq(expr, &PADDING)
    }

    pub fn pipeline(&self) -> &'a Pipeline {
        self.prof.p
    }

    /// The meaning of `column` of `model` as the table profile knows it (`None` when unknown).
    pub fn column_meaning(&mut self, model: &str, column: &str) -> Result<String, String> {
        let attr = self.prof.attr(model, column);
        match attr.meaning {
            Some(m) if attr.status == "known" => Ok(m),
            _ => Err(attr.reason.unwrap_or_else(|| "unknown".into())),
        }
    }

    /// The model's grain as the table profile derives or is told it (output column names).
    pub fn model_grain(&mut self, model: &str) -> Grain {
        self.prof.model_grain(model)
    }

    /// The grain of the rows `select` writes. A model's final `SELECT` takes the model's grain
    /// (declared or asserted ones included).
    pub fn grain(&mut self, select: &SelectRef<'a>) -> Grain {
        if select.top {
            self.prof.model_grain(&select.model)
        } else {
            let ctx = select.ctx.clone();
            self.prof.select_grain(&ctx)
        }
    }

    /// The declared type of a source column meaning (`col:<table>.<column>`), when the schema has
    /// it.
    pub fn column_type(&self, meaning: &str) -> Option<String> {
        let (table, column) = meaning.strip_prefix("col:")?.rsplit_once('.')?;
        self.prof
            .p
            .schema_columns(table)?
            .iter()
            .find(|(name, kind)| name.eq_ignore_ascii_case(column) && !kind.is_empty())
            .map(|(_, kind)| kind.to_ascii_uppercase())
    }

    // ------------------------------------------------------------ locating

    /// The `SELECT` item that writes `column` of `model`.
    pub fn output(&mut self, model: &str, column: &str) -> Resolved<'a> {
        self.stars.clear();
        self.output_through(model, column)
    }

    fn output_through(&mut self, model: &str, column: &str) -> Resolved<'a> {
        let name = column.to_lowercase();
        let pipeline: &'a Pipeline = self.prof.p;
        let Some(m) = pipeline.models.get(model) else {
            return opaque("unknown_model");
        };
        if pipeline.analysis().ends_at(model, &name) {
            return Resolved::Source {
                meaning: format!("col:{model}.{name}"),
            };
        }
        if !m.is_query() {
            return opaque("not_a_query");
        }
        let Some(query) = pipeline.model_query(model) else {
            return opaque("unparsed");
        };
        let env = Rc::new(Scope::default());
        self.item_in_query(QRef::Query(query), &env, model, &name, true)
    }

    fn select_of_query(
        &mut self,
        q: QRef<'a>,
        env: &Rc<Scope<'a>>,
        model: &str,
        top: bool,
    ) -> Result<SelectRef<'a>, String> {
        let (body, env, limited) = unwrap(q, env);
        match body {
            Body::Select(s) => Ok(SelectRef {
                ctx: self.prof.ctx(s, &env),
                model: model.to_string(),
                top,
                limited,
            }),
            Body::SetOp(op) => {
                let id = sqlutil::addr(op);
                let parts = branches(op);
                match self
                    .prof
                    .chosen
                    .get(&id)
                    .and_then(|&i| parts.get(i).copied())
                {
                    Some(branch) => {
                        let mut select = self.select_of_query(branch, &env, model, false)?;
                        select.limited |= limited;
                        Ok(select)
                    }
                    None => {
                        if union_only(op) {
                            self.pending = Some((id, parts.len()));
                        }
                        Err("set_operation".into())
                    }
                }
            }
            Body::Unsupported => Err("unsupported_query".into()),
        }
    }

    fn item_in_query(
        &mut self,
        q: QRef<'a>,
        env: &Rc<Scope<'a>>,
        model: &str,
        name: &str,
        top: bool,
    ) -> Resolved<'a> {
        if let (Body::SetOp(op), inner, limited) = unwrap(q, env) {
            let before = self.stars.len();
            let mut found = self.item_in_set(op, &inner, model, name);
            for star in self.stars.iter_mut().skip(before) {
                star.limited |= limited;
            }
            match &mut found {
                Resolved::Item { select, .. } => select.limited |= limited,
                Resolved::Opaque { meaning, reason } if top && reason == "set_operation" => {
                    *meaning = self.prof.column_meaning_of(model, name);
                }
                _ => {}
            }
            return found;
        }
        match self.select_of_query(q, env, model, top) {
            Ok(select) => self.item_in_select(&select, name),
            Err(reason) => opaque(&reason),
        }
    }

    /// `name` in a set operation: the item of the chosen branch of a `UNION`, else why it is not
    /// followed.
    fn item_in_set(
        &mut self,
        op: &'a SetExpr,
        env: &Rc<Scope<'a>>,
        model: &str,
        name: &str,
    ) -> Resolved<'a> {
        let sources = match self.prof.set_sources(op, env, name) {
            Ok(sources) if union_only(op) => sources,
            Err(reason) if reason == "by_name_set_operation" => return opaque(&reason),
            _ => return opaque("set_operation"),
        };
        let id = sqlutil::addr(op);
        let Some(&chosen) = self.prof.chosen.get(&id) else {
            self.pending = Some((id, sources.len()));
            return opaque("set_operation");
        };
        match sources.into_iter().nth(chosen) {
            Some((branch, Some(column))) => self.item_in_query(branch, env, model, &column, false),
            Some((branch, None)) => match self.select_of_query(branch, env, model, false) {
                Ok(select) => Resolved::Item {
                    select,
                    expr: &PADDING,
                    column: name.to_string(),
                },
                Err(reason) => opaque(&reason),
            },
            None => opaque("set_operation"),
        }
    }

    fn item_in_select(&mut self, select: &SelectRef<'a>, name: &str) -> Resolved<'a> {
        let ctx = select.ctx.clone();
        if let Some(expr) = unnamed_item(&ctx, name) {
            return Resolved::Item {
                select: select.clone(),
                expr,
                column: name.to_string(),
            };
        }
        for (outname, proj) in &ctx.projs {
            if outname == name {
                if let Proj::Expr(expr) = proj {
                    return Resolved::Item {
                        select: select.clone(),
                        expr,
                        column: name.to_string(),
                    };
                }
            }
        }
        for (_, proj) in &ctx.projs {
            let Proj::Star { qualifier, options } = proj else {
                continue;
            };
            if options
                .except
                .iter()
                .any(|c| c.value.eq_ignore_ascii_case(name))
            {
                continue;
            }
            if let Some(r) = options.replace.iter().find(|r| {
                r.alias
                    .as_ref()
                    .is_some_and(|a| a.value.eq_ignore_ascii_case(name))
            }) {
                return Resolved::Item {
                    select: select.clone(),
                    expr: &r.expr,
                    column: name.to_string(),
                };
            }
            self.stars.push(select.clone());
            if !qualifier.is_empty() {
                let Some(src) = ctx.by_alias(qualifier).cloned() else {
                    return opaque("unknown_qualifier");
                };
                return self.item_in_src(select, &src, name);
            }
            if ctx.srcs.len() == 1 {
                let src = ctx.srcs[0].clone();
                return self.item_in_src(select, &src, name);
            }
            return match self.prof.locate_src(&ctx, name) {
                Ok(src) => self.item_in_src(select, &src, name),
                Err(reason) => Resolved::Opaque {
                    meaning: None,
                    reason,
                },
            };
        }
        opaque("unknown_column")
    }

    fn item_in_src(&mut self, parent: &SelectRef<'a>, src: &Src<'a>, name: &str) -> Resolved<'a> {
        match src.kind {
            SrcKind::Table => Resolved::Source {
                meaning: format!("col:{}.{}", src.key, name),
            },
            SrcKind::Model => {
                let found = self.output_through(&src.key, name);
                if let Resolved::Opaque {
                    meaning: None,
                    reason,
                } = found
                {
                    return Resolved::Opaque {
                        meaning: self.prof.src_col(src, name).ok(),
                        reason,
                    };
                }
                found
            }
            SrcKind::Query => match src.query {
                Some(q) => {
                    let env = src.env.clone().unwrap_or_default();
                    self.item_in_query(QRef::Query(q), &env, &parent.model, name, false)
                }
                None => opaque("unsupported_source"),
            },
            SrcKind::Opaque => opaque("unsupported_source"),
        }
    }

    /// Where the column reference `column`, written in `select`, leads.
    pub fn follow(&mut self, select: &SelectRef<'a>, column: &Expr) -> Resolved<'a> {
        self.stars.clear();
        let ctx = select.ctx.clone();
        let Some(parts) = column_parts(column.unnested()) else {
            return opaque("unsupported_expression");
        };
        let names: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        let (src, name) = match names.len() {
            1 => {
                if ctx.srcs.is_empty() {
                    return opaque("unknown_column");
                }
                if ctx.srcs.len() == 1 {
                    (ctx.srcs[0].clone(), names[0].clone())
                } else {
                    match self.prof.locate_src(&ctx, &names[0]) {
                        Ok(src) => (src, names[0].clone()),
                        Err(reason) => {
                            return Resolved::Opaque {
                                meaning: None,
                                reason,
                            }
                        }
                    }
                }
            }
            2 => match ctx.by_alias(&names[0]).cloned() {
                Some(src) => (src, names[1].clone()),
                None => return self.leaf(column, &ctx),
            },
            _ => return self.leaf(column, &ctx),
        };
        self.item_in_src(select, &src, &name)
    }

    fn leaf(&mut self, column: &Expr, ctx: &Rc<Ctx<'a>>) -> Resolved<'a> {
        match self.prof.col_meaning(column.unnested(), ctx, false, 0) {
            Ok(meaning) => Resolved::Source { meaning },
            Err(reason) => Resolved::Opaque {
                meaning: None,
                reason,
            },
        }
    }

    // ------------------------------------------------------------- meaning

    /// `expr` as written in `select`, with every column replaced by its meaning.
    pub fn meaning(&mut self, select: &SelectRef<'a>, expr: &Expr) -> Result<String, String> {
        let ctx = select.ctx.clone();
        self.prof.render_meaning(expr, &ctx, 0)
    }

    /// A condition as written in `select`, over source columns. With `allow_alias` an output
    /// alias of the `SELECT` may stand in it, as in `HAVING`.
    pub fn predicate(
        &mut self,
        select: &SelectRef<'a>,
        expr: &Expr,
        allow_alias: bool,
    ) -> Result<String, String> {
        let ctx = select.ctx.clone();
        let (kind, text) = self.prof.render(expr, &ctx, allow_alias, 0)?;
        if matches!(kind.as_str(), "col" | "agg" | "window" | "expr") {
            Ok(text)
        } else {
            Ok(format!("const:{text}"))
        }
    }

    /// The named output of `select` (a written expression, or where a `*` leads).
    pub fn item(&mut self, select: &SelectRef<'a>, name: &str) -> Resolved<'a> {
        self.stars.clear();
        self.item_in_select(select, &name.to_lowercase())
    }

    // --------------------------------------------------------------- scope

    /// Every conjunct that limits the rows `select` reads, its own and every upstream one, each
    /// with the model that wrote it, and what could not be read.
    pub fn scope(&mut self, select: &SelectRef<'a>) -> ScopeFacts {
        let mut out = ScopeFacts::default();
        let mut path = BTreeSet::new();
        self.scope_into(select, &mut out, &mut path);
        out
    }

    fn scope_into(
        &mut self,
        select: &SelectRef<'a>,
        out: &mut ScopeFacts,
        path: &mut BTreeSet<usize>,
    ) {
        let model = select.model.clone();
        let problem = |reason: &str, out: &mut ScopeFacts| {
            out.problems.push((reason.to_string(), model.clone()));
        };
        if !self.prof.enter() {
            self.prof.leave();
            problem("too_deep", out);
            return;
        }
        if !path.insert(select.id()) {
            self.prof.leave();
            problem("recursive_cte", out);
            return;
        }
        self.scope_select(select, out, path);
        path.remove(&select.id());
        self.prof.leave();
    }

    fn scope_select(
        &mut self,
        select: &SelectRef<'a>,
        out: &mut ScopeFacts,
        path: &mut BTreeSet<usize>,
    ) {
        let ctx = select.ctx.clone();
        let model = select.model.clone();
        let clause = &ctx.select;
        if select.limited {
            out.problems.push(("limit".into(), model.clone()));
        }
        if self
            .prof
            .p
            .models
            .get(&model)
            .is_some_and(|m| !m.masked_expressions.is_empty())
        {
            out.problems
                .push(("masked_expression".into(), model.clone()));
        }
        for (expr, kind, label) in [
            (&clause.where_clause, FilterKind::Where, "where"),
            (&clause.having, FilterKind::Having, "having"),
            (&clause.qualify, FilterKind::Qualify, "qualify"),
        ] {
            for conjunct in split_and_opt(expr.as_ref()) {
                match self.prof.filter_text(conjunct, &ctx) {
                    Ok(text) => out.filters.push(ScopeFilter {
                        text,
                        written: expr_to_sql(conjunct),
                        kind,
                        origin_model: model.clone(),
                    }),
                    Err(reason) => out
                        .problems
                        .push((format!("{label}_filter_{reason}"), model.clone())),
                }
            }
        }
        let preserving = ctx.joins.iter().any(|j| {
            matches!(j, Some(JoinRef::Join(j)) if matches!(j.kind, JoinKind::Right | JoinKind::Full))
        });
        if preserving {
            out.problems
                .push(("right_or_full_join".into(), model.clone()));
        }
        for index in 0..ctx.srcs.len() {
            let src = ctx.srcs[index].clone();
            let join = ctx.joins[index];
            let left = matches!(join, Some(JoinRef::Join(j)) if j.kind == JoinKind::Left);
            if preserving || left {
                continue;
            }
            self.inherited(select, &src, out, path);
            if let Some(JoinRef::Join(j)) = join {
                self.join_conditions(select, index, j, out);
            }
        }
        if ctx.srcs.iter().any(|s| s.sampled) {
            out.problems.push(("sampling".into(), model));
        }
    }

    fn inherited(
        &mut self,
        parent: &SelectRef<'a>,
        src: &Src<'a>,
        out: &mut ScopeFacts,
        path: &mut BTreeSet<usize>,
    ) {
        let found = match src.kind {
            SrcKind::Table => return,
            SrcKind::Opaque => Err("unsupported_source".to_string()),
            SrcKind::Model => {
                let pipeline: &'a Pipeline = self.prof.p;
                match (
                    pipeline.models.get(&src.key).is_some_and(|m| m.is_query()),
                    pipeline.model_query(&src.key),
                ) {
                    (true, Some(query)) => {
                        let env = Rc::new(Scope::default());
                        self.select_of_query(QRef::Query(query), &env, &src.key, true)
                    }
                    (true, None) => Err("unparsed".into()),
                    _ => Err("not_a_query".into()),
                }
            }
            SrcKind::Query => match src.query {
                Some(q) => {
                    let env = src.env.clone().unwrap_or_default();
                    self.select_of_query(QRef::Query(q), &env, &parent.model, false)
                }
                None => Err("unsupported_source".into()),
            },
        };
        match found {
            Ok(select) => self.scope_into(&select, out, path),
            Err(reason) => {
                let origin = if src.kind == SrcKind::Model {
                    src.key.clone()
                } else {
                    parent.model.clone()
                };
                out.problems.push((reason, origin));
            }
        }
    }

    /// The conditions an inner (or comma) join adds: one-sided conjuncts as filters, and the
    /// cross-side conjuncts as one existence condition.
    fn join_conditions(
        &mut self,
        select: &SelectRef<'a>,
        index: usize,
        join: &'a Join,
        out: &mut ScopeFacts,
    ) {
        let ctx = select.ctx.clone();
        let model = select.model.clone();
        let mut cross: Vec<String> = Vec::new();
        match &join.constraint {
            JoinConstraint::On(on) => {
                for conjunct in split_and(on) {
                    let one_sided = self.sides(&ctx, conjunct).is_some_and(|s| s.len() <= 1);
                    match self.prof.filter_text(conjunct, &ctx) {
                        Ok(text) if one_sided => out.filters.push(ScopeFilter {
                            text,
                            written: expr_to_sql(conjunct),
                            kind: FilterKind::JoinOn,
                            origin_model: model.clone(),
                        }),
                        Ok(text) => cross.push(text),
                        Err(reason) => out
                            .problems
                            .push((format!("join_filter_{reason}"), model.clone())),
                    }
                }
            }
            JoinConstraint::Using(cols) if !cols.is_empty() => {
                if index != 1 {
                    out.problems
                        .push(("join_using_ambiguous_column".into(), model.clone()));
                } else {
                    let prior = ctx.srcs[0].clone();
                    let this = ctx.srcs[index].clone();
                    for ident in cols {
                        let name = ident.value.to_lowercase();
                        match (
                            self.prof.src_col(&prior, &name),
                            self.prof.src_col(&this, &name),
                        ) {
                            (Ok(l), Ok(r)) => {
                                let mut vars = Vars::new();
                                let e = Expr::binary(vars.var(l), BinaryOperator::Eq, vars.var(r));
                                cross.push(vars.canon_sql(&e));
                            }
                            (Err(e), _) | (_, Err(e)) => {
                                out.problems
                                    .push((format!("join_using_{e}"), model.clone()));
                                break;
                            }
                        }
                    }
                }
            }
            _ => {
                if join.natural {
                    out.problems.push(("natural_join".into(), model.clone()));
                }
            }
        }
        if !cross.is_empty() {
            cross.sort();
            cross.dedup();
            out.filters.push(ScopeFilter {
                text: format!("EXISTS_MATCH({})", cross.join(" AND ")),
                written: expr_to_sql(match &join.constraint {
                    JoinConstraint::On(on) => on,
                    _ => &Expr::Literal(Literal::Bool(true)),
                }),
                kind: FilterKind::InnerJoin,
                origin_model: model,
            });
        }
    }

    /// The sources (by position) a conjunct reads; `None` when a column cannot be placed.
    fn sides(&self, ctx: &Rc<Ctx<'a>>, conjunct: &Expr) -> Option<BTreeSet<usize>> {
        let mut found = BTreeSet::new();
        for column in sqlutil::columns_of(conjunct) {
            let parts = column_parts(column)?;
            if parts.len() < 2 {
                return None;
            }
            let alias = parts[0].to_lowercase();
            let index = ctx
                .srcs
                .iter()
                .position(|s| !s.alias.is_empty() && s.alias == alias)?;
            found.insert(index);
        }
        Some(found)
    }

    // ------------------------------------------------------------- grouping

    /// What `select` groups by, as meaning text.
    pub fn group_keys(&mut self, select: &SelectRef<'a>) -> GroupKeys {
        let ctx = select.ctx.clone();
        let Some(group) = &ctx.select.group_by else {
            return GroupKeys::None;
        };
        let exprs: Vec<&Expr> = match group {
            GroupBy::All => ctx
                .projs
                .iter()
                .filter_map(|(_, p)| match p {
                    Proj::Expr(e) if !has_aggregate(e) => Some(*e),
                    _ => None,
                })
                .collect(),
            GroupBy::Items(items) => {
                let mut exprs = Vec::new();
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => exprs.push(e),
                        _ => return GroupKeys::Unknown("grouping_sets".into()),
                    }
                }
                exprs
            }
        };
        let mut keys = Vec::new();
        for expr in exprs {
            let expr = expr.unnested();
            let target = match expr {
                Expr::Literal(Literal::Int(text)) => {
                    let position = text.parse::<usize>().ok().and_then(|p| p.checked_sub(1));
                    match position.and_then(|p| ctx.projs.get(p)) {
                        Some((_, Proj::Expr(e))) => *e,
                        _ => return GroupKeys::Unknown("group_by_position".into()),
                    }
                }
                other => other,
            };
            match self.prof.render(target, &ctx, true, 0) {
                Ok((kind, text)) => {
                    keys.push(if matches!(kind.as_str(), "col" | "agg" | "window") {
                        text
                    } else {
                        format!("{kind}:{text}")
                    })
                }
                Err(reason) => return GroupKeys::Unknown(reason),
            }
        }
        GroupKeys::Keys(keys)
    }

    // -------------------------------------------------------------- fan-out

    /// The joins between the rows `select` reads and its output whose joined side has no proven
    /// unique key on the join columns, including those of the sources it reads from the first
    /// `FROM` item (a CTE or model): repeated rows there reach the aggregate too.
    pub fn fanout(&mut self, select: &SelectRef<'a>) -> Vec<JoinFact> {
        let mut out = Vec::new();
        let mut path = BTreeSet::new();
        self.fanout_into(select, &mut out, &mut path);
        out
    }

    fn fanout_into(
        &mut self,
        select: &SelectRef<'a>,
        out: &mut Vec<JoinFact>,
        path: &mut BTreeSet<usize>,
    ) {
        if !self.prof.enter() {
            self.prof.leave();
            return;
        }
        if path.insert(select.id()) {
            let ctx = select.ctx.clone();
            for index in 1..ctx.srcs.len() {
                if let Some(reason) = self.prof.fan_out_kind(&ctx, index) {
                    let src = &ctx.srcs[index];
                    let join = if src.label.is_empty() {
                        src.alias.clone()
                    } else {
                        src.label.clone()
                    };
                    out.push(JoinFact {
                        join,
                        keys: reason.keys.clone(),
                        reason: reason.kind.to_string(),
                        origin_model: select.model.clone(),
                    });
                }
            }
            if let Some(base) = ctx.srcs.first().cloned() {
                let next = match base.kind {
                    SrcKind::Model => {
                        let pipeline: &'a Pipeline = self.prof.p;
                        match pipeline.model_query(&base.key) {
                            Some(query) if pipeline.models[&base.key].is_query() => {
                                let env = Rc::new(Scope::default());
                                self.select_of_query(QRef::Query(query), &env, &base.key, true)
                                    .ok()
                            }
                            _ => None,
                        }
                    }
                    SrcKind::Query => base.query.and_then(|q| {
                        let env = base.env.clone().unwrap_or_default();
                        self.select_of_query(QRef::Query(q), &env, &select.model, false)
                            .ok()
                    }),
                    _ => None,
                };
                if let Some(next) = next {
                    self.fanout_into(&next, out, path);
                }
            }
            path.remove(&select.id());
        }
        self.prof.leave();
    }
}

impl<'a> Profiler<'a> {
    /// The meaning of an output column of a model whose body is a set operation.
    fn column_meaning_of(&mut self, model: &str, name: &str) -> Option<String> {
        let attr = self.attr(model, name);
        if attr.is_known() {
            attr.meaning
        } else {
            None
        }
    }
}
