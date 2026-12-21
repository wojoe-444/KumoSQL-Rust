//! Reads a metric definition off the resolved `SELECT` item of a column.
//!
//! The written expression is taken apart layer by layer (rounding, constant scale and offset,
//! `COALESCE` defaults, a division, an aggregate with its inner condition), and every piece that
//! names data (the measure, a predicate, a group key) is resolved to source columns by the table
//! profile's resolver, so the same logic written two ways reads the same.

use std::collections::HashMap;
use std::rc::Rc;

use kumosql_pipeline::sqlutil::{base_function_name, column_parts, has_aggregate, has_window};
use kumosql_pipeline::table_profile::{
    meaning_columns, normal_meaning, FilterKind, GroupKeys, MetricResolver, Resolved, SelectRef,
};
use kumosql_pipeline::Pipeline;
use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;

use super::definition::*;
use super::locate::Locator;
use super::predicate::{clauses_of, is_time_clause};
use super::rational::{literal_value, Rat};
use super::MetricDefinitionOptions;

/// How many columns a definition is followed through before it is called too deep.
const MAX_DEPTH: usize = 12;
/// The most `UNION` branches one column is read as separately.
const MAX_BRANCHES: usize = 128;

/// What is known about the rows a `SELECT` reads, shared by every column it writes.
struct SelectFacts {
    scope: Vec<ScopedPredicate>,
    time: Vec<ScopedPredicate>,
    fanout: Vec<FanoutRisk>,
    unresolved: Vec<Unresolved>,
}

/// The wrappers around the core of an expression, outermost first:
/// `rounding(multiplier * core + offset)`, with a default for a `NULL` core.
struct Layers {
    mult: Rat,
    off: Rat,
    rounding: Option<Rounding>,
    /// `(literal, is_zero)` of `COALESCE(core, literal)`.
    default: Option<(String, bool)>,
    affine: bool,
    default_before_affine: bool,
    default_before_round: bool,
}

impl Layers {
    fn new() -> Self {
        Layers {
            mult: Rat::ONE,
            off: Rat::ZERO,
            rounding: None,
            default: None,
            affine: false,
            default_before_affine: false,
            default_before_round: false,
        }
    }

    fn is_identity(&self) -> bool {
        self.mult.is_one()
            && self.off.is_zero()
            && self.rounding.is_none()
            && self.default.is_none()
    }

    fn default_is_zero(&self) -> bool {
        self.default.as_ref().is_some_and(|d| d.1)
    }
}

struct RatioShape<'e> {
    numerator: &'e Expr,
    denominator: &'e Expr,
    zero: ZeroDenominator,
}

enum Else {
    Null,
    Zero,
    Other,
}

pub(crate) struct Deriver<'a> {
    resolver: MetricResolver<'a>,
    locator: Locator<'a>,
    facts: HashMap<usize, Rc<SelectFacts>>,
}

fn sort_scoped(list: &mut Vec<ScopedPredicate>) {
    list.sort_by(|a, b| {
        (&a.predicate, a.origin, &a.origin_model).cmp(&(&b.predicate, b.origin, &b.origin_model))
    });
    list.dedup_by(|a, b| {
        a.predicate == b.predicate && a.origin == b.origin && a.origin_model == b.origin_model
    });
}

fn sort_fanout(list: &mut Vec<FanoutRisk>) {
    list.sort_by(|a, b| {
        (&a.join, &a.origin_model, &a.reason, &a.keys).cmp(&(
            &b.join,
            &b.origin_model,
            &b.reason,
            &b.keys,
        ))
    });
    list.dedup_by(|a, b| {
        a.join == b.join
            && a.origin_model == b.origin_model
            && a.reason == b.reason
            && a.keys == b.keys
    });
}

fn sort_unresolved(list: &mut Vec<Unresolved>) {
    list.sort();
    list.dedup();
}

fn unresolved(part: &str, reason: impl Into<String>) -> Unresolved {
    Unresolved {
        part: part.to_string(),
        reason: reason.into(),
    }
}

