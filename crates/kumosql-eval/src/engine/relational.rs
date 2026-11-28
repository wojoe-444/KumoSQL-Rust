//! FROM items that reshape another one: `PIVOT`, `UNPIVOT`, `TABLESAMPLE`, and calls of SQL table-valued
//! functions registered in the [`Database`](crate::Database).
//!
//! * `PIVOT`: the input's columns that no aggregate and not the `FOR` expression read are the grouping columns; each
//!   group gets one output column per (`IN` value, aggregate), computed over the group's rows whose `FOR` value
//!   equals that `IN` value. Output names follow BigQuery: the value's alias or the value itself (`_100` for 100
//!   alone), prefixed by the aggregate's alias (`total_100`). A name BigQuery would generate from any other value is
//!   declined.
//! * `UNPIVOT`: one output row per input row and `IN` item, the kept columns first, then the value columns (the
//!   supertype of the item columns), then the name column (the item's label, by default its column names joined by
//!   `_`). Rows whose values are all NULL are dropped unless `INCLUDE NULLS`.
//! * `TABLESAMPLE SYSTEM (p PERCENT)`: 0 and 100 percent are exact (no rows, every row); any other percentage reads
//!   data blocks BigQuery picks at random, so it is declined rather than guessed.
//! * Table-valued functions: the body of a registered `CREATE TABLE FUNCTION` runs with its parameters bound to the
//!   call's constant arguments. A parameter that shares its name with a column the body could read is declined
//!   (which one BigQuery would pick is not certain), as are `TABLE` parameters and built-in table functions.

use std::rc::Rc;

use indexmap::IndexMap;
use kumosql_sql::{
    walk_query, walk_query_exprs_mut, Expr, ExprWithAlias, Function, FunctionArg, Ident, Parameter,
    Query, SampleUnit, SelectItem, TableFactor, TableSample, UnpivotColumns, Visitor,
};

use super::{Compiler, Cx, FromData, Item, ItemRun, Scope, Source, StarCol};
use crate::aggregates;
use crate::ast_util::{
    children, function_name, has_column, has_query, is_aggregate_call, path_parts,
};
use crate::error::{anal, unsup};
use crate::runtime::{Ctx, Env, Lit, Row, R};
use crate::types::EvalType;
use crate::value::{group_key, Key, Value};

/// What `TABLESAMPLE` keeps: exactly every row or none, the only two outcomes that are certain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sampled {
    Everything,
    Nothing,
}

fn is_volatile_tree(e: &Expr) -> bool {
    crate::ast_util::is_volatile(e) || children(e).into_iter().any(is_volatile_tree)
}

/// The column paths an expression reads outside its subqueries.
fn column_paths(e: &Expr, out: &mut Vec<Vec<String>>) {
    if let Some(parts) = path_parts(e) {
        out.push(parts);
        return;
    }
    for c in children(e) {
        column_paths(c, out);
    }
}

fn root_env<'a>(env: &'a Env<'a>) -> Env<'a> {
    Env {
        row: &[],
        outer: None,
        ctx: env.ctx,
        ctes: None,
    }
}

impl<'d> Compiler<'d> {
    /// The named, plain columns of a PIVOT / UNPIVOT input, and a scope over it.
    fn reshape_input(
        &self,
        base: &Item,
        what: &str,
        scope: &Rc<Scope>,
    ) -> R<(Vec<StarCol>, FromData, Rc<Scope>)> {
        if base.correlated {
            return Err(unsup(format!("{what} of a correlated item")));
        }
        if base.sources.iter().any(|s| s.value_slot.is_some()) {
            return Err(unsup(format!("{what} of a value table")));
        }
        let data = FromData {
            sources: base.sources.clone(),
            width: base.width,
            star: base.star.clone(),
            ..Default::default()
        };
        let columns = data.star();
        for c in &columns {
            if c.name.is_none() || !c.fields.is_empty() {
                return Err(unsup(format!(
                    "{what} over unnamed or struct-field columns"
                )));
            }
            if c.ty.foreign() {
                return Err(unsup(format!(
                    "{what} over a column of GoogleSQL-only type {}",
                    c.ty
                )));
            }
        }
        let s = self.new_from_scope(data.clone(), Some(scope.clone()));
        Ok((columns, data, s))
    }

    fn reshaped(
        &self,
        out: Vec<(String, EvalType)>,
        alias: Option<&Ident>,
        run: ItemRun,
        what: &str,
    ) -> R<Item> {
        let mut seen = std::collections::HashSet::new();
        for (n, _) in &out {
            if !seen.insert(n.to_lowercase()) {
                return Err(unsup(format!("{what} output with repeated column names")));
            }
        }
        let cols: Vec<(Option<String>, usize, EvalType)> = out
            .into_iter()
            .enumerate()
            .map(|(i, (n, t))| (Some(n), i, t))
            .collect();
        Ok(Item {
            width: cols.len(),
            sources: vec![Source::columns(alias.map(|a| a.value.clone()), cols)],
            run,
            star: None,
            correlated: false,
        })
    }

    // --- PIVOT -------------------------------------------------------------------------------------------------

    pub(crate) fn pivot_item(
        &self,
        base: Item,
        aggregate_items: &[ExprWithAlias],
        value_column: &Expr,
        values: &[ExprWithAlias],
        alias: Option<&Ident>,
        scope: &Rc<Scope>,
    ) -> R<Item> {
        let (columns, data, base_scope) = self.reshape_input(&base, "PIVOT", scope)?;
        let mut aggs: Vec<(&Function, Option<String>)> = Vec::new();
        for item in aggregate_items {
            let mut node = &item.expr;
            while let Expr::Nested(inner) = node {
                node = inner;
            }
            match node {
                Expr::Function(f) if is_aggregate_call(f) => {
                    aggs.push((f, item.alias.as_ref().map(|a| a.value.clone())))
                }
                _ => return Err(anal("PIVOT expressions must be aggregate function calls")),
            }
        }
        if aggs.is_empty() {
            return Err(anal("PIVOT needs an aggregate function"));
        }
        if aggs.len() > 1 && aggs.iter().any(|(_, a)| a.is_none()) {
            return Err(unsup("several PIVOT aggregates without aliases"));
        }
        let mut for_node = value_column;
        while let Expr::Nested(inner) = for_node {
            for_node = inner;
        }
        if matches!(for_node, Expr::Tuple(_)) {
            return Err(unsup("PIVOT FOR several expressions"));
        }
        let agg_exprs: Vec<&Expr> = aggregate_items.iter().map(|i| &i.expr).collect();
        if agg_exprs.iter().any(|e| is_volatile_tree(e)) || is_volatile_tree(for_node) {
            return Err(unsup("PIVOT with a volatile expression"));
        }
        // the columns the aggregates and the FOR expression read are not grouping columns
        let mut paths = Vec::new();
        for e in agg_exprs.iter().copied().chain(std::iter::once(for_node)) {
            column_paths(e, &mut paths);
        }
        let mut referenced = std::collections::HashSet::new();
        for parts in &paths {
            match self.lookup_from(&data, parts)? {
                Some(r) if r.row_slots.is_none() => {
                    referenced.insert(r.slot);
                }
                Some(_) => return Err(unsup("PIVOT over a whole row")),
                None => {
                    return Err(unsup(format!(
                        "PIVOT expression reading {}, which is not a column of its input",
                        parts.join(".")
                    )))
                }
            }
        }
        let keep: Vec<&StarCol> = columns
            .iter()
            .filter(|c| !referenced.contains(&c.slot))
            .collect();
        for c in &keep {
            if !c.ty.groupable() {
                return Err(unsup(format!("PIVOT grouping column of type {}", c.ty)));
            }
        }
        let for_e = self.expr(for_node, &Cx::clause(base_scope.clone(), "PIVOT"))?;
        let constant_scope = self.empty_scope(None);
        let mut value_exprs = Vec::new();
        let mut names = Vec::new();
        for item in values {
            if has_column(&item.expr) || has_query(&item.expr) || is_volatile_tree(&item.expr) {
                return Err(unsup("PIVOT IN value that is not a constant expression"));
            }
            let value = self.expr(&item.expr, &Cx::clause(constant_scope.clone(), "PIVOT"))?;
            let name = match &item.alias {
                Some(a) => (a.value.clone(), false),
                None => pivot_value_name(&value)?,
            };
            names.push(name);
            value_exprs.push(value);
        }
        if value_exprs.is_empty() {
            return Err(anal("PIVOT needs at least one value"));
        }
        let mut all = vec![for_e];
        all.extend(value_exprs);
        let (target, coerced) = self.unify(&all, "PIVOT value")?;
        if !target.groupable() {
            return Err(anal(format!("PIVOT FOR expression of type {target}")));
        }
        let cx = Cx {
            scope: base_scope.clone(),
            replace: Rc::new(std::cell::RefCell::new(std::collections::HashMap::new())),
            group: None,
            no_agg: None,
            in_agg: true,
            windows: Rc::new(IndexMap::new()),
        };
        let mut specs = Vec::new();
        for (f, _) in &aggs {
            specs.push(aggregates::compile_aggregate(self, f, &cx)?);
        }
        let mut out: Vec<(String, EvalType)> = keep
            .iter()
            .map(|c| (c.name.clone().unwrap_or_default(), c.ty.clone()))
            .collect();
        for (value_name, digits_first) in &names {
            for ((_, agg_alias), spec) in aggs.iter().zip(&specs) {
                let name = match agg_alias {
                    Some(a) => format!("{a}_{value_name}"),
                    None if *digits_first => format!("_{value_name}"),
                    None => value_name.clone(),
                };
                out.push((name, spec.ty.clone()));
            }
        }
        let keep_slots: Vec<usize> = keep.iter().map(|c| c.slot).collect();
        let for_e = coerced[0].clone();
        let wanted_exprs: Vec<_> = coerced[1..].to_vec();
        let base_run = base.run.clone();
        let computes: Vec<_> = specs.iter().map(|s| s.compute.clone()).collect();
        let n_values = wanted_exprs.len();
        let run: ItemRun = Rc::new(move |env, _| {
            let root = root_env(env);
            let mut wanted: Vec<Key> = Vec::with_capacity(n_values);
            for w in &wanted_exprs {
                wanted.push(group_key(&w.eval(&root)?));
            }
            let mut groups: IndexMap<Vec<Key>, (Row, Vec<Vec<Row>>)> = IndexMap::new();
            for row in base_run(env, &[])? {
                let key: Vec<Key> = keep_slots.iter().map(|s| group_key(&row[*s])).collect();
                let matched = group_key(&for_e.eval(&env.child(&row))?);
                let bucket = groups.entry(key).or_insert_with(|| {
                    (
                        keep_slots.iter().map(|s| row[*s].clone()).collect(),
                        vec![Vec::new(); n_values],
                    )
                });
                for (i, w) in wanted.iter().enumerate() {
                    if &matched == w {
                        bucket.1[i].push(row.clone());
                    }
                }
            }
            if groups.is_empty() && keep_slots.is_empty() {
                groups.insert(Vec::new(), (Vec::new(), vec![Vec::new(); n_values]));
            }
            let mut rows = Vec::with_capacity(groups.len());
            for (_, (head, members)) in groups {
                let mut row = head;
                for member in &members {
                    for compute in &computes {
                        row.push(aggregates::read_slot(&compute(member, env)?)?);
                    }
                }
                rows.push(row);
            }
            Ok(rows)
        });
        self.reshaped(out, alias, run, "PIVOT")
    }