fn expr_args(f: &Function) -> Option<Vec<&Expr>> {
    f.args
        .iter()
        .map(|a| match a {
            FunctionArg::Expr(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn is_null_literal(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Null))
}

/// `IF(p, a, b)` and `CASE WHEN p THEN a [ELSE b] END` with one branch.
fn cond_form(e: &Expr) -> Option<(&Expr, &Expr, Option<&Expr>)> {
    match e.unnested() {
        Expr::Function(f) if f.upper_name() == "IF" && f.over.is_none() => {
            let args = expr_args(f)?;
            (args.len() == 3).then(|| (args[0], args[1], Some(args[2])))
        }
        Expr::Case {
            operand: None,
            branches,
            else_result,
        } if branches.len() == 1 => Some((
            &branches[0].condition,
            &branches[0].result,
            else_result.as_deref(),
        )),
        _ => None,
    }
}

fn else_kind(els: Option<&Expr>) -> Else {
    match els {
        None => Else::Null,
        Some(e) if is_null_literal(e) => Else::Null,
        Some(e) if literal_value(e).is_some_and(Rat::is_zero) => Else::Zero,
        Some(_) => Else::Other,
    }
}

/// The text of a literal default: exact for numbers.
fn default_literal(e: &Expr) -> Option<(String, bool)> {
    let u = e.unnested();
    if let Some(v) = literal_value(u) {
        return Some((v.text(), v.is_zero()));
    }
    match u {
        Expr::Literal(Literal::Null) => None,
        Expr::Literal(l @ (Literal::String(_) | Literal::Bool(_))) => {
            Some((expr_to_sql(&Expr::Literal(l.clone())), false))
        }
        _ => None,
    }
}

/// `COALESCE(x, literal)` / `IFNULL(x, literal)`: `(x, literal)`.
fn coalesce_parts(e: &Expr) -> Option<(&Expr, (String, bool))> {
    let Expr::Function(f) = e.unnested() else {
        return None;
    };
    if f.over.is_some() || !matches!(f.upper_name().as_str(), "COALESCE" | "IFNULL") {
        return None;
    }
    let args = expr_args(f)?;
    if args.len() != 2 || matches!(args[0].unnested(), Expr::Literal(_)) {
        return None;
    }
    Some((args[0], default_literal(args[1])?))
}

/// `NULLIF(b, 0)`: `b`.
fn nullif_zero(e: &Expr) -> Option<&Expr> {
    let Expr::Function(f) = e.unnested() else {
        return None;
    };
    if f.upper_name() != "NULLIF" {
        return None;
    }
    let args = expr_args(f)?;
    (args.len() == 2 && literal_value(args[1]).is_some_and(Rat::is_zero)).then(|| args[0])
}

fn is_safe_divide(f: &Function) -> bool {
    matches!(f.upper_name().as_str(), "SAFE_DIVIDE" | "SAFE.DIVIDE")
}

/// A division that gives `NULL` instead of an error for a zero denominator.
fn is_null_on_zero_division(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Function(f) => is_safe_divide(f),
        Expr::BinaryOp {
            op: BinaryOperator::Divide,
            right,
            ..
        } => nullif_zero(right).is_some(),
        _ => false,
    }
}

/// Multiplications and divisions by constants stripped from `e`: `(core, factor)`.
fn pull_factor(e: &Expr) -> (&Expr, Rat) {
    let mut factor = Rat::ONE;
    let mut current = e.unnested();
    loop {
        let Expr::BinaryOp { left, op, right } = current else {
            return (current, factor);
        };
        let step = match op {
            BinaryOperator::Multiply => match (literal_value(left), literal_value(right)) {
                (Some(k), None) => Some((k, &**right)),
                (None, Some(k)) => Some((k, &**left)),
                _ => None,
            },
            BinaryOperator::Divide => match (literal_value(left), literal_value(right)) {
                (None, Some(k)) if !k.is_zero() => k.recip().map(|r| (r, &**left)),
                _ => None,
            },
            _ => None,
        };
        let Some((k, next)) = step else {
            return (current, factor);
        };
        let Some(next_factor) = factor.mul(k) else {
            return (current, factor);
        };
        if next_factor.is_zero() {
            return (current, factor);
        }
        factor = next_factor;
        current = next.unnested();
    }
}

fn select_has_aggregate(sel: &SelectRef<'_>) -> bool {
    sel.select()
        .projection
        .iter()
        .any(|item| matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(expr)))
}