    // --- UNPIVOT -----------------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unpivot_item(
        &self,
        base: Item,
        include_nulls: Option<bool>,
        value_columns: &[Ident],
        name_column: &Ident,
        items: &[UnpivotColumns],
        alias: Option<&Ident>,
        scope: &Rc<Scope>,
    ) -> R<Item> {
        let (columns, data, base_scope) = self.reshape_input(&base, "UNPIVOT", scope)?;
        if value_columns.is_empty() {
            return Err(anal("UNPIVOT needs a value column"));
        }
        if items.is_empty() {
            return Err(anal("UNPIVOT needs at least one column"));
        }
        let cx = Cx::clause(base_scope, "UNPIVOT");
        let mut used = std::collections::HashSet::new();
        let mut labels = Vec::new();
        let mut per_item: Vec<Vec<crate::runtime::CExpr>> = Vec::new();
        for item in items {
            if item.columns.len() != value_columns.len() {
                return Err(anal(
                    "UNPIVOT value column count differs from the IN list items",
                ));
            }
            let mut names = Vec::new();
            let mut exprs = Vec::new();
            for column in &item.columns {
                let parts = vec![column.value.clone()];
                let found = self.lookup_from(&data, &parts)?;
                let Some(r) = found.filter(|r| r.fields.is_empty() && r.row_slots.is_none()) else {
                    return Err(anal(format!(
                        "Column {} in UNPIVOT is not a column of the table",
                        column.value
                    )));
                };
                used.insert(r.slot);
                names.push(
                    columns
                        .iter()
                        .find(|c| c.slot == r.slot)
                        .and_then(|c| c.name.clone())
                        .unwrap_or_else(|| column.value.clone()),
                );
                exprs.push(self.expr(&Expr::Identifier(column.clone()), &cx)?);
            }
            let label = match &item.alias {
                None => names.join("_"),
                Some(Expr::Literal(kumosql_sql::Literal::String(s))) => s.value.clone(),
                Some(_) => return Err(unsup("UNPIVOT label that is not a string literal")),
            };
            labels.push(label);
            per_item.push(exprs);
        }
        // the value columns take the supertype of the item columns at their position
        let mut coerced_items: Vec<Vec<crate::runtime::CExpr>> = vec![Vec::new(); per_item.len()];
        let mut value_types = Vec::new();
        for j in 0..value_columns.len() {
            let at: Vec<_> = per_item.iter().map(|exprs| exprs[j].clone()).collect();
            let (t, coerced) = self.unify(&at, "UNPIVOT column")?;
            if t.foreign() {
                return Err(unsup(format!(
                    "UNPIVOT value column of GoogleSQL-only type {t}"
                )));
            }
            value_types.push(t);
            for (i, e) in coerced.into_iter().enumerate() {
                coerced_items[i].push(e);
            }
        }
        let keep: Vec<&StarCol> = columns.iter().filter(|c| !used.contains(&c.slot)).collect();
        let mut out: Vec<(String, EvalType)> = keep
            .iter()
            .map(|c| (c.name.clone().unwrap_or_default(), c.ty.clone()))
            .collect();
        out.extend(
            value_columns
                .iter()
                .map(|v| v.value.clone())
                .zip(value_types),
        );
        out.push((name_column.value.clone(), EvalType::String));
        let keep_slots: Vec<usize> = keep.iter().map(|c| c.slot).collect();
        let include = include_nulls.unwrap_or(false);
        let base_run = base.run.clone();
        let run: ItemRun = Rc::new(move |env, _| {
            let mut rows = Vec::new();
            for row in base_run(env, &[])? {
                let head: Row = keep_slots.iter().map(|s| row[*s].clone()).collect();
                let child = env.child(&row);
                for (exprs, label) in coerced_items.iter().zip(&labels) {
                    let values = exprs
                        .iter()
                        .map(|e| e.eval(&child))
                        .collect::<R<Vec<Value>>>()?;
                    if !include && values.iter().all(Value::is_null) {
                        continue;
                    }
                    let mut out = head.clone();
                    out.extend(values);
                    out.push(Value::String(label.clone()));
                    rows.push(out);
                }
            }
            Ok(rows)
        });
        self.reshaped(out, alias, run, "UNPIVOT")
    }

    // --- TABLESAMPLE -------------------------------------------------------------------------------------------

    /// Whether `TABLESAMPLE` keeps every row or none; any other sample is BigQuery's random choice and is declined.
    pub(crate) fn sample_outcome(&self, sample: &TableSample) -> R<Sampled> {
        if !sample.method.value.eq_ignore_ascii_case("SYSTEM") {
            return Err(unsup(format!("TABLESAMPLE {}", sample.method.value)));
        }
        if sample.unit != SampleUnit::Percent {
            return Err(unsup("TABLESAMPLE with a ROWS size"));
        }
        let size = self.expr(
            &sample.size,
            &Cx::clause(self.empty_scope(None), "TABLESAMPLE"),
        )?;
        let percent = match (&size.lit, &size.value) {
            (Lit::Literal, Some(Value::Int64(i))) => *i as f64,
            (Lit::Literal, Some(Value::Float64(f))) => *f,
            (Lit::Literal, Some(v @ Value::Numeric(_))) => {
                crate::value::scaled_to_f64(crate::value::num_of(v)?)
            }
            _ => return Err(unsup("TABLESAMPLE size that is not a numeric literal")),
        };
        if !(0.0..=100.0).contains(&percent) {
            return Err(anal("TABLESAMPLE percentage must be between 0 and 100"));
        }
        if percent == 0.0 {
            Ok(Sampled::Nothing)
        } else if percent == 100.0 {
            Ok(Sampled::Everything)
        } else {
            Err(unsup(
                "TABLESAMPLE SYSTEM with a percentage strictly between 0 and 100: which data blocks are read is \
                 BigQuery's random choice",
            ))
        }
    }

    pub(crate) fn sampled_item(&self, mut item: Item, sample: &TableSample) -> R<Item> {
        if self.sample_outcome(sample)? == Sampled::Nothing {
            item.run = Rc::new(|_, _| Ok(Vec::new()));
        }
        Ok(item)
    }

    // --- table-valued functions --------------------------------------------------------------------------------

    pub(crate) fn table_function_item(
        &self,
        function: &Function,
        alias: Option<&Ident>,
    ) -> R<Item> {
        let (name, safe) = function_name(function);
        if safe {
            return Err(unsup("SAFE. call of a table-valued function"));
        }
        let dotted: String = function
            .name
            .0
            .iter()
            .map(|p| p.value.clone())
            .collect::<Vec<_>>()
            .join(".");
        let Some(def) = self.db.table_function(&dotted)? else {
            let builtin = name.starts_with("ML.")
                || name.starts_with("AI.")
                || name.starts_with("VECTOR_SEARCH")
                || [
                    "APPENDS",
                    "CHANGES",
                    "EXTERNAL_QUERY",
                    "GAP_FILL",
                    "RANGE_SESSIONIZE",
                    "VECTOR_SEARCH",
                    "SEARCH",
                    "OBJ.FETCH_METADATA",
                ]
                .contains(&name.as_str());
            if builtin {
                return Err(unsup(format!("built-in table-valued function {name}")));
            }
            return Err(anal(format!("Table-valued function not found: {dotted}")));
        };
        if function.distinct
            || function.over.is_some()
            || !function.order_by.is_empty()
            || function.limit.is_some()
            || function.having.is_some()
            || function.null_treatment.is_some()
        {
            return Err(anal(format!("{dotted} is a table-valued function")));
        }
        if function.args.len() != def.params.len() {
            return Err(anal(format!(
                "No matching signature for table-valued function {dotted}: {} arguments for {} parameters",
                function.args.len(),
                def.params.len()
            )));
        }
        // the arguments: constant expressions, evaluated once and coerced to the parameter types
        let constant_scope = self.empty_scope(None);
        let mut bound: IndexMap<String, (EvalType, Value)> = self.params.clone();
        let mut renames: IndexMap<String, String> = IndexMap::new();
        let ctx = Ctx::new(self.zone, None, 100);
        for (arg, (param, ty)) in function.args.iter().zip(&def.params) {
            let FunctionArg::Expr(expr) = arg else {
                return Err(unsup(
                    "table-valued function argument that is a TABLE or MODEL",
                ));
            };
            if let Expr::NamedArg { .. } = expr {
                return Err(unsup("named argument of a table-valued function"));
            }
            if has_column(expr) || has_query(expr) || is_volatile_tree(expr) {
                return Err(unsup(
                    "table-valued function argument that is not a constant expression",
                ));
            }
            let value = self.expr(
                expr,
                &Cx::clause(constant_scope.clone(), "table-valued function argument"),
            )?;
            let value = self.coerce(&value, ty, &format!("argument {param} of {dotted}"))?;
            let env = Env {
                row: &[],
                outer: None,
                ctx: &ctx,
                ctes: None,
            };
            let v = value.eval(&env)?;
            if ctx.nondeterministic.get() {
                return Err(unsup(
                    "table-valued function argument that is not deterministic",
                ));
            }
            let key = format!("\u{1}tvf{}_{}", self.next_id(), param.to_lowercase());
            renames.insert(param.to_lowercase(), key.clone());
            bound.insert(key, (ty.clone(), v));
        }
        let body = bind_parameters(&def.query, &renames, self.db)?;
        let nested = Compiler::new(self.db, self.zone, &bound);
        nested.ids.set(self.ids.get());
        let plan = nested.query(&body, &nested.empty_scope(None))?;
        self.ids.set(nested.ids.get());
        if let Some(returns) = &def.returns {
            let got: Vec<&EvalType> = plan.columns.iter().map(|(_, t)| t).collect();
            let want: Vec<&EvalType> = returns.iter().map(|(_, t)| t).collect();
            if got != want {
                return Err(unsup(
                    "table-valued function whose body's column types differ from RETURNS TABLE",
                ));
            }
        }
        if plan.value_table {
            return Err(unsup("table-valued function returning a value table"));
        }
        let plan_run = plan.run.clone();
        let run: ItemRun = Rc::new(move |env, _| plan_run(&root_env(env)));
        let cols: Vec<(Option<String>, usize, EvalType)> = plan
            .columns
            .iter()
            .enumerate()
            .map(|(i, (n, t))| {
                let name = def
                    .returns
                    .as_ref()
                    .map(|r| Some(r[i].0.clone()))
                    .unwrap_or_else(|| n.clone());
                (name, i, t.clone())
            })
            .collect();
        let source_name = alias
            .map(|a| a.value.clone())
            .or_else(|| function.name.0.last().map(|p| p.value.clone()));
        Ok(Item {
            width: cols.len(),
            sources: vec![Source::columns(source_name, cols)],
            run,
            star: None,
            correlated: false,
        })
    }
}

/// The name BigQuery gives a PIVOT value without an alias, and whether it starts with a digit (it then gets `_` when
/// alone): `100`, `NULL`, `true`, or a string that is a valid name.
fn pivot_value_name(value: &crate::runtime::CExpr) -> R<(String, bool)> {
    if value.lit == Lit::Null {
        return Ok(("NULL".into(), false));
    }
    match (&value.ty, &value.value) {
        (EvalType::Int64, Some(Value::Int64(i))) if *i >= 0 => Ok((i.to_string(), true)),
        (EvalType::Bool, Some(Value::Bool(b))) => Ok((b.to_string(), false)),
        (EvalType::String, Some(Value::String(s)))
            if !s.is_empty()
                && (s.as_bytes()[0].is_ascii_alphabetic() || s.as_bytes()[0] == b'_')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
        {
            Ok((s.clone(), false))
        }
        _ => Err(unsup(
            "PIVOT value whose column name is generated from a value this evaluator does not name",
        )),
    }
}

/// The body with each reference to a parameter replaced by the query parameter bound to it.
fn bind_parameters(
    body: &Query,
    renames: &IndexMap<String, String>,
    db: &crate::Database,
) -> R<Query> {
    if renames.is_empty() {
        return Ok(body.clone());
    }
    // a parameter named like a column of a table the body reads, or like an alias it defines, is ambiguous here
    let mut clash: Option<String> = None;
    body.walk_selects(|select| {
        for item in &select.projection {
            if let SelectItem::Expr { alias: Some(a), .. } = item {
                if renames.contains_key(&a.value.to_lowercase()) {
                    clash.get_or_insert_with(|| a.value.clone());
                }
            }
        }
    });
    struct Tables(Vec<String>, Vec<String>);
    impl Visitor for Tables {
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table { name, .. } = factor {
                self.0.push(name.parts().join("."));
            }
            if let Some(a) = factor.alias() {
                self.1.push(a.value.clone());
            }
        }
    }
    let mut found = Tables(Vec::new(), Vec::new());
    walk_query(body, &mut found);
    let Tables(tables, aliases) = found;
    for a in aliases {
        if renames.contains_key(&a.to_lowercase()) {
            clash.get_or_insert(a);
        }
    }
    for t in &tables {
        if let Ok(Some(table)) = db.lookup(t) {
            for (c, _) in &table.columns {
                if renames.contains_key(&c.to_lowercase()) {
                    clash.get_or_insert_with(|| c.clone());
                }
            }
        }
    }
    if let Some(name) = clash {
        return Err(unsup(format!(
            "table-valued function parameter {name} has the name of a column or alias its body can read"
        )));
    }
    let mut body = body.clone();
    let mut compound: Option<String> = None;
    walk_query_exprs_mut(&mut body, &mut |e: &mut Expr| match e {
        Expr::Identifier(i) => {
            if let Some(key) = renames.get(&i.value.to_lowercase()) {
                *e = Expr::Parameter(Parameter::Named(key.clone()));
            }
        }
        Expr::CompoundIdentifier(parts) => {
            if renames.contains_key(&parts[0].value.to_lowercase()) {
                compound.get_or_insert_with(|| parts[0].value.clone());
            }
        }
        _ => {}
    });
    if let Some(name) = compound {
        return Err(unsup(format!(
            "a field path on table-valued function parameter {name}"
        )));
    }
    Ok(body)
}