fn strip_const(text: String) -> String {
    match text.strip_prefix("const:") {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

impl<'a> Deriver<'a> {
    pub fn new(pipeline: &'a Pipeline, options: &MetricDefinitionOptions) -> Self {
        Deriver {
            resolver: MetricResolver::new(pipeline, &options.declared_grains),
            locator: Locator::new(pipeline),
            facts: HashMap::new(),
        }
    }

    /// The definition of `column` of the model with key `model`.
    pub fn describe(&mut self, model: &str, column: &str) -> MetricDefinition {
        if column == "*" {
            let mut def = MetricDefinition::new(model, column);
            def.unresolved.push(unresolved(
                "column",
                "unexpanded_star: give a schema so the columns are known",
            ));
            return def;
        }
        let found = self.resolver.output(model, column);
        let stars = self.resolver.take_stars();
        let mut def = match found {
            Resolved::Item { select, expr, .. } => {
                self.def_of(&select, expr, model, column, 0, false)
            }
            Resolved::Source { meaning } => {
                let mut def = MetricDefinition::new(model, column);
                def.measure = Some(self.measure_from_text(&meaning));
                def.grain = MetricGrain::Unknown("select_star".into());
                def
            }
            Resolved::Opaque { meaning, reason } => {
                let mut def = MetricDefinition::new(model, column);
                if let Some(m) = meaning {
                    def.measure = Some(self.measure_from_text(&m));
                }
                def.unresolved.push(unresolved("column", reason));
                def
            }
        };
        self.add_star_facts(&stars, &mut def);
        def
    }

    /// Adds what the `SELECT *`s a column was read through say about its rows: their filters,
    /// joins and whatever of them could not be read. A column such a `SELECT` names instead gets
    /// the same from [`Self::def_of`].
    fn add_star_facts(&mut self, stars: &[SelectRef<'a>], def: &mut MetricDefinition) {
        for star in stars {
            let facts = self.facts(star);
            def.row_scope.extend(facts.scope.iter().cloned());
            def.time_window.extend(facts.time.iter().cloned());
            def.fanout_risk.extend(facts.fanout.iter().cloned());
            def.unresolved.extend(facts.unresolved.iter().cloned());
        }
        sort_scoped(&mut def.row_scope);
        sort_scoped(&mut def.time_window);
        sort_fanout(&mut def.fanout_risk);
        sort_unresolved(&mut def.unresolved);
    }

    // ------------------------------------------------------ union branches

    /// The definition of `column` once per branch of the `UNION` it is passed through from, in
    /// written order; one definition when there is none.
    pub fn describe_branches(&mut self, model: &str, column: &str) -> Vec<MetricDefinition> {
        let mut out = Vec::new();
        let mut waiting: Vec<Vec<(usize, usize)>> = vec![Vec::new()];
        while let Some(choices) = waiting.pop() {
            self.choose(&choices);
            match self.union_of(model, column) {
                Some((union, count)) if waiting.len() + out.len() + count <= MAX_BRANCHES => {
                    waiting.extend((0..count).rev().map(|branch| {
                        let mut next = choices.clone();
                        next.push((union, branch));
                        next
                    }));
                }
                // Too many to list: the column as a whole.
                Some(_) => {
                    self.choose(&[]);
                    return vec![self.describe(model, column)];
                }
                None => out.push(self.describe(model, column)),
            }
        }
        out
    }

    fn choose(&mut self, choices: &[(usize, usize)]) {
        self.resolver.choose_branches(choices);
        // the rows of a `SELECT` over a union depend on the branch
        self.facts.clear();
    }

    /// The `UNION` with no branch chosen yet that `column` of `model` is passed through from.
    fn union_of(&mut self, model: &str, column: &str) -> Option<(usize, usize)> {
        let mut found = self.resolver.output(model, column);
        for _ in 0..MAX_DEPTH {
            match found {
                Resolved::Item { select, expr, .. } => {
                    let core = self.peel(expr, &mut Layers::new()).unnested();
                    column_parts(core)?;
                    found = self.resolver.follow(&select, core);
                }
                Resolved::Opaque { reason, .. } if reason == "set_operation" => {
                    return self.resolver.pending_union();
                }
                _ => return None,
            }
        }
        None
    }

    // ------------------------------------------------------- select facts

    fn facts(&mut self, sel: &SelectRef<'a>) -> Rc<SelectFacts> {
        if let Some(found) = self.facts.get(&sel.id()) {
            return found.clone();
        }
        let scope = self.resolver.scope(sel);
        let mut predicates = Vec::new();
        let mut time = Vec::new();
        for filter in &scope.filters {
            let origin = match filter.kind {
                FilterKind::Where => PredicateOrigin::Where,
                FilterKind::Having => PredicateOrigin::Having,
                FilterKind::Qualify => PredicateOrigin::Qualify,
                FilterKind::JoinOn => PredicateOrigin::JoinOn,
                FilterKind::InnerJoin => PredicateOrigin::InnerJoin,
            };
            let location = self.locator.find(&filter.origin_model, &filter.written);
            for clause in clauses_of(&filter.text) {
                if clause.text == "TRUE" {
                    continue;
                }
                let predicate = ScopedPredicate {
                    predicate: clause.text.clone(),
                    origin,
                    origin_model: filter.origin_model.clone(),
                    location: location.clone(),
                };
                let resolver = &self.resolver;
                if is_time_clause(&clause, &|c| resolver.column_type(c)) {
                    time.push(predicate);
                } else {
                    predicates.push(predicate);
                }
            }
        }
        sort_scoped(&mut predicates);
        sort_scoped(&mut time);
        let mut problems: Vec<Unresolved> = scope
            .problems
            .iter()
            .map(|(reason, model)| unresolved("row_scope", format!("{reason} (in {model})")))
            .collect();
        sort_unresolved(&mut problems);
        let mut fanout: Vec<FanoutRisk> = Vec::new();
        for fact in self.resolver.fanout(sel) {
            let short = fact
                .join
                .rsplit('.')
                .next()
                .unwrap_or(&fact.join)
                .to_string();
            let location = self.locator.find_any(
                &fact.origin_model,
                &[format!("JOIN {}", fact.join), format!("JOIN {short}")],
            );
            fanout.push(FanoutRisk {
                join: fact.join,
                keys: fact.keys,
                origin_model: fact.origin_model,
                reason: fact.reason,
                location,
            });
        }
        sort_fanout(&mut fanout);
        let facts = Rc::new(SelectFacts {
            scope: predicates,
            time,
            fanout,
            unresolved: problems,
        });
        self.facts.insert(sel.id(), facts.clone());
        facts
    }

    // ---------------------------------------------------------------- grain

    fn grain_for(
        &mut self,
        sel: &SelectRef<'a>,
        aggregated: bool,
    ) -> (MetricGrain, Option<Unresolved>) {
        match self.resolver.group_keys(sel) {
            GroupKeys::Keys(keys) => {
                let mut keys: Vec<String> = keys
                    .into_iter()
                    .map(|m| normal_meaning(Some(&m)).unwrap_or(m))
                    .collect();
                keys.sort();
                keys.dedup();
                (MetricGrain::Keys(keys), None)
            }
            GroupKeys::Unknown(reason) => (
                MetricGrain::Unknown(reason.clone()),
                Some(unresolved("grain", reason)),
            ),
            GroupKeys::None => {
                if aggregated || select_has_aggregate(sel) {
                    (MetricGrain::Table, None)
                } else {
                    (self.row_grain(sel), None)
                }
            }
        }
    }

    /// The grain of a `SELECT` that does not aggregate: the table profile's grain, as meanings.
    fn row_grain(&mut self, sel: &SelectRef<'a>) -> MetricGrain {
        let grain = self.resolver.grain(sel);
        if !grain.known() {
            return MetricGrain::Unknown(grain.reason.unwrap_or_else(|| "grain_unknown".into()));
        }
        let mut keys = Vec::new();
        for name in &grain.keys {
            let meaning = match self.resolver.item(sel, name) {
                Resolved::Item { select, expr, .. } => self.resolver.meaning(&select, expr),
                Resolved::Source { meaning } => Ok(meaning),
                Resolved::Opaque {
                    meaning: Some(m), ..
                } => Ok(m),
                Resolved::Opaque { reason, .. } => Err(reason),
            };
            match meaning {
                Ok(m) => keys.push(normal_meaning(Some(&m)).unwrap_or(m)),
                Err(reason) => return MetricGrain::Unknown(format!("grain_key_{name}: {reason}")),
            }
        }
        keys.sort();
        keys.dedup();
        MetricGrain::Keys(keys)
    }

    // ----------------------------------------------------------- the column

    fn def_of(
        &mut self,
        sel: &SelectRef<'a>,
        expr: &'a Expr,
        model: &str,
        column: &str,
        depth: usize,
        side: bool,
    ) -> MetricDefinition {
        let mut def = MetricDefinition::new(model, column);
        if depth > MAX_DEPTH {
            def.unresolved.push(unresolved("column", "too_deep"));
            return def;
        }
        let facts = self.facts(sel);
        def.row_scope = facts.scope.clone();
        def.time_window = facts.time.clone();
        def.fanout_risk = facts.fanout.clone();
        def.unresolved = facts.unresolved.clone();
        def.location = self.item_location(sel, expr, column);
        let aggregated = has_aggregate(expr);
        let (grain, problem) = self.grain_for(sel, aggregated);
        def.grain = grain;
        def.unresolved.extend(problem);

        let mut layers = Layers::new();
        let core = self.peel(expr, &mut layers);
        if !self.follow_core(sel, core, &layers, &mut def, depth, side) {
            if let Some(shape) = self.ratio_shape(sel, core) {
                self.fill_ratio(sel, &shape, &mut layers, &mut def, depth);
            } else if let Some(f) = Self::aggregate_call(core) {
                self.fill_aggregate(sel, f, &mut def);
            } else {
                self.fill_row(sel, core, &mut def);
            }
            def.scale = Scale {
                multiplier: layers.mult.text(),
                offset: layers.off.text(),
                rounding: layers.rounding.clone(),
            };
            def.null_handling.result_default = layers.default.as_ref().map(|d| d.0.clone());
        }
        sort_scoped(&mut def.row_scope);
        sort_scoped(&mut def.time_window);
        sort_fanout(&mut def.fanout_risk);
        sort_unresolved(&mut def.unresolved);
        def
    }

    fn item_location(
        &mut self,
        sel: &SelectRef<'a>,
        expr: &Expr,
        column: &str,
    ) -> Option<SourceLocation> {
        if MetricResolver::is_padding(expr) {
            return None;
        }
        let printed = expr_to_sql(expr);
        self.locator.find_any(
            sel.model(),
            &[format!("{printed} AS {column}"), printed.clone()],
        )
    }

    fn aggregate_call(core: &'a Expr) -> Option<&'a Function> {
        match core.unnested() {
            Expr::Function(f)
                if f.over.is_none()
                    && kumosql_pipeline::sqlutil::is_aggregate_call(f)
                    && !matches!(base_function_name(f).as_str(), "GROUPING") =>
            {
                Some(&**f)
            }
            _ => None,
        }
    }

    // ---------------------------------------------------------------- layers

    /// Takes the wrappers off `expr`: returns the core they wrap.
    fn peel(&self, expr: &'a Expr, layers: &mut Layers) -> &'a Expr {
        let mut current = expr.unnested();
        while let Some(next) = Self::peel_one(current, layers) {
            current = next.unnested();
        }
        current
    }

    fn peel_one(u: &'a Expr, l: &mut Layers) -> Option<&'a Expr> {
        match u {
            Expr::Function(f) if f.over.is_none() && !f.distinct => {
                let name = f.upper_name();
                let args = expr_args(f)?;
                match name.as_str() {
                    "ROUND" | "TRUNC" | "CEIL" | "CEILING" | "FLOOR" => {
                        if l.rounding.is_some()
                            || l.affine
                            || (l.default_before_round && !l.default_is_zero())
                        {
                            return None;
                        }
                        let function = match name.as_str() {
                            "ROUND" => RoundingFunction::Round,
                            "TRUNC" => RoundingFunction::Trunc,
                            "FLOOR" => RoundingFunction::Floor,
                            _ => RoundingFunction::Ceil,
                        };
                        let digits = match (args.len(), function) {
                            (1, _) => 0,
                            (2, RoundingFunction::Round | RoundingFunction::Trunc) => {
                                let d = literal_value(args[1])?;
                                i64::try_from(d.text().parse::<i128>().ok()?).ok()?
                            }
                            _ => return None,
                        };
                        l.rounding = Some(Rounding { function, digits });
                        Some(args[0])
                    }
                    "COALESCE" | "IFNULL" => {
                        let (inner, lit) = coalesce_parts(u)?;
                        if l.default.is_some() || (lit.1 && is_null_on_zero_division(inner)) {
                            return None;
                        }
                        l.default_before_affine = !l.affine;
                        l.default_before_round = l.rounding.is_none();
                        l.default = Some(lit);
                        Some(inner)
                    }
                    _ => None,
                }
            }
            Expr::BinaryOp { left, op, right } => {
                let (m, o, inner): (Rat, Rat, &Expr) = match op {
                    BinaryOperator::Multiply => match (literal_value(left), literal_value(right)) {
                        (Some(k), None) => (k, Rat::ZERO, &**right),
                        (None, Some(k)) => (k, Rat::ZERO, &**left),
                        _ => return None,
                    },
                    BinaryOperator::Divide => match (literal_value(left), literal_value(right)) {
                        (None, Some(k)) if !k.is_zero() => (k.recip()?, Rat::ZERO, &**left),
                        _ => return None,
                    },
                    BinaryOperator::Plus => match (literal_value(left), literal_value(right)) {
                        (Some(k), None) => (Rat::ONE, k, &**right),
                        (None, Some(k)) => (Rat::ONE, k, &**left),
                        _ => return None,
                    },
                    BinaryOperator::Minus => match (literal_value(left), literal_value(right)) {
                        (None, Some(k)) => (Rat::ONE, k.neg()?, &**left),
                        (Some(k), None) => (Rat::new(-1, 1)?, k, &**right),
                        _ => return None,
                    },
                    _ => return None,
                };
                Self::compose(l, m, o)?;
                Some(inner)
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } if literal_value(expr).is_none() => {
                Self::compose(l, Rat::new(-1, 1)?, Rat::ZERO)?;
                Some(&**expr)
            }
            _ => None,
        }
    }

    /// One more affine layer inside the ones peeled: `M * (m * y + o) + O`.
    fn compose(l: &mut Layers, m: Rat, o: Rat) -> Option<()> {
        if m.is_zero() {
            return None;
        }
        if l.default.is_some() && l.default_before_affine && !(l.default_is_zero() && o.is_zero()) {
            return None;
        }
        let off = l.off.add(l.mult.mul(o)?)?;
        let mult = l.mult.mul(m)?;
        l.off = off;
        l.mult = mult;
        l.affine = true;
        Some(())
    }

    // ---------------------------------------------------------------- follow

    /// A column of another `SELECT`, a CTE or a model: the definition of that column, with this
    /// `SELECT`'s own scope added. Returns whether the core was such a column.
    fn follow_core(
        &mut self,
        sel: &SelectRef<'a>,
        core: &'a Expr,
        layers: &Layers,
        def: &mut MetricDefinition,
        depth: usize,
        side: bool,
    ) -> bool {
        let u = core.unnested();
        if column_parts(u).is_none() {
            return false;
        }
        let found = self.resolver.follow(sel, u);
        let stars = self.resolver.take_stars();
        match found {
            Resolved::Item {
                select,
                expr,
                column,
            } => {
                let mut inner =
                    self.def_of(&select, expr, select.model(), &column, depth + 1, false);
                self.add_star_facts(&stars, &mut inner);
                if self.merge_followed(sel, &select, &column, inner, layers, def, side) {
                    return true;
                }
                // The wrappers cannot be combined with the inner ones exactly: the value is a
                // row-level expression of the whole written text.
                def.unresolved
                    .push(unresolved("scale", "wrappers_over_scaled_column"));
                false
            }
            Resolved::Source { meaning } => {
                def.measure = Some(self.measure_from_text(&meaning));
                Self::apply_layers(def, layers);
                self.add_star_facts(&stars, def);
                true
            }
            Resolved::Opaque { meaning, reason } => {
                if let Some(m) = meaning {
                    def.measure = Some(self.measure_from_text(&m));
                }
                def.unresolved.push(unresolved("measure", reason));
                Self::apply_layers(def, layers);
                self.add_star_facts(&stars, def);
                true
            }
        }
    }

    fn apply_layers(def: &mut MetricDefinition, layers: &Layers) {
        def.scale = Scale {
            multiplier: layers.mult.text(),
            offset: layers.off.text(),
            rounding: layers.rounding.clone(),
        };
        def.null_handling.result_default = layers.default.as_ref().map(|d| d.0.clone());
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_followed(
        &mut self,
        sel: &SelectRef<'a>,
        inner_select: &SelectRef<'a>,
        column: &str,
        inner: MetricDefinition,
        layers: &Layers,
        def: &mut MetricDefinition,
        side: bool,
    ) -> bool {
        let (Some(im), Some(io)) = (
            Rat::parse_text(&inner.scale.multiplier),
            Rat::parse_text(&inner.scale.offset),
        ) else {
            return false;
        };
        if inner.scale.rounding.is_some()
            && (layers.rounding.is_some() || !layers.mult.is_one() || !layers.off.is_zero())
        {
            return false;
        }
        if inner.null_handling.result_default.is_some() && layers.default.is_some() {
            return false;
        }
        let Some(mult) = layers.mult.mul(im) else {
            return false;
        };
        let Some(shifted) = layers.mult.mul(io) else {
            return false;
        };
        let Some(off) = layers.off.add(shifted) else {
            return false;
        };
        def.aggregate = inner.aggregate;
        def.measure = inner.measure;
        def.conditional = inner.conditional;
        def.ratio = inner.ratio;
        def.scale = Scale {
            multiplier: mult.text(),
            offset: off.text(),
            rounding: layers.rounding.clone().or(inner.scale.rounding),
        };
        let mut null_handling = inner.null_handling;
        if null_handling.result_default.is_none() {
            null_handling.result_default = layers.default.as_ref().map(|d| d.0.clone());
        }
        def.null_handling = null_handling;
        if side {
            // A side of a ratio is the column of that source alone: its rows, not the ratio's.
            def.row_scope.clear();
            def.time_window.clear();
            def.fanout_risk.clear();
            def.unresolved.clear();
            def.grain = inner.grain.clone();
        }
        def.row_scope.extend(inner.row_scope);
        def.time_window.extend(inner.time_window);
        def.fanout_risk.extend(inner.fanout_risk);
        def.unresolved.extend(inner.unresolved);
        if def.aggregate.is_some() || def.ratio.is_some() {
            def.grain = inner.grain;
        }
        def.passthrough_of = if layers.is_identity() {
            if inner_select.model() != sel.model() {
                Some(ColumnRef {
                    model: inner_select.model().to_string(),
                    column: column.to_string(),
                })
            } else {
                inner.passthrough_of
            }
        } else {
            None
        };
        true
    }

    // ----------------------------------------------------------------- ratio

    fn ratio_shape(&mut self, sel: &SelectRef<'a>, e: &'a Expr) -> Option<RatioShape<'a>> {
        match e.unnested() {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Divide,
                right,
            } => {
                if literal_value(right).is_some() {
                    return None;
                }
                Some(match nullif_zero(right) {
                    Some(b) => RatioShape {
                        numerator: left,
                        denominator: b,
                        zero: ZeroDenominator::Null,
                    },
                    None => RatioShape {
                        numerator: left,
                        denominator: right,
                        zero: ZeroDenominator::Error,
                    },
                })
            }
            Expr::Function(f) if f.over.is_none() => {
                let name = f.upper_name();
                let args = expr_args(f)?;
                match name.as_str() {
                    "SAFE_DIVIDE" | "SAFE.DIVIDE" | "IEEE_DIVIDE" if args.len() == 2 => {
                        Some(RatioShape {
                            numerator: args[0],
                            denominator: nullif_zero(args[1]).unwrap_or(args[1]),
                            zero: if name == "IEEE_DIVIDE" {
                                ZeroDenominator::IeeeSpecial
                            } else {
                                ZeroDenominator::Null
                            },
                        })
                    }
                    "COALESCE" | "IFNULL" => {
                        let (inner, (_, is_zero)) = coalesce_parts(e)?;
                        if !is_zero || !is_null_on_zero_division(inner) {
                            return None;
                        }
                        let mut shape = self.ratio_shape(sel, inner)?;
                        shape.zero = ZeroDenominator::Zero;
                        Some(shape)
                    }
                    "IF" => {
                        let (c, t, e) = cond_form(e)?;
                        self.guarded_division(sel, c, t, e)
                    }
                    _ => None,
                }
            }
            Expr::Case { .. } => {
                let (c, t, e) = cond_form(e)?;
                self.guarded_division(sel, c, t, e)
            }
            _ => None,
        }
    }

    /// `IF(b = 0, NULL | 0, a / b)` (or `IF(b != 0, a / b, NULL | 0)`).
    fn guarded_division(
        &mut self,
        sel: &SelectRef<'a>,
        cond: &'a Expr,
        then: &'a Expr,
        els: Option<&'a Expr>,
    ) -> Option<RatioShape<'a>> {
        let els = els?;
        let Expr::BinaryOp { left, op, right } = cond.unnested() else {
            return None;
        };
        let (zero_branch, div_branch) = match op {
            BinaryOperator::Eq => (then, els),
            BinaryOperator::NotEq => (els, then),
            _ => return None,
        };
        let checked = match (literal_value(left), literal_value(right)) {
            (None, Some(k)) if k.is_zero() => &**left,
            (Some(k), None) if k.is_zero() => &**right,
            _ => return None,
        };
        let mut shape = self.ratio_shape(sel, div_branch)?;
        if shape.zero != ZeroDenominator::Error {
            return None;
        }
        let guard = normal_meaning(self.resolver.meaning(sel, checked).ok().as_deref())?;
        let divisor = normal_meaning(
            self.resolver
                .meaning(sel, shape.denominator)
                .ok()
                .as_deref(),
        )?;
        if guard != divisor {
            return None;
        }
        shape.zero = if is_null_literal(zero_branch) {
            ZeroDenominator::Null
        } else if literal_value(zero_branch).is_some_and(Rat::is_zero) {
            ZeroDenominator::Zero
        } else {
            ZeroDenominator::Unknown
        };
        Some(shape)
    }

    fn fill_ratio(
        &mut self,
        sel: &SelectRef<'a>,
        shape: &RatioShape<'a>,
        layers: &mut Layers,
        def: &mut MetricDefinition,
        depth: usize,
    ) {
        let (num, num_factor) = pull_factor(shape.numerator);
        let (den, den_factor) = pull_factor(shape.denominator);
        // `(k * a) / (m * b)` is `k / m * (a / b)`: the constants move to the scale.
        let pulled = den_factor
            .recip()
            .and_then(|r| num_factor.mul(r))
            .and_then(|f| layers.mult.mul(f));
        let (num, den) = match pulled {
            Some(mult) => {
                layers.mult = mult;
                (num, den)
            }
            None => (shape.numerator, shape.denominator),
        };
        let model = def.model.clone();
        let column = def.column.clone();
        let numerator = self.def_of(
            sel,
            num,
            &model,
            &format!("{column}#numerator"),
            depth + 1,
            true,
        );
        let denominator = self.def_of(
            sel,
            den,
            &model,
            &format!("{column}#denominator"),
            depth + 1,
            true,
        );
        def.ratio = Some(Box::new(MetricRatio {
            numerator,
            denominator,
            zero_denominator: shape.zero,
        }));
    }

    // ------------------------------------------------------------- aggregate

    /// Follows plain column references to row-level expressions of other `SELECT`s (a CTE column
    /// that holds `IF(p, x, 0)`), so the aggregate over it reads like one written in place.
    fn through(&mut self, sel: &SelectRef<'a>, expr: &'a Expr) -> (SelectRef<'a>, &'a Expr) {
        let mut sel = sel.clone();
        let mut expr = expr;
        for _ in 0..8 {
            let u = expr.unnested();
            if column_parts(u).is_none() {
                break;
            }
            match self.resolver.follow(&sel, u) {
                Resolved::Item {
                    select, expr: next, ..
                } if !has_aggregate(next) && !has_window(next) => {
                    sel = select;
                    expr = next;
                }
                _ => break,
            }
        }
        (sel, expr)
    }

    fn fill_aggregate(&mut self, sel: &SelectRef<'a>, f: &'a Function, def: &mut MetricDefinition) {
        let name = base_function_name(f);
        let single = matches!(
            name.as_str(),
            "SUM"
                | "COUNT"
                | "COUNTIF"
                | "AVG"
                | "MIN"
                | "MAX"
                | "ANY_VALUE"
                | "APPROX_COUNT_DISTINCT"
        );
        let mut function = match name.as_str() {
            "SUM" => AggregateFunction::Sum,
            "COUNT" | "COUNTIF" => AggregateFunction::Count,
            "AVG" => AggregateFunction::Avg,
            "MIN" => AggregateFunction::Min,
            "MAX" => AggregateFunction::Max,
            "ANY_VALUE" => AggregateFunction::AnyValue,
            "APPROX_COUNT_DISTINCT" => AggregateFunction::ApproxCountDistinct,
            "APPROX_QUANTILES" => AggregateFunction::ApproxQuantiles,
            other => AggregateFunction::Other(other.to_string()),
        };
        // What the call is, before `SUM(IF(p, 1, 0))` is read as a count: over no rows at all it
        // is still a `SUM`.
        let written = function.clone();
        if !f.order_by.is_empty()
            || f.limit.is_some()
            || f.having.is_some()
            || f.null_treatment.is_some()
        {
            def.unresolved
                .push(unresolved("aggregate", "ordered_or_limited_aggregate"));
        }
        let distinct = f.distinct;
        let wildcard = matches!(f.args.as_slice(), [FunctionArg::Wildcard]);
        let args = expr_args(f).unwrap_or_default();
        if !wildcard && args.len() != f.args.len() {
            def.unresolved
                .push(unresolved("aggregate", "unsupported_argument"));
        }

        let mut conditional: Option<(SelectRef<'a>, &'a Expr)> = None;
        let mut else_zero = false;
        let mut rows = wildcard;
        let mut measure: Option<(SelectRef<'a>, &'a Expr)> = None;
        let mut measure_default: Option<String> = None;
        let mut extra: Vec<&'a Expr> = Vec::new();

        if name == "COUNTIF" && args.len() == 1 {
            conditional = Some((sel.clone(), args[0]));
            rows = true;
        } else if single && args.len() == 1 && !wildcard {
            let (s2, e2) = self.through(sel, args[0]);
            let mut value = (s2.clone(), e2);
            if let Some((p, then, els)) = cond_form(e2) {
                let kind = else_kind(els);
                let allowed = match function {
                    AggregateFunction::Sum => matches!(kind, Else::Null | Else::Zero),
                    _ => matches!(kind, Else::Null),
                };
                if allowed && !is_null_literal(then) {
                    conditional = Some((s2.clone(), p));
                    else_zero = matches!(kind, Else::Zero);
                    value = (s2.clone(), then);
                }
            }
            let (vs, ve) = value;
            let constant = literal_value(ve).is_some()
                || matches!(
                    ve.unnested(),
                    Expr::Literal(Literal::Bool(_) | Literal::String(_))
                );
            if function == AggregateFunction::Count && !distinct && constant {
                rows = true;
            } else if function == AggregateFunction::Sum
                && !distinct
                && conditional.is_some()
                && else_zero
                && literal_value(ve).is_some_and(Rat::is_one)
            {
                function = AggregateFunction::Count;
                rows = true;
            } else if let Some((inner, default)) = coalesce_parts(ve) {
                measure_default = Some(default.0);
                measure = Some((vs, inner));
            } else {
                measure = Some((vs, ve));
            }
        } else if !wildcard {
            if let Some(first) = args.first() {
                measure = Some((sel.clone(), *first));
                extra = args[1..].to_vec();
            }
        }

        def.measure = Some(if rows {
            Measure {
                expression: "*".into(),
                sources: Vec::new(),
                location: None,
            }
        } else if let Some((ms, me)) = &measure {
            let mut m = self.measure_of(ms, me, def);
            for e in &extra {
                let more = self.measure_of(sel, e, def);
                m.expression = format!("{}, {}", m.expression, more.expression);
                m.sources.extend(more.sources);
            }
            m.sources.sort();
            m.sources.dedup();
            m
        } else {
            Measure {
                expression: "*".into(),
                sources: Vec::new(),
                location: None,
            }
        });
        if let Some((cs, cp)) = conditional {
            def.conditional = Some(self.conditional_of(&cs, cp, def));
        }
        let counts = matches!(
            function,
            AggregateFunction::Count | AggregateFunction::ApproxCountDistinct
        );
        def.null_handling.measure_default = measure_default;
        def.null_handling.no_match_result =
            if counts || (function == AggregateFunction::Sum && else_zero) {
                NoMatchResult::Zero
            } else {
                NoMatchResult::Null
            };
        let empty_counts = matches!(
            written,
            AggregateFunction::Count | AggregateFunction::ApproxCountDistinct
        );
        def.null_handling.empty_input_result =
            (def.grain == MetricGrain::Table).then_some(if empty_counts {
                NoMatchResult::Zero
            } else {
                NoMatchResult::Null
            });
        def.aggregate = Some(Aggregate { function, distinct });
    }

    fn measure_of(
        &mut self,
        sel: &SelectRef<'a>,
        expr: &Expr,
        def: &mut MetricDefinition,
    ) -> Measure {
        let location = if MetricResolver::is_padding(expr) {
            None
        } else {
            self.locator.find(sel.model(), &expr_to_sql(expr))
        };
        match self.resolver.meaning(sel, expr) {
            Ok(meaning) => {
                let mut m = self.measure_from_text(&meaning);
                m.location = location;
                m
            }
            Err(reason) => {
                def.unresolved.push(unresolved("measure", reason));
                Measure {
                    expression: format!("opaque:{}", expr_to_sql(expr)),
                    sources: Vec::new(),
                    location,
                }
            }
        }
    }

    fn measure_from_text(&self, meaning: &str) -> Measure {
        let text =
            strip_const(normal_meaning(Some(meaning)).unwrap_or_else(|| meaning.to_string()));
        let mut sources = meaning_columns(&text);
        sources.sort();
        sources.dedup();
        Measure {
            expression: text,
            sources,
            location: None,
        }
    }

    fn conditional_of(
        &mut self,
        sel: &SelectRef<'a>,
        cond: &Expr,
        def: &mut MetricDefinition,
    ) -> ScopedPredicate {
        let location = self.locator.find(sel.model(), &expr_to_sql(cond));
        let predicate = match self.resolver.predicate(sel, cond, false) {
            Ok(text) => clauses_of(&text)
                .into_iter()
                .map(|c| c.text)
                .collect::<Vec<_>>()
                .join(" AND "),
            Err(reason) => {
                def.unresolved.push(unresolved("conditional", reason));
                format!("opaque:{}", expr_to_sql(cond))
            }
        };
        ScopedPredicate {
            predicate,
            origin: PredicateOrigin::Aggregate,
            origin_model: sel.model().to_string(),
            location,
        }
    }

    // ------------------------------------------------------------- row level

    fn fill_row(&mut self, sel: &SelectRef<'a>, core: &'a Expr, def: &mut MetricDefinition) {
        def.measure = Some(self.measure_of(sel, core, def));
        if has_window(core) {
            def.unresolved
                .push(unresolved("aggregate", "window_function"));
        } else if has_aggregate(core)
            || def
                .measure
                .as_ref()
                .is_some_and(|m| m.expression.contains("agg:"))
        {
            def.unresolved
                .push(unresolved("aggregate", "composite_aggregate_expression"));
        }
    }
}
